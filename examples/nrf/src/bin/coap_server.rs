//! Example demonstrating the usage of the OpenThread CoAP server on top of the
//! nrf-802154 radio driver.
//!
//! The example provisions an MTD device with fixed Thread network settings, and then serves
//! two CoAP resources:
//! - `hello`: a GET request returns a greeting;
//! - `counter`: a GET request returns the value of a counter, a POST request increments it.
//!   Clients can subscribe to it (observe it): they get a notification each time it changes.
//!
//! Use them from the OpenThread CLI of another node, after `coap start`:
//! `coap get <address> counter`, `coap post <address> counter con`,
//! `coap observe <address> counter`. Or with the `coap_client` example of `examples/std`.
//!
//! Needs the `coap` feature, which builds OpenThread from source, as the prebuilt libraries
//! have no CoAP: `cargo run --release --bin coap_server --features coap`.

#![no_std]
#![no_main]

use core::fmt::Write as _;
use core::net::Ipv6Addr;

use defmt::info;

use embassy_executor::Spawner;

use embassy_futures::select::{select, Either};

use embedded_alloc::LlffHeap as Heap;

use nrf_802154::Radio;
use nrf_mpsl::raw::mpsl_clock_lfclk_cfg_t;
use nrf_mpsl::MultiprotocolServiceLayer;

use openthread::{
    CoapCode, CoapContentFormat, CoapRequest, CoapResource, OpenThread, OtCoapResources, OtError,
    OtOptions, OtResources, Radio as _, SimpleRamSettings, COAP_DEFAULT_PORT,
};
use openthread_driver_nrf::NrfRadio;
use openthread_examples_nrf::{Irqs, Rng};

use rand_core::RngCore;

use static_cell::StaticCell;

use tinyrlibc as _;

use {defmt_rtt as _, panic_probe as _};

macro_rules! mk_static {
    ($t:ty) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        #[deny(unused_attributes)]
        let x = STATIC_CELL.uninit();
        x
    }};
    ($t:ty,$val:expr) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        #[deny(unused_attributes)]
        let x = STATIC_CELL.uninit().write($val);
        x
    }};
}

const COAP_RESOURCES: usize = 2;
// One for each notification that waits for its acknowledgement; they go one by one.
const COAP_REQUESTS: usize = 1;
// The requests to these resources are small.
const COAP_RX_SZ: usize = 512;

/// How many clients can subscribe to `counter`.
const MAX_OBSERVERS: usize = 2;

const THREAD_DATASET: &str = if let Some(dataset) = option_env!("THREAD_DATASET") {
    dataset
} else {
    "000300001901020fd80208b566147d38e384200e080000639c5d67a3bd0510c490f58d4be0d5eaeb0f09b395d1ae17030d4e4553542d50414e2d304644380708fd7d4f8232cb00000410a7e08419ae47c177fb91bcfcec789aa50c0402a0f77835060004001fffe0"
};

static MPSL: StaticCell<MultiprotocolServiceLayer<'static>> = StaticCell::new();

#[embassy_executor::task]
async fn mpsl_task(mpsl: &'static MultiprotocolServiceLayer<'static>) -> ! {
    mpsl.run().await
}

