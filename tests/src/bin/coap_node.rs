//! A CoAP simulation node: the native CoAP API on the UDP-multicast [`SimRadio`] medium,
//! for the `coap` integration test.
//!
//! Invocation (the port base of the medium comes from `PORT_BASE`):
//! - `coap_node <node id> server`: forms the network, starts CoAP and serves:
//!   - `echo`: answers 2.05 with `<method>|<type>|<content format>|<payload>` and the
//!     content format of the request, reading the requests into a buffer of `ECHO_BUF_LEN`
//!     bytes;
//!   - `slow`: answers 2.05 with `slow <number of the request>`, `SLOW_DELAY` after each
//!     request;
//!   - `hold`: reads no request until `release` gets one, then answers 2.04 to each;
//!   - `release`: answers 2.04;
//!   - `test`: a subscription gets `value <n>`, `n` from 0 on, at once and then every
//!     `NOTIFY_PERIOD`; prints `DEREGISTERED` when a subscription ends.
//!
//!   The RX buffer has room for two `hold` requests and a `release` request. Prints
//!   `LISTENING <address>`.
//! - `coap_node <node id> client <address> <scenario>`: joins the network and runs
//!   `<scenario>` against the server at `<address>`. Prints `RESULT <name> <code> <type>
//!   <content format> <peer address> <payload>` for each response (`-` for no content
//!   format), then `DONE`:
//!   - `requests`: confirmable and non-confirmable requests to `echo`, one with a payload in
//!     `text/plain`, a request for a resource that does not exist, and a non-confirmable
//!     request to the realm-local all-nodes address;
//!   - `full`: a request too large for the RX buffer of the server, one too large for the
//!     buffer `echo` reads into, then four `hold` requests at the same time, and a
//!     `release` request a while later (prints `RESULT hold <codes>`);
//!   - `stale`: a request to `slow` that is given up (prints `RESULT slow-given-up
//!     TIMEOUT`), then a second one, which takes the slot of the first;
//!   - `observe`: subscribes to `test` of the server (a `coap_node` or a CLI node), prints
//!     `NOTIFY <observe> <payload>` for the first response and the next two notifications,
//!     then ends the subscription and prints `CANCELLED`.
//!
//! Prints `FAIL <reason>` and exits with 1 on an error.
//!
//! The node keeps running after its work is done; the test ends it.

use core::net::{Ipv6Addr, SocketAddrV6};

use embassy_executor::Spawner;
use embassy_futures::join::{join, join4};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{Duration, Timer};

