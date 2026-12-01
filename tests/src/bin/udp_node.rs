//! A UDP simulation node: the native `UdpSocket` API on the UDP-multicast
//! [`SimRadio`] medium, for the `udp` integration test.
//!
//! Invocation (the port base of the medium comes from `PORT_BASE`):
//! - `udp_node <node id> receiver <ports> <buffer length> [reopen]`: forms the network
//!   and binds a socket to each of the comma-separated `<ports>`. Prints
//!   `LISTENING <address>`. Once the first packet for the first port is there, it waits
//!   a while without reading, so that the packets which follow have to queue. With
//!   `reopen`, it then closes the sockets and binds new ones to the same ports. Then it
//!   reads the packets of each socket in turn into a buffer of `<buffer length>` bytes,
//!   checking their content and addresses, and prints `RECEIVED <port>: <sequence numbers>`
//!   for those that fit, then `TRUNCATED <port>: <sequence numbers>` for those that did not.
//! - `udp_node <node id> sender <address> <port>:<count>[,<port>:<count>...]`: joins the
//!   network and sends `<count>` packets back to back to each port in turn, each starting
//!   with its sequence number. Prints `SENT <number of packets>`.
//!
//! Prints `FAIL <reason>` and exits with 1 on an error.
//!
//! The node keeps running after its work is done; the test ends it.

use core::net::{Ipv6Addr, SocketAddrV6};

use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Timer};

use openthread::sys::otError_OT_ERROR_NO_BUFS;
use openthread::{
    DeviceRole, OpenThread, OtError, OtOptions, OtResources, OtUdpResources, Radio,
    SimpleRamSettings, UdpSocket,
};

use openthread_tests::executor::{self, Mode};
use openthread_tests::mac::{EmbassyTimeTimer, MacRadio, MacRadioResources};
use openthread_tests::sim::SimRadio;

use rand::rngs::{StdRng, SysRng};
use rand::SeedableRng;

use static_cell::StaticCell;

// Linked for its `utoa`/`strtoul` C symbols, which OpenThread's C references.
use tinyrlibc as _;

/// The Operational Dataset of the test network (the one of the smoke test).
const DATASET: &str = "000300001901020fd80208b566147d38e384200e080000639c5d67a3bd0510c490f58d4be0d5eaeb0f09b395d1ae17030d4e4553542d50414e2d304644380708fd7d4f8232cb00000410a7e08419ae47c177fb91bcfcec789aa50c0402a0f77835060004001fffe0";

/// The length of each packet.
const PACKET_LEN: usize = 100;

/// How long the receiver leaves the queued packets unread.
const READ_DELAY: Duration = Duration::from_secs(2);

/// How long the receiver waits for a further packet before it reports.
const QUIET: Duration = Duration::from_secs(1);

/// What the node does.
enum Role {
    /// Receive packets on `ports`, into a buffer of `buf_len` bytes, after reopening the
    /// sockets if `reopen`.
    Receiver {
        ports: Vec<u16>,
        buf_len: usize,
        reopen: bool,
    },
    /// Send packets to `address`: to each port of `targets`, its count.
    Sender {
        address: Ipv6Addr,
        targets: Vec<(u16, u16)>,
    },
}

fn main() {
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();

    let (node_id, role) = parse_args();

    executor::run(Mode::RealTime, move |spawner| {
        spawner.spawn(main_task(spawner, node_id, role).unwrap())
    });
}

/// Parse the command line, see the module docs.
fn parse_args() -> (u16, Role) {
    const USAGE: &str =
        "usage: udp_node <node id> receiver <ports> <buffer length> [reopen] | udp_node <node id> sender <address> <port>:<count>[,<port>:<count>...]";

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();

    let node_id = args.first().and_then(|id| id.parse().ok()).expect(USAGE);

    let role = match &args[1..] {
        ["receiver", ports, buf_len, rest @ ..] => Role::Receiver {
            ports: ports
                .split(',')
                .map(|port| port.parse().expect(USAGE))
                .collect(),
            buf_len: buf_len.parse().expect(USAGE),
            reopen: match rest {
                [] => false,
                ["reopen"] => true,
                _ => panic!("{USAGE}"),
            },
        },
        ["sender", address, targets] => Role::Sender {
            address: address.parse().expect(USAGE),
            targets: targets
                .split(',')
                .map(|target| {
                    let (port, count) = target.split_once(':').expect(USAGE);
                    (port.parse().expect(USAGE), count.parse().expect(USAGE))
                })
                .collect(),
        },
        _ => panic!("{USAGE}"),
    };

    (node_id, role)
}