// Only needed for tinyrlibc's alloc functions which won't be called at runtime.
//
// If the firmware would not use or need heap allocation for other purposes, this could be replaced
// with stub impls of `calloc` and `free` that panic with `unimplemented!()`,
// and the `#[global_allocator]` attribute could be removed.
#[global_allocator]
static HEAP: Heap = Heap::empty();

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = openthread_examples_nrf::init();

    info!("Starting...");

    let lfclk_cfg = mpsl_clock_lfclk_cfg_t {
        source: nrf_mpsl::raw::MPSL_CLOCK_LF_SRC_RC as u8,
        rc_ctiv: nrf_mpsl::raw::MPSL_RECOMMENDED_RC_CTIV as u8,
        rc_temp_ctiv: nrf_mpsl::raw::MPSL_RECOMMENDED_RC_TEMP_CTIV as u8,
        accuracy_ppm: nrf_mpsl::raw::MPSL_DEFAULT_CLOCK_ACCURACY_PPM as u16,
        skip_wait_lfclk_started: nrf_mpsl::raw::MPSL_DEFAULT_SKIP_WAIT_LFCLK_STARTED != 0,
    };

    let mpsl_p = openthread_examples_nrf::mpsl_peripherals!(p);
    let mpsl = MPSL.init(MultiprotocolServiceLayer::new(mpsl_p, Irqs, lfclk_cfg).unwrap());
    spawner.spawn(mpsl_task(mpsl).unwrap());

    let rng = mk_static!(Rng<'static>, openthread_examples_nrf::rng!(p));

    let mut ieee_eui64 = [0; 8];
    RngCore::fill_bytes(rng, &mut ieee_eui64);

    let ot_resources = mk_static!(OtResources, OtResources::new());
    let ot_coap_resources = mk_static!(
        OtCoapResources<COAP_RESOURCES, COAP_REQUESTS, COAP_RX_SZ>,
        OtCoapResources::new()
    );
    let ot_settings_buf = mk_static!([u8; 1024], [0; 1024]);

    let ot_settings = mk_static!(SimpleRamSettings, SimpleRamSettings::new(ot_settings_buf));

    let radio = Radio::new(
        p.RADIO,
        openthread_examples_nrf::radio_peripherals!(p),
        Irqs,
        mpsl,
    );
    let mut radio = NrfRadio::new(radio);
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

    info!("Dataset: {}", THREAD_DATASET);

    ot.set_active_dataset_tlv_hexstr(THREAD_DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();
    ot.coap_start(COAP_DEFAULT_PORT).unwrap();

    let hello = CoapResource::register(ot.clone(), "hello").unwrap();
    let counter = CoapResource::register(ot.clone(), "counter").unwrap();

    info!(
        "Serving the CoAP resources `hello` and `counter` on port {}...",
        COAP_DEFAULT_PORT
    );

    let err = match select(serve_hello(&ot, &hello), serve_counter(&ot, &counter)).await {
        Either::First(err) | Either::Second(err) => err,
    };

    panic!("Serving failed: {}", err);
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
            respond(ot, &request, CoapCode::CONTENT, "Hello from OpenThread")
        } else {
            ot.coap_respond(&request, CoapCode::METHOD_NOT_ALLOWED, None, &[])
        };

        if let Err(err) = result {
            info!("Failed to respond: {}", err);
        }
    }
}

/// Answer the requests of the `counter` resource, and notify its subscribers when it
/// changes.
async fn serve_counter(ot: &OpenThread<'_>, counter: &CoapResource<'_>) -> OtError {
    let mut buf = [0u8; 64];
    let mut count = 0u32;
    let mut observers = heapless::Vec::<CoapRequest, MAX_OBSERVERS>::new();

    loop {
        let request = match counter.recv(&mut buf).await {
            Ok((request, _)) => request,
            Err(err) => break err,
        };

        info!("Got {} for `counter` from {}", request.code, request.peer);

        let result = match (request.code, request.observe) {
            // A new subscriber: the first notification answers its request. With no room
            // for it, the plain response tells the client that it is not subscribed.
            (CoapCode::GET, Some(0)) if !observers.is_full() => {
                let result = notify(ot, &request, count).await;

                if result.is_ok() {
                    info!("{} subscribed", request.peer);
                    let _ = observers.push(request);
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

                respond(ot, &request, CoapCode::CONTENT, &value_str(count))
            }
            (CoapCode::POST, _) => {
                count += 1;

                let result = respond(ot, &request, CoapCode::CHANGED, &value_str(count));

                // Tell the subscribers; forget those that are gone
                let mut index = 0;
                while index < observers.len() {
                    if let Err(err) = notify(ot, &observers[index], count).await {
                        info!("Dropped subscriber {}: {}", observers[index].peer, err);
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
            info!("Failed to respond: {}", err);
        }
    }
}

/// Answer `request` with `code` and `text`.
fn respond(
    ot: &OpenThread<'_>,
    request: &CoapRequest,
    code: CoapCode,
    text: &str,
) -> Result<(), OtError> {
    ot.coap_respond(
        request,
        code,
        Some(CoapContentFormat::TEXT_PLAIN),
        text.as_bytes(),
    )
}

/// Notify `observer` of the counter value `count`.
async fn notify(ot: &OpenThread<'_>, observer: &CoapRequest, count: u32) -> Result<(), OtError> {
    ot.coap_notify(
        observer,
        CoapCode::CONTENT,
        Some(CoapContentFormat::TEXT_PLAIN),
        value_str(count).as_bytes(),
    )
    .await
}

/// The counter value `count`, as text.
fn value_str(count: u32) -> heapless::String<10> {
    let mut value = heapless::String::new();
    let _ = write!(value, "{count}");

    value
}

#[embassy_executor::task]
async fn run_ot(ot: OpenThread<'static>, radio: NrfRadio<'static>) -> ! {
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
            info!("Got new IPv6 address(es) from OpenThread: {:?}", addrs);

            cur_addrs = addrs;
        }

        ot.wait_changed().await;
    }
}