use openthread::sys::otError_OT_ERROR_NO_BUFS;
use openthread::{
    CoapCode, CoapContentFormat, CoapRequest, CoapResource, CoapResponse, CoapType, DeviceRole,
    OpenThread, OtCoapResources, OtError, OtOptions, OtResources, Radio, SimpleRamSettings,
    COAP_DEFAULT_PORT,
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

/// The length of the buffer that `echo` reads the requests into.
const ECHO_BUF_LEN: usize = 64;

/// How long `slow` takes to answer.
const SLOW_DELAY: Duration = Duration::from_secs(3);

/// The length of the payload of each `hold` request.
const HOLD_PAYLOAD_LEN: usize = 100;

/// How many bytes a queued request takes besides its payload.
const RX_OVERHEAD: usize = 59;

/// The RX buffer of the server: room for two `hold` requests and a `release` request,
/// but not for three `hold` requests.
const SERVER_RX_SZ: usize = 2 * (RX_OVERHEAD + HOLD_PAYLOAD_LEN) + 2 * RX_OVERHEAD;

/// The length of a payload too large for the RX buffer of the server.
const TOO_LARGE_LEN: usize = 400;

/// How long the client waits for `slow` before giving up.
const GIVE_UP: Duration = Duration::from_secs(1);

/// How long after the `hold` requests the client sends the `release` request.
const RELEASE_DELAY: Duration = Duration::from_secs(2);

/// How many responses of the subscription the client reads before it ends it.
const NOTIFICATIONS: usize = 3;

/// How often the server notifies the subscription to `test`.
const NOTIFY_PERIOD: Duration = Duration::from_secs(1);

/// What the node does.
enum Role {
    /// Serve the resources.
    Server,
    /// Run `scenario` against the server at `address`.
    Client {
        address: Ipv6Addr,
        scenario: Scenario,
    },
}

/// What the client does, see the module docs.
enum Scenario {
    Requests,
    Full,
    Stale,
    Observe,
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
        "usage: coap_node <node id> server | coap_node <node id> client <address> requests|full|stale|observe";

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();

    let node_id = args.first().and_then(|id| id.parse().ok()).expect(USAGE);

    let role = match &args[1..] {
        ["server"] => Role::Server,
        ["client", address, scenario] => Role::Client {
            address: address.parse().expect(USAGE),
            scenario: match *scenario {
                "requests" => Scenario::Requests,
                "full" => Scenario::Full,
                "stale" => Scenario::Stale,
                "observe" => Scenario::Observe,
                _ => panic!("{USAGE}"),
            },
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
    static OT_SERVER_COAP_RESOURCES: StaticCell<OtCoapResources<5, 1, SERVER_RX_SZ>> =
        StaticCell::new();
    static OT_CLIENT_COAP_RESOURCES: StaticCell<OtCoapResources<0, 5>> = StaticCell::new();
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

    let options = match role {
        Role::Server => {
            OtOptions::new().coap(OT_SERVER_COAP_RESOURCES.init(OtCoapResources::new()))
        }
        Role::Client { .. } => {
            OtOptions::new().coap(OT_CLIENT_COAP_RESOURCES.init(OtCoapResources::new()))
        }
    };

    let ot = OpenThread::new_with(
        ieee_eui64,
        &radio_caps,
        rng,
        ot_settings,
        OT_RESOURCES.init(OtResources::new()),
        options,
    )
    .unwrap();

    spawner.spawn(run_ot(ot.clone(), radio).unwrap());

    ot.set_active_dataset_tlv_hexstr(DATASET).unwrap();
    ot.enable_ipv6(true).unwrap();
    ot.enable_thread(true).unwrap();
    ot.coap_start(COAP_DEFAULT_PORT).unwrap();

    let result = match role {
        Role::Server => serve(ot).await,
        Role::Client { address, scenario } => {
            wait_attached(&ot).await;

            let server = SocketAddrV6::new(address, COAP_DEFAULT_PORT, 0, 0);

            let result = match scenario {
                Scenario::Requests => requests(&ot, &server).await,
                Scenario::Full => full(&ot, &server).await,
                Scenario::Stale => stale(&ot, &server).await,
                Scenario::Observe => observe(&ot, &server).await,
            };

            if result.is_ok() {
                println!("DONE");
            }

            result
        }
    };

    if let Err(err) = result {
        println!("FAIL {err}");
        std::process::exit(1);
    }

    // Keep running, so that OpenThread still answers the peer; the test ends the process
    core::future::pending::<()>().await;
}

/// Serve the resources, see the module docs.
async fn serve(ot: OpenThread<'_>) -> Result<(), OtError> {
    wait_attached(&ot).await;

    let echo = CoapResource::register(ot.clone(), "echo")?;
    let slow = CoapResource::register(ot.clone(), "/slow")?;
    let hold = CoapResource::register(ot.clone(), "hold")?;
    let release = CoapResource::register(ot.clone(), "release")?;
    let test = CoapResource::register(ot.clone(), "test")?;

    let addr = loop {
        if let Some(addr) = ml_eid(&ot) {
            break addr;
        }

        ot.wait_changed().await;
    };

    println!("LISTENING {addr}");

    match select(
        select3(
            serve_echo(&ot, &echo),
            serve_slow(&ot, &slow),
            serve_hold(&ot, &hold, &release),
        ),
        serve_test(&ot, &test),
    )
    .await
    {
        Either::First(
            Either3::First(result) | Either3::Second(result) | Either3::Third(result),
        )
        | Either::Second(result) => result,
    }
}

/// Answer the requests of `echo`, see the module docs.
async fn serve_echo(ot: &OpenThread<'_>, echo: &CoapResource<'_>) -> Result<(), OtError> {
    let mut buf = [0; ECHO_BUF_LEN];

    loop {
        match echo.recv(&mut buf).await {
            Ok((request, len)) => {
                let payload = format!(
                    "{}|{:?}|{}|{}",
                    request.code,
                    request.coap_type,
                    content_format_str(request.content_format),
                    String::from_utf8_lossy(&buf[..len])
                );

                ot.coap_respond(
                    &request,
                    CoapCode::CONTENT,
                    request.content_format,
                    payload.as_bytes(),
                )?;
            }
            // Answered with 4.13 already
            Err(err) if err.into_inner() == otError_OT_ERROR_NO_BUFS => (),
            Err(err) => return Err(err),
        }
    }
}

/// Answer the requests of `slow`, see the module docs.
async fn serve_slow(ot: &OpenThread<'_>, slow: &CoapResource<'_>) -> Result<(), OtError> {
    let mut buf = [0; ECHO_BUF_LEN];
    let mut count = 0;

    loop {
        let (request, _) = slow.recv(&mut buf).await?;
        count += 1;

        Timer::after(SLOW_DELAY).await;

        ot.coap_respond(
            &request,
            CoapCode::CONTENT,
            None,
            format!("slow {count}").as_bytes(),
        )?;
    }
}

/// Answer the requests of `hold` once `release` got one, see the module docs.
async fn serve_hold(
    ot: &OpenThread<'_>,
    hold: &CoapResource<'_>,
    release: &CoapResource<'_>,
) -> Result<(), OtError> {
    let mut buf = [0; HOLD_PAYLOAD_LEN];

    let (request, _) = release.recv(&mut buf).await?;
    ot.coap_respond(&request, CoapCode::CHANGED, None, &[])?;

    loop {
        let (request, _) = hold.recv(&mut buf).await?;
        ot.coap_respond(&request, CoapCode::CHANGED, None, &[])?;
    }
}

/// Answer the requests of `test` and notify its subscription, see the module docs.
async fn serve_test(ot: &OpenThread<'_>, test: &CoapResource<'_>) -> Result<(), OtError> {
    let mut buf = [0; ECHO_BUF_LEN];
    let mut observer: Option<CoapRequest> = None;
    let mut value = 0;

    loop {
        let request = match select(test.recv(&mut buf), Timer::after(NOTIFY_PERIOD)).await {
            Either::First(result) => result?.0,
            Either::Second(()) => {
                if let Some(subscription) = &observer {
                    value += 1;

                    if notify(ot, subscription, value).await.is_err() {
                        // The client is gone, or has ended the subscription
                        observer = None;
                    }
                }

                continue;
            }
        };

        match request.observe {
            Some(0) => {
                notify(ot, &request, value).await?;
                observer = Some(request);
            }
            Some(1) => {
                observer = None;
                println!("DEREGISTERED");

                ot.coap_respond(
                    &request,
                    CoapCode::CONTENT,
                    Some(CoapContentFormat::TEXT_PLAIN),
                    format!("value {value}").as_bytes(),
                )?;
            }
            _ => ot.coap_respond(
                &request,
                CoapCode::CONTENT,
                Some(CoapContentFormat::TEXT_PLAIN),
                format!("value {value}").as_bytes(),
            )?,
        }
    }
}

/// Notify `observer` of `value`.
async fn notify(ot: &OpenThread<'_>, observer: &CoapRequest, value: u32) -> Result<(), OtError> {
    ot.coap_notify(
        observer,
        CoapCode::CONTENT,
        Some(CoapContentFormat::TEXT_PLAIN),
        format!("value {value}").as_bytes(),
    )
    .await
}

/// The `requests` scenario, see the module docs.
async fn requests(ot: &OpenThread<'_>, server: &SocketAddrV6) -> Result<(), OtError> {
    let mut buf = [0; 256];

    for (name, coap_type, code, uri_path, content_format, payload) in [
        (
            "con-get",
            CoapType::Confirmable,
            CoapCode::GET,
            "echo",
            None,
            "",
        ),
        (
            "non-get",
            CoapType::NonConfirmable,
            CoapCode::GET,
            "echo",
            None,
            "",
        ),
        (
            "con-post",
            CoapType::Confirmable,
            CoapCode::POST,
            "/echo",
            Some(CoapContentFormat::TEXT_PLAIN),
            "hello",
        ),
        (
            "not-found",
            CoapType::Confirmable,
            CoapCode::GET,
            "nothing",
            None,
            "",
        ),
    ] {
        let result = ot
            .coap_request(
                server,
                coap_type,
                code,
                uri_path,
                content_format,
                payload.as_bytes(),
                &mut buf,
            )
            .await;
        print_result(name, result, &buf);
    }

    let all_nodes = SocketAddrV6::new(
        Ipv6Addr::new(0xff03, 0, 0, 0, 0, 0, 0, 1),
        COAP_DEFAULT_PORT,
        0,
        0,
    );

    let result = ot
        .coap_request(
            &all_nodes,
            CoapType::NonConfirmable,
            CoapCode::GET,
            "echo",
            None,
            &[],
            &mut buf,
        )
        .await;
    print_result("multicast", result, &buf);

    Ok(())
}

/// The `full` scenario, see the module docs.
async fn full(ot: &OpenThread<'_>, server: &SocketAddrV6) -> Result<(), OtError> {
    let mut buf = [0; 256];

    let result = post(ot, server, "echo", &[b'x'; TOO_LARGE_LEN], &mut buf).await;
    print_result("too-large", result, &buf);

    let result = post(ot, server, "echo", &[b'x'; ECHO_BUF_LEN + 1], &mut buf).await;
    print_result("truncated", result, &buf);

    let hold = || async {
        let mut buf = [0; 16];

        post(ot, server, "hold", &[b'x'; HOLD_PAYLOAD_LEN], &mut buf)
            .await
            .map(|(response, _)| response.code)
    };

    let release = async {
        Timer::after(RELEASE_DELAY).await;

        let mut buf = [0; 16];

        post(ot, server, "release", &[], &mut buf).await
    };

    let ((a, b, c, d), released) = join(join4(hold(), hold(), hold(), hold()), release).await;

    let (released, _) = released?;
    if released.code != CoapCode::CHANGED {
        println!("FAIL `release` got {}", released.code);
        std::process::exit(1);
    }

    let mut codes = [a?, b?, c?, d?]
        .iter()
        .map(CoapCode::to_string)
        .collect::<Vec<_>>();
    codes.sort();

    println!("RESULT hold {}", codes.join(","));

    Ok(())
}

/// The `stale` scenario, see the module docs.
async fn stale(ot: &OpenThread<'_>, server: &SocketAddrV6) -> Result<(), OtError> {
    let mut buf = [0; 256];

    match select(get(ot, server, "slow", &mut buf), Timer::after(GIVE_UP)).await {
        Either::First(result) => print_result("slow-given-up", result, &buf),
        Either::Second(()) => println!("RESULT slow-given-up TIMEOUT"),
    }

    // Its response comes while this request waits in the same slot
    let result = get(ot, server, "slow", &mut buf).await;
    print_result("slow", result, &buf);

    Ok(())
}

/// The `observe` scenario, see the module docs.
async fn observe(ot: &OpenThread<'_>, server: &SocketAddrV6) -> Result<(), OtError> {
    let mut buf = [0; 256];

    let subscription = ot.coap_observe(server, "test")?;

    for _ in 0..NOTIFICATIONS {
        let (response, len) = subscription.recv(&mut buf).await?;

        let Some(observe) = response.observe else {
            println!("FAIL a response without the Observe option");
            std::process::exit(1);
        };

        println!("NOTIFY {observe} {}", String::from_utf8_lossy(&buf[..len]));
    }

    drop(subscription);

    println!("CANCELLED");

    Ok(())
}

/// A confirmable GET request for `uri_path` of `server`.
async fn get(
    ot: &OpenThread<'_>,
    server: &SocketAddrV6,
    uri_path: &str,
    buf: &mut [u8],
) -> Result<(CoapResponse, usize), OtError> {
    ot.coap_request(
        server,
        CoapType::Confirmable,
        CoapCode::GET,
        uri_path,
        None,
        &[],
        buf,
    )
    .await
}

/// A confirmable POST request of `payload` for `uri_path` of `server`.
async fn post(
    ot: &OpenThread<'_>,
    server: &SocketAddrV6,
    uri_path: &str,
    payload: &[u8],
    buf: &mut [u8],
) -> Result<(CoapResponse, usize), OtError> {
    ot.coap_request(
        server,
        CoapType::Confirmable,
        CoapCode::POST,
        uri_path,
        None,
        payload,
        buf,
    )
    .await
}

/// Print the `RESULT` line of `name` for `result`, with the payload in `buf`.
fn print_result(name: &str, result: Result<(CoapResponse, usize), OtError>, buf: &[u8]) {
    match result {
        Ok((response, len)) => println!(
            "RESULT {name} {} {:?} {} {} {}",
            response.code,
            response.coap_type,
            content_format_str(response.content_format),
            response.peer.ip(),
            String::from_utf8_lossy(&buf[..len])
        ),
        Err(err) => println!("RESULT {name} ERROR {err}"),
    }
}

/// `content_format` as its number, or `-` if there is none.
fn content_format_str(content_format: Option<CoapContentFormat>) -> String {
    content_format.map_or("-".to_string(), |format| format.0.to_string())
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