#[embassy_executor::task]
async fn main_task(spawner: Spawner, node_id: u16, role: Role) {
    static RNG: StaticCell<StdRng> = StaticCell::new();
    let rng = RNG.init(StdRng::try_from_rng(&mut SysRng).unwrap());

    // Deterministic, node-unique EUI64 (the node id in the last two bytes).
    let mut ieee_eui64 = [0x18, 0xb4, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00];
    ieee_eui64[6..].copy_from_slice(&node_id.to_be_bytes());

    static OT_RESOURCES: StaticCell<OtResources> = StaticCell::new();
    static OT_UDP_RESOURCES: StaticCell<OtUdpResources> = StaticCell::new();
    static OT_SETTINGS_BUF: StaticCell<[u8; 1024]> = StaticCell::new();
    static OT_SETTINGS: StaticCell<SimpleRamSettings> = StaticCell::new();
    static MAC_RADIO_RESOURCES: StaticCell<MacRadioResources> = StaticCell::new();

    let ot_settings = OT_SETTINGS.init(SimpleRamSettings::new(OT_SETTINGS_BUF.init([0; 1024])));

    let radio = SimRadio::new(node_id).expect("create simulation radio");
    let mut radio = MacRadio::new(
        radio,
        EmbassyTimeTimer,
        MAC_RADIO_RESOURCES.init(MacRadioResources::new()),
    );
    let radio_caps = radio.init().await.unwrap();

    let ot = OpenThread::new_with(
        ieee_eui64,
        &radio_caps,
        rng,
        ot_settings,
        OT_RESOURCES.init(OtResources::new()),
        OtOptions::new().udp(OT_UDP_RESOURCES.init(OtUdpResources::new())),
    )
    .unwrap();

    spawner.spawn(run_ot(ot.clone(), radio).unwrap());

    ot.set_active_dataset_tlv_hexstr(DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();

    let result = match role {
        Role::Receiver {
            ports,
            buf_len,
            reopen,
        } => receive(ot, &ports, buf_len, reopen).await,
        Role::Sender { address, targets } => send(ot, address, &targets).await,
    };

    if let Err(err) = result {
        println!("FAIL {err}");
        std::process::exit(1);
    }

    // Keep running, so that OpenThread still answers the peer; the test ends the process
    core::future::pending::<()>().await;
}

/// Receive packets on `ports` into a buffer of `buf_len` bytes, leaving them unread for a
/// while after the first one, and reopening the sockets then if `reopen`.
async fn receive(
    ot: OpenThread<'_>,
    ports: &[u16],
    buf_len: usize,
    reopen: bool,
) -> Result<(), OtError> {
    wait_attached(&ot).await;

    let mut sockets = bind(&ot, ports)?;

    let addr = loop {
        if let Some(addr) = ml_eid(&ot) {
            break addr;
        }

        ot.wait_changed().await;
    };

    println!("LISTENING {addr}");

    sockets[0].wait_recv_available().await?;
    Timer::after(READ_DELAY).await;

    if reopen {
        // The new sockets take the slots of the old ones, which still have packets queued
        sockets.clear();
        sockets = bind(&ot, ports)?;
    }

    let mut buf = [0; PACKET_LEN];
    let buf = &mut buf[..buf_len];

    for (socket, port) in sockets.iter().zip(ports) {
        let local = SocketAddrV6::new(addr, *port, 0, 0);
        let (received, truncated) = read_all(socket, local, buf).await?;

        println!("RECEIVED {port}: {}", seq_list(&received));
        println!("TRUNCATED {port}: {}", seq_list(&truncated));
    }

    Ok(())
}

/// Read the packets of `socket`, bound to `local`, into `buf` until none comes for a while.
///
/// Returns the sequence numbers of the packets that fit, and of those that did not.
async fn read_all(
    socket: &UdpSocket<'_>,
    local: SocketAddrV6,
    buf: &mut [u8],
) -> Result<(Vec<u16>, Vec<u16>), OtError> {
    let mut received = Vec::new();
    let mut truncated = Vec::new();

    loop {
        let result = match select(socket.recv(buf), Timer::after(QUIET)).await {
            Either::First(result) => result,
            Either::Second(()) => break,
        };

        let seq = u16::from_be_bytes([buf[0], buf[1]]);

        match result {
            Ok((len, packet_local, peer)) => {
                // The addresses come back from the header in front of the queued payload
                if packet_local != local || peer.ip().is_unspecified() || peer.port() == 0 {
                    println!("FAIL a packet from {peer} to {packet_local}, expected to {local}");
                    std::process::exit(1);
                }

                if buf[..len] != packet(seq) {
                    println!("FAIL packet {seq} has the wrong content");
                    std::process::exit(1);
                }

                received.push(seq);
            }
            // Longer than `buf`: what fits is read, the rest is dropped
            Err(err) if err.into_inner() == otError_OT_ERROR_NO_BUFS => {
                if buf[..] != packet(seq)[..buf.len()] {
                    println!("FAIL truncated packet {seq} has the wrong content");
                    std::process::exit(1);
                }

                truncated.push(seq);
            }
            Err(err) => return Err(err),
        }
    }

    Ok((received, truncated))
}

/// Send packets to `address`: to each port of `targets` in turn, its count, back to back.
async fn send(
    ot: OpenThread<'_>,
    address: Ipv6Addr,
    targets: &[(u16, u16)],
) -> Result<(), OtError> {
    wait_attached(&ot).await;

    let socket = UdpSocket::bind(
        ot.clone(),
        &SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
    )?;

    for &(port, count) in targets {
        let receiver = SocketAddrV6::new(address, port, 0, 0);

        for seq in 0..count {
            socket.send(&packet(seq), None, &receiver).await?;
        }
    }

    println!(
        "SENT {}",
        targets.iter().map(|(_, count)| count).sum::<u16>()
    );

    Ok(())
}

/// Bind a socket to each of `ports`.
fn bind<'a>(ot: &OpenThread<'a>, ports: &[u16]) -> Result<Vec<UdpSocket<'a>>, OtError> {
    ports
        .iter()
        .map(|port| {
            UdpSocket::bind(
                ot.clone(),
                &SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, *port, 0, 0),
            )
        })
        .collect()
}

