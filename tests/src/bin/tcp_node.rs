//! A TCP simulation node: the native `TcpListener` / `TcpSocket` API on the
//! UDP-multicast [`SimRadio`] medium, for the `tcp` integration test.
//!
//! Invocation (the port base of the medium comes from `PORT_BASE`):
//! - `tcp_node <node id> server <port>`: forms the network and echoes back what
//!   each client sends until the client ends its stream. Prints
//!   `LISTENING <address>` once it accepts, and `ECHOED <bytes>` per client.
//! - `tcp_node <node id> client <address> <port> <bytes>`: joins the network,
//!   sends `<bytes>` bytes to the server while another task reads the echo, and
//!   prints `OK <bytes>` once the echo matched and the connection is closed, or
//!   `FAIL <reason>` and exits with 1.
//!
//! The nodes use the sockets through `embedded-io-async`'s `Read` and `Write`; the
//! client's two tasks share the socket as `&TcpSocket`.
//!
//! The node keeps running after its work is done; the test ends it.

use core::future::{poll_fn, Future};
use core::net::{Ipv6Addr, SocketAddrV6};
use core::pin::pin;

use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;

use embedded_io_async::{Read, Write};

use log::info;

use openthread::{
    DeviceRole, OpenThread, OtError, OtOptions, OtResources, OtTcpResources, Radio,
    SimpleRamSettings, TcpListener, TcpSocket,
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

/// The period of the payload pattern; it does not divide the buffer sizes, so
/// misordered data shows.
const PATTERN_PERIOD: usize = 251;

/// How often a client task may be polled per `read` or `write` call, plus
/// `EXTRA_POLLS`. Tasks that keep waking each other are polled far more.
const POLLS_PER_CALL: usize = 4;

/// See `POLLS_PER_CALL`.
const EXTRA_POLLS: usize = 32;

/// What a client task moved, and how often it was polled for it.
struct Counted {
    /// The bytes moved.
    bytes: usize,
    /// The `read` or `write` calls.
    calls: usize,
    /// How often the task was polled.
    polls: usize,
}

/// What the node does.
enum Role {
    /// Echo back what clients send.
    Server { port: u16 },
    /// Send `len` bytes to `server` and check the echo.
    Client { server: SocketAddrV6, len: usize },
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
        "usage: tcp_node <node id> server <port> | tcp_node <node id> client <address> <port> <bytes>";

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();

    let node_id = args.first().and_then(|id| id.parse().ok()).expect(USAGE);

    let role = match &args[1..] {
        ["server", port] => Role::Server {
            port: port.parse().expect(USAGE),
        },
        ["client", address, port, len] => Role::Client {
            server: SocketAddrV6::new(
                address.parse().expect(USAGE),
                port.parse().expect(USAGE),
                0,
                0,
            ),
            len: len.parse().expect(USAGE),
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
    static OT_TCP_RESOURCES: StaticCell<OtTcpResources> = StaticCell::new();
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
        OtOptions::new().tcp(OT_TCP_RESOURCES.init(OtTcpResources::new())),
    )
    .unwrap();

    spawner.spawn(run_ot(ot.clone(), radio).unwrap());

    ot.set_active_dataset_tlv_hexstr(DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();

    let result = match role {
        Role::Server { port } => serve(ot, port).await,
        Role::Client { server, len } => run_client(spawner, ot, server, len).await,
    };

    if let Err(err) = result {
        println!("FAIL {err}");
        std::process::exit(1);
    }

    // Keep running, so that OpenThread still answers the peer; the test ends the process
    core::future::pending::<()>().await;
}

/// Echo back what each client sends until it ends its stream.
async fn serve(ot: OpenThread<'_>, port: u16) -> Result<(), OtError> {
    wait_attached(&ot).await;

    let listener = TcpListener::bind(
        ot.clone(),
        &SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0),
    )?;

    let addr = loop {
        if let Some(addr) = ml_eid(&ot) {
            break addr;
        }

        ot.wait_changed().await;
    };

    println!("LISTENING {addr}");

    let mut buf = [0; 512];

    loop {
        let (mut socket, peer) = listener.accept().await?;
        info!("Accepted a connection from {peer}");

        let mut total = 0;

        loop {
            let len = Read::read(&mut socket, &mut buf).await?;
            if len == 0 {
                break;
            }

            socket.write_all(&buf[..len]).await?;
            total += len;
        }

        socket.close().await?;

        println!("ECHOED {total}");
    }
}

/// Send `len` bytes to `server` while another task reads the echo, and check it.
///
/// Also check that the two tasks do not keep waking each other.
async fn run_client(
    spawner: Spawner,
    ot: OpenThread<'static>,
    server: SocketAddrV6,
    len: usize,
) -> Result<(), OtError> {
    static SOCKET: StaticCell<TcpSocket<'static>> = StaticCell::new();
    static RECEIVED: Signal<CriticalSectionRawMutex, Result<Counted, OtError>> = Signal::new();

    wait_attached(&ot).await;

    let socket = &*SOCKET.init(TcpSocket::connect(ot, &server).await?);
    info!("Connected to {server}");

    spawner.spawn(receive_task(socket, &RECEIVED).unwrap());

    let (calls, polls) = count_polls(send(socket, len)).await;
    let sent = Counted {
        bytes: len,
        calls: calls?,
        polls,
    };

    let received = RECEIVED.wait().await?;

    if received.bytes != len {
        println!(
            "FAIL the echo has {} bytes rather than {len}",
            received.bytes
        );
        std::process::exit(1);
    }

    for (task, counted) in [("sending", &sent), ("receiving", &received)] {
        info!(
            "The {task} task was polled {} times for {} calls",
            counted.polls, counted.calls
        );

        if counted.polls > POLLS_PER_CALL * counted.calls + EXTRA_POLLS {
            println!(
                "FAIL the {task} task was polled {} times for {} calls",
                counted.polls, counted.calls
            );
            std::process::exit(1);
        }
    }

    socket.close().await?;

    println!("OK {}", received.bytes);

    Ok(())
}

/// Write `len` bytes of the pattern to `socket`, then end the stream.
///
/// Returns the number of `write` and `flush` calls.
async fn send(mut socket: &TcpSocket<'_>, len: usize) -> Result<usize, OtError> {
    let mut chunk = [0; 300];
    let mut sent = 0;
    let mut calls = 0;

    while sent < len {
        let chunk_len = chunk.len().min(len - sent);
        for (index, byte) in chunk[..chunk_len].iter_mut().enumerate() {
            *byte = pattern(sent + index);
        }

        sent += Write::write(&mut socket, &chunk[..chunk_len]).await?;
        calls += 1;
    }

    Write::flush(&mut socket).await?;
    socket.send_end_of_stream()?;

    Ok(calls + 1)
}

/// Read the echo from `socket` until the peer ends its stream, and check it.
async fn receive(mut socket: &TcpSocket<'_>) -> Result<(usize, usize), OtError> {
    let mut buf = [0; 512];
    let mut received = 0;
    let mut calls = 0;

    loop {
        let read = Read::read(&mut socket, &mut buf).await?;
        calls += 1;

        if read == 0 {
            break Ok((received, calls));
        }

        for (index, byte) in buf[..read].iter().enumerate() {
            if *byte != pattern(received + index) {
                println!("FAIL the echo differs at byte {}", received + index);
                std::process::exit(1);
            }
        }

        received += read;
    }
}

/// Run `fut` and count how often it is polled.
async fn count_polls<F: Future>(fut: F) -> (F::Output, usize) {
    let mut fut = pin!(fut);
    let mut polls = 0;

    let output = poll_fn(|cx| {
        polls += 1;
        fut.as_mut().poll(cx)
    })
    .await;

    (output, polls)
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

/// The payload byte at `offset`.
fn pattern(offset: usize) -> u8 {
    (offset % PATTERN_PERIOD) as u8
}

#[embassy_executor::task]
async fn receive_task(
    socket: &'static TcpSocket<'static>,
    received: &'static Signal<CriticalSectionRawMutex, Result<Counted, OtError>>,
) {
    let (result, polls) = count_polls(receive(socket)).await;

    received.signal(result.map(|(bytes, calls)| Counted {
        bytes,
        calls,
        polls,
    }));
}

#[embassy_executor::task]
async fn run_ot(
    ot: OpenThread<'static>,
    radio: MacRadio<'static, SimRadio, EmbassyTimeTimer>,
) -> ! {
    ot.run(radio).await
}
