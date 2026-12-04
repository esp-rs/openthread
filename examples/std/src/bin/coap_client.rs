//! Host example driving a remote OpenThread RCP over serial, demonstrating the
//! usage of the OpenThread CoAP client.
//!
//! Runs the full OpenThread stack on a Linux/macOS host and talks to a stock
//! `ot-rcp` radio co-processor over a serial port (the `spinel` protocol). It
//! provisions an MTD device with fixed Thread network settings, and waits for it
//! to connect. Then it looks for a node that runs the `coap_server` example,
//! with a request to all Thread nodes (the realm-local all-nodes address
//! `ff03::1`). It subscribes to the `counter` of that node, and increments it
//! every few seconds; each change comes back as a notification.
//!
//! Set the serial device with `RCP_SERIAL` (default `/dev/ttyACM0`), the baud
//! rate with `RCP_BAUD` (default 115200; e.g. 460800 for ESP32XX RCPs) and,
//! optionally, the network with `THREAD_DATASET` (a hex TLV string).

use core::net::{Ipv6Addr, SocketAddrV6};

use embassy_executor::{Executor, Spawner};
use embassy_futures::select::{select, Either};
use embassy_time::{with_timeout, Duration, Timer};

use log::info;

use openthread::spinel::{
    SerialPort, SpinelRadio, SpinelRadioResources, UartSpinelTransport, UartTransportResources,
};
use openthread::{
    CoapCode, CoapType, OpenThread, OtCoapResources, OtError, OtOptions, OtResources, Radio,
    SimpleRamSettings, COAP_DEFAULT_PORT,
};

use rand::rngs::{StdRng, SysRng};
use rand::{Rng, SeedableRng};

use static_cell::{ConstStaticCell, StaticCell};

// Linked for its `utoa`/`strtoul` C symbols, which OpenThread's C references.
use tinyrlibc as _;

/// The realm-local all-nodes address: all nodes of the Thread network.
const ALL_NODES: SocketAddrV6 = SocketAddrV6::new(
    Ipv6Addr::new(0xff03, 0, 0, 0, 0, 0, 0, 1),
    COAP_DEFAULT_PORT,
    0,
    0,
);

/// How long to wait for a server to answer.
const FIND_TIMEOUT: Duration = Duration::from_secs(10);

/// How often to increment the counter of the server.
const PERIOD: Duration = Duration::from_secs(5);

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
    // No resources of our own; the subscription and one request at a time
    static OT_COAP_RESOURCES: StaticCell<OtCoapResources<0, 2>> = StaticCell::new();
    static OT_SETTINGS_BUF: StaticCell<[u8; 1024]> = StaticCell::new();
    static OT_SETTINGS: StaticCell<SimpleRamSettings> = StaticCell::new();

    let ot_resources = OT_RESOURCES.init(OtResources::new());
    let ot_coap_resources = OT_COAP_RESOURCES.init(OtCoapResources::new());
    let ot_settings_buf = OT_SETTINGS_BUF.init([0; 1024]);
    let ot_settings = OT_SETTINGS.init(SimpleRamSettings::new(ot_settings_buf));

    // The remote radio: a `SpinelRadio` over the host serial port (HDLC-framed).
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
        OtOptions::new().coap(ot_coap_resources),
    )
    .unwrap();

    spawner.spawn(run_ot(ot.clone(), radio).unwrap());

    info!("Dataset: {THREAD_DATASET}");

    ot.set_active_dataset_tlv_hexstr(THREAD_DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();
    ot.coap_start(COAP_DEFAULT_PORT).unwrap();

    while !ot.device_role().is_connected() {
        ot.wait_changed().await;
    }

    info!("Connected to the Thread network");

    loop {
        let server = match with_timeout(FIND_TIMEOUT, find_server(&ot)).await {
            Ok(Ok(server)) => server,
            Ok(Err(err)) => {
                info!("Looking for a server failed: {err}");
                Timer::after(PERIOD).await;
                continue;
            }
            Err(_) => {
                info!("No server answered, trying again");
                continue;
            }
        };

        // Follow its counter until it stops answering, then look for a server again
        let err = follow(&ot, &server).await;
        info!("Lost {server}: {err}");
    }
}

/// Find a node with the `hello` resource of the `coap_server` example.
///
/// Returns its address.
async fn find_server(ot: &OpenThread<'_>) -> Result<SocketAddrV6, OtError> {
    let mut buf = [0u8; 64];

    // A request to a group must be non-confirmable
    let (response, len) = ot
        .coap_request(
            &ALL_NODES,
            CoapType::NonConfirmable,
            CoapCode::GET,
            "hello",
            None,
            &[],
            &mut buf,
        )
        .await?;

    info!(
        "{} answered {}: {}",
        response.peer,
        response.code,
        String::from_utf8_lossy(&buf[..len])
    );

    Ok(response.peer)
}

/// Subscribe to the counter of `server`, and increment it every `PERIOD`,
/// until a request fails or the subscription ends.
///
/// Returns why it stopped.
async fn follow(ot: &OpenThread<'_>, server: &SocketAddrV6) -> OtError {
    let subscription = match ot.coap_observe(server, "counter") {
        Ok(subscription) => subscription,
        Err(err) => return err,
    };

    let mut buf = [0u8; 64];
    let mut response_buf = [0u8; 64];

    loop {
        match select(subscription.recv(&mut buf), Timer::after(PERIOD)).await {
            Either::First(Ok((response, len))) => info!(
                "Counter of {server}: {} (notification {:?})",
                String::from_utf8_lossy(&buf[..len]),
                response.observe
            ),
            Either::First(Err(err)) => return err,
            Either::Second(()) => {
                let result = ot
                    .coap_request(
                        server,
                        CoapType::Confirmable,
                        CoapCode::POST,
                        "counter",
                        None,
                        &[],
                        &mut response_buf,
                    )
                    .await;

                if let Err(err) = result {
                    return err;
                }
            }
        }
    }
}

#[embassy_executor::task]
async fn run_ot(
    ot: OpenThread<'static>,
    radio: SpinelRadio<'static, UartSpinelTransport<'static, SerialPort>>,
) -> ! {
    ot.run(radio).await
}