/// The packet with sequence number `seq`.
fn packet(seq: u16) -> [u8; PACKET_LEN] {
    let mut packet = [seq as u8; PACKET_LEN];
    packet[..2].copy_from_slice(&seq.to_be_bytes());

    packet
}

/// `seqs`, comma-separated.
fn seq_list(seqs: &[u16]) -> String {
    seqs.iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Wait until the node is attached to the network.
async fn wait_attached(ot: &OpenThread<'_>) {
    while !matches!(
        ot.device_role(),
        DeviceRole::Child | DeviceRole::Router | DeviceRole::Leader
    ) {
        ot.wait_changed().await;
    }
}

/// The node's mesh-local EID: its address that is neither link-local nor a locator.
fn ml_eid(ot: &OpenThread<'_>) -> Option<Ipv6Addr> {
    let mut ml_eid = None;

    ot.ipv6_addrs(|addr| {
        if let Some((addr, _)) = addr {
            let segments = addr.segments();
            let link_local = segments[0] == 0xfe80;
            let locator = segments[4..7] == [0, 0xff, 0xfe00];

            if !link_local && !locator && ml_eid.is_none() {
                ml_eid = Some(addr);
            }
        }

        Ok(())
    })
    .unwrap();

    ml_eid
}

#[embassy_executor::task]
async fn run_ot(
    ot: OpenThread<'static>,
    radio: MacRadio<'static, SimRadio, EmbassyTimeTimer>,
) -> ! {
    ot.run(radio).await
}
