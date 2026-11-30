//! Host example driving a remote OpenThread RCP over serial, demonstrating the
//! usage of OpenThread native TCP sockets.
//!
//! Runs the full OpenThread stack on a Linux/macOS host and talks to a stock
//! `ot-rcp` radio co-processor over a serial port (the `spinel` protocol). It
//! provisions an MTD device with fixed Thread network settings, waits for it to
//! connect, and then echoes back what TCP clients send to it.
//!
//! Set the serial device with `RCP_SERIAL` (default `/dev/ttyACM0`), the baud
//! rate with `RCP_BAUD` (default 115200; e.g. 460800 for ESP32XX RCPs) and,
//! optionally, the network with `THREAD_DATASET` (a hex TLV string).

use core::net::{Ipv6Addr, SocketAddrV6};

use embassy_executor::{Executor, Spawner};

use log::info;

use openthread::spinel::{
    SerialPort, SpinelRadio, SpinelRadioResources, UartSpinelTransport, UartTransportResources,
};
use openthread::{
    BytesFmt, OpenThread, OtError, OtOptions, OtResources, OtTcpResources, Radio,
    SimpleRamSettings, TcpListener, TcpSocket,
};

use rand::rngs::{StdRng, SysRng};
use rand::{Rng, SeedableRng};

use static_cell::{ConstStaticCell, StaticCell};

// Linked for its `utoa`/`strtoul` C symbols, which OpenThread's C references.
use tinyrlibc as _;

const BOUND_PORT: u16 = 1212;

const TCP_MAX_SOCKETS: usize = 2;
const TCP_MAX_LISTENERS: usize = 1;

const DEFAULT_SERIAL: &str = "/dev/ttyACM0";
const DEFAULT_BAUD: u32 = 115_200;

const THREAD_DATASET: &str = match option_env!("THREAD_DATASET") {
    Some(dataset) => dataset,
    None => "000300001901020fd80208b566147d38e384200e080000639c5d67a3bd0510c490f58d4be0d5eaeb0f09b395d1ae17030d4e4553542d50414e2d304644380708fd7d4f8232cb00000410a7e08419ae47c177fb91bcfcec789aa50c0402a0f77835060004001fffe0",
};

static EXECUTOR: StaticCell<Executor> = StaticCell::new();

fn main() {
    // Default to `info`; `RUST_LOG` overrides (e.g. `RUST_LOG=trace` surfaces
    // the OpenThread C-stack logs when built with a verbose `OT_LOG_LEVEL`).
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();

    let executor = EXECUTOR.init(Executor::new());
    executor.run(|spawner| spawner.spawn(main_task(spawner).unwrap()));
}

#[embassy_executor::task]
async fn main_task(spawner: Spawner) {
    let serial_path = std::env::var("RCP_SERIAL").unwrap_or_else(|_| DEFAULT_SERIAL.into());
    let baud = std::env::var("RCP_BAUD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_BAUD);

    info!("Starting; opening RCP serial {serial_path} @ {baud} baud");

    // A `'static` RNG (OpenThread stores the reference), seeded from the OS.
    static RNG: StaticCell<StdRng> = StaticCell::new();
    let rng = RNG.init(StdRng::try_from_rng(&mut SysRng).unwrap());

    // A random EUI-64 for this host node.
    let mut ieee_eui64 = [0u8; 8];
    rng.fill_bytes(&mut ieee_eui64);

    static OT_RESOURCES: StaticCell<OtResources> = StaticCell::new();
    static OT_TCP_RESOURCES: StaticCell<OtTcpResources<TCP_MAX_SOCKETS, TCP_MAX_LISTENERS>> =
        StaticCell::new();
    static OT_SETTINGS_BUF: StaticCell<[u8; 1024]> = StaticCell::new();
    static OT_SETTINGS: StaticCell<SimpleRamSettings> = StaticCell::new();

    let ot_resources = OT_RESOURCES.init(OtResources::new());
    let ot_tcp_resources = OT_TCP_RESOURCES.init(OtTcpResources::new());
    let ot_settings_buf = OT_SETTINGS_BUF.init([0; 1024]);
    let ot_settings = OT_SETTINGS.init(SimpleRamSettings::new(ot_settings_buf));

    // The remote radio: a `SpinelRadio` over the host serial port (HDLC-framed).
    // Unlike the embedded examples there is no `ProxyRadio` / high-priority
    // executor split — serial I/O is not latency-critical, so the radio runs
    // directly in `OpenThread::run`.
    // The radio/transport buffers, in `const`-constructed statics (`.bss`), so
    // they never travel through the stack.
    static RADIO_RESOURCES: ConstStaticCell<SpinelRadioResources> =
        ConstStaticCell::new(SpinelRadioResources::new());
    static UART_RESOURCES: ConstStaticCell<UartTransportResources> =
        ConstStaticCell::new(UartTransportResources::new());

    let serial = SerialPort::open(&serial_path, baud).expect("open RCP serial");
    let mut radio = SpinelRadio::new(
        UartSpinelTransport::new(serial, UART_RESOURCES.take()),
        RADIO_RESOURCES.take(),
    );
    let radio_caps = radio.init().await.unwrap();

    let ot = OpenThread::new_with(
        ieee_eui64,
        &radio_caps,
        rng,
        ot_settings,
        ot_resources,
        OtOptions::new().tcp(ot_tcp_resources),
    )
    .unwrap();

    spawner.spawn(run_ot(ot.clone(), radio).unwrap());
    spawner.spawn(run_ot_ip_info(ot.clone()).unwrap());

    info!("Dataset: {THREAD_DATASET}");

    ot.set_active_dataset_tlv_hexstr(THREAD_DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();

    let listener = TcpListener::bind(
        ot,
        &SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, BOUND_PORT, 0, 0),
    )
    .unwrap();

    info!("Listening on TCP port {BOUND_PORT}...");

    loop {
        let (socket, peer) = listener.accept().await.unwrap();
        info!("Accepted a connection from {peer}");

        match echo(&socket).await {
            Ok(()) => info!("Connection from {peer} closed"),
            Err(err) => info!("Connection from {peer} failed: {err}"),
        }
    }
}

/// Echo back what the peer sends until it ends its stream, then close the connection.
async fn echo(socket: &TcpSocket<'_>) -> Result<(), OtError> {
    let mut buf = [0u8; 512];

    loop {
        let len = socket.read(&mut buf).await?;
        if len == 0 {
            break;
        }

        info!("Got {}", BytesFmt(&buf[..len]));

        let mut data = &buf[..len];
        while !data.is_empty() {
            let written = socket.write(data).await?;
            data = &data[written..];
        }
    }

    socket.close().await
}

#[embassy_executor::task]
async fn run_ot(
    ot: OpenThread<'static>,
    radio: SpinelRadio<'static, UartSpinelTransport<'static, SerialPort>>,
) -> ! {
    ot.run(radio).await
}

#[embassy_executor::task]
async fn run_ot_ip_info(ot: OpenThread<'static>) -> ! {
    let mut cur_addrs = heapless::Vec::<(Ipv6Addr, u8), 4>::new();

    loop {
        let mut addrs = heapless::Vec::<(Ipv6Addr, u8), 4>::new();
        ot.ipv6_addrs(|addr| {
            if let Some(addr) = addr {
                let _ = addrs.push(addr);
            }
            Ok(())
        })
        .unwrap();

        if cur_addrs != addrs {
            info!("Got new IPv6 address(es) from OpenThread: {addrs:?}");
            cur_addrs = addrs;
        }

        ot.wait_changed().await;
    }
}
