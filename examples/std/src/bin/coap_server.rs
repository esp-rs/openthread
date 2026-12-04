//! Host example driving a remote OpenThread RCP over serial, demonstrating the
//! usage of the OpenThread CoAP server.
//!
//! Runs the full OpenThread stack on a Linux/macOS host and talks to a stock
//! `ot-rcp` radio co-processor over a serial port (the `spinel` protocol). It
//! provisions an MTD device with fixed Thread network settings, and then serves
//! two CoAP resources:
//! - `hello`: a GET request returns a greeting;
//! - `counter`: a GET request returns the value of a counter, a POST request
//!   increments it. Clients can subscribe to it (observe it): they get a
//!   notification each time it changes.
//!
//! The `coap_client` example uses them. So can the OpenThread CLI of another
//! node, after `coap start`: `coap get <address> counter`, `coap post <address>
//! counter con`, `coap observe <address> counter`.
//!
//! Set the serial device with `RCP_SERIAL` (default `/dev/ttyACM0`), the baud
//! rate with `RCP_BAUD` (default 115200; e.g. 460800 for ESP32XX RCPs) and,
//! optionally, the network with `THREAD_DATASET` (a hex TLV string).

use core::net::Ipv6Addr;

use embassy_executor::{Executor, Spawner};
use embassy_futures::select::{select, Either};

use log::info;

use openthread::spinel::{
    SerialPort, SpinelRadio, SpinelRadioResources, UartSpinelTransport, UartTransportResources,
};
use openthread::{
    CoapCode, CoapContentFormat, CoapRequest, CoapResource, OpenThread, OtCoapResources, OtError,
    OtOptions, OtResources, Radio, SimpleRamSettings, COAP_DEFAULT_PORT,
};

use rand::rngs::{StdRng, SysRng};
use rand::{Rng, SeedableRng};

use static_cell::{ConstStaticCell, StaticCell};

// Linked for its `utoa`/`strtoul` C symbols, which OpenThread's C references.
use tinyrlibc as _;

const COAP_RESOURCES: usize = 2;
// One for each notification that waits for its acknowledgement; they go one by one.
const COAP_REQUESTS: usize = 1;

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
    static OT_COAP_RESOURCES: StaticCell<OtCoapResources<COAP_RESOURCES, COAP_REQUESTS>> =
        StaticCell::new();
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
    spawner.spawn(run_ot_ip_info(ot.clone()).unwrap());

    info!("Dataset: {THREAD_DATASET}");

    ot.set_active_dataset_tlv_hexstr(THREAD_DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();
    ot.coap_start(COAP_DEFAULT_PORT).unwrap();

    let hello = CoapResource::register(ot.clone(), "hello").unwrap();
    let counter = CoapResource::register(ot.clone(), "counter").unwrap();

    info!("Serving the CoAP resources `hello` and `counter` on port {COAP_DEFAULT_PORT}...");

    let err = match select(serve_hello(&ot, &hello), serve_counter(&ot, &counter)).await {
        Either::First(err) | Either::Second(err) => err,
    };

    panic!("Serving failed: {err}");
}

/// Answer the requests of the `hello` resource.
async fn serve_hello(ot: &OpenThread<'_>, hello: &CoapResource<'_>) -> OtError {
    let mut buf = [0u8; 64];

    loop {
        let request = match hello.recv(&mut buf).await {
            Ok((request, _)) => request,
            Err(err) => break err,
        };

        info!("Got {} for `hello` from {}", request.code, request.peer);

        let result = if request.code == CoapCode::GET {
            ot.coap_respond(
                &request,
                CoapCode::CONTENT,
                Some(CoapContentFormat::TEXT_PLAIN),
                b"Hello from OpenThread",
            )
        } else {
            ot.coap_respond(&request, CoapCode::METHOD_NOT_ALLOWED, None, &[])
        };

        if let Err(err) = result {
            info!("Failed to respond: {err}");
        }
    }
}

/// Answer the requests of the `counter` resource, and notify its subscribers when
/// it changes.
async fn serve_counter(ot: &OpenThread<'_>, counter: &CoapResource<'_>) -> OtError {
    let mut buf = [0u8; 64];
    let mut count = 0u32;
    let mut observers = Vec::<CoapRequest>::new();

    loop {
        let request = match counter.recv(&mut buf).await {
            Ok((request, _)) => request,
            Err(err) => break err,
        };

        info!("Got {} for `counter` from {}", request.code, request.peer);

        let value = count.to_string();

        let result = match (request.code, request.observe) {
            // A new subscriber: the first notification answers its request
            (CoapCode::GET, Some(0)) => {
                let result = notify(ot, &request, &value).await;

                if result.is_ok() {
                    info!("{} subscribed", request.peer);
                    observers.push(request);
                }

                result
            }
            (CoapCode::GET, observe) => {
                if observe == Some(1) {
                    info!("{} unsubscribed", request.peer);
                    observers.retain(|observer| {
                        observer.peer != request.peer || observer.token != request.token
                    });
                }

                respond(ot, &request, CoapCode::CONTENT, &value)
            }
            (CoapCode::POST, _) => {
                count += 1;

                let value = count.to_string();
                let result = respond(ot, &request, CoapCode::CHANGED, &value);

                // Tell the subscribers; forget those that are gone
                let mut index = 0;
                while index < observers.len() {
                    if let Err(err) = notify(ot, &observers[index], &value).await {
                        info!("Dropped subscriber {}: {err}", observers[index].peer);
                        observers.remove(index);
                    } else {
                        index += 1;
                    }
                }

                result
            }
            _ => ot.coap_respond(&request, CoapCode::METHOD_NOT_ALLOWED, None, &[]),
        };

        if let Err(err) = result {
            info!("Failed to respond: {err}");
        }
    }
}

/// Answer `request` with `code` and `value`.
fn respond(
    ot: &OpenThread<'_>,
    request: &CoapRequest,
    code: CoapCode,
    value: &str,
) -> Result<(), OtError> {
    ot.coap_respond(
        request,
        code,
        Some(CoapContentFormat::TEXT_PLAIN),
        value.as_bytes(),
    )
}

/// Notify `observer` of `value`.
async fn notify(ot: &OpenThread<'_>, observer: &CoapRequest, value: &str) -> Result<(), OtError> {
    ot.coap_notify(
        observer,
        CoapCode::CONTENT,
        Some(CoapContentFormat::TEXT_PLAIN),
        value.as_bytes(),
    )
    .await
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
