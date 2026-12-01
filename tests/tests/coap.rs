//! The native CoAP API over the UDP-multicast simulated medium: one `coap_node` serves
//! resources, another sends them requests; a subscription is also tried with a `cli_node`
//! as the server.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// Shared with the smoke test, which uses the rest of it
#[allow(dead_code)]
mod common;

use common::{drain_stdout, port_base, CliNode, DATASET};

/// Generous per-command budget of the CLI node.
const CMD: Duration = Duration::from_secs(10);

/// A spawned `coap_node` process.
struct CoapNode {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl CoapNode {
    fn spawn(args: &[&str], port_base: u16) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_coap_node"))
            .args(args)
            .env("PORT_BASE", port_base.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn coap_node");

        let lines = drain_stdout(&mut child);

        Self { child, lines }
    }

    /// Wait for an output line starting with `prefix` and return the rest of it.
    /// Panics on a `FAIL` line, an exit or a timeout.
    fn wait_line(&mut self, prefix: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;

        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("timed out waiting for `{prefix}`"));

            let line = self
                .lines
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("no `{prefix}` line: timed out or the node exited"));

            assert!(!line.starts_with("FAIL"), "{line}");

            if let Some(rest) = line.strip_prefix(prefix) {
                break rest.trim().to_string();
            }
        }
    }

    /// Wait for the `RESULT` line of `name` and return the rest of it.
    fn result(&mut self, name: &str) -> String {
        self.wait_line(&format!("RESULT {name} "), Duration::from_secs(60))
    }
}

impl Drop for CoapNode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start a `coap_node` server and a `coap_node` client running `scenario` against it.
///
/// Returns both, and the address of the server.
fn server_and_client(scenario: &str, port_base: u16) -> (CoapNode, CoapNode, String) {
    let mut server = CoapNode::spawn(&["1", "server"], port_base);
    let addr = server.wait_line("LISTENING ", Duration::from_secs(60));

    let client = CoapNode::spawn(&["2", "client", &addr, scenario], port_base);

    (server, client, addr)
}

/// Confirmable and non-confirmable requests get responses of their own type; the Content-Format
/// option goes both ways; a request for a resource that does not exist gets 4.04 from
/// OpenThread; a request to a group gets a response from the server.
#[test]
fn coap_requests() {
    let (_server, mut client, addr) = server_and_client("requests", port_base(32000));

    assert_eq!(
        client.result("con-get"),
        format!("2.05 Confirmable - {addr} 0.01|Confirmable|-|")
    );
    assert_eq!(
        client.result("non-get"),
        format!("2.05 NonConfirmable - {addr} 0.01|NonConfirmable|-|")
    );
    assert_eq!(
        client.result("con-post"),
        format!("2.05 Confirmable 0 {addr} 0.02|Confirmable|0|hello")
    );
    assert_eq!(
        client.result("not-found"),
        format!("4.04 Acknowledgment - {addr}")
    );

    // The server answers from the address that OpenThread picks for the client
    let multicast = client.result("multicast");
    assert!(
        multicast.starts_with("2.05 NonConfirmable - ")
            && multicast.ends_with(" 0.01|NonConfirmable|-|"),
        "{multicast}"
    );

    client.wait_line("DONE", Duration::from_secs(5));
}

/// A request too large for the RX buffer is rejected with 4.13 in the acknowledgement; one
/// too large for the buffer the resource reads into gets 4.13 in a separate response; of
/// four requests at once, the two that do not fit get 5.03, and the two that do are
/// answered when the resource reads them.
#[test]
fn coap_rx_buffer_full() {
    let (_server, mut client, addr) = server_and_client("full", port_base(36000));

    assert_eq!(
        client.result("too-large"),
        format!("4.13 Acknowledgment - {addr}")
    );
    assert_eq!(
        client.result("truncated"),
        format!("4.13 Confirmable - {addr}")
    );
    assert_eq!(client.result("hold"), "2.04,2.04,5.03,5.03");

    client.wait_line("DONE", Duration::from_secs(5));
}

/// The response of a request that was given up does not reach the request that takes its
/// slot.
#[test]
fn coap_stale_response() {
    let (_server, mut client, addr) = server_and_client("stale", port_base(40000));

    assert_eq!(client.result("slow-given-up"), "TIMEOUT");
    assert_eq!(
        client.result("slow"),
        format!("2.05 Confirmable - {addr} slow 2")
    );

    client.wait_line("DONE", Duration::from_secs(5));
}

/// A subscription to a resource that `coap_node` notifies gets the first response and the
/// notifications, and dropping it deregisters from the server.
#[test]
fn coap_observe() {
    let (mut server, mut client, _) = server_and_client("observe", port_base(48000));

    for expected in ["0 value 0", "1 value 1", "2 value 2"] {
        assert_eq!(
            client.wait_line("NOTIFY ", Duration::from_secs(60)),
            expected
        );
    }

    client.wait_line("CANCELLED", Duration::from_secs(10));
    server.wait_line("DEREGISTERED", Duration::from_secs(10));
}

/// A subscription to the CoAP server of the OpenThread CLI gets the first response and the
/// notifications, and dropping it deregisters from the server.
#[test]
fn coap_observe_cli() {
    let port_base = port_base(44000);

    let mut server = CliNode::spawn(1, port_base);
    server.cmd(&format!("dataset set active {DATASET}"), CMD);
    server.cmd("ifconfig up", CMD);
    server.cmd("thread start", CMD);
    server.wait_state("leader", Duration::from_secs(60));

    server.cmd("coap start", CMD);
    server.cmd("coap resource test", CMD);
    server.cmd("coap set first", CMD);

    let addr = server.cmd("ipaddr mleid", CMD).remove(0);

    let mut client = CoapNode::spawn(&["2", "client", &addr, "observe"], port_base);

    assert_eq!(
        client.wait_line("NOTIFY ", Duration::from_secs(120)),
        "0 first"
    );

    server.cmd("coap set second", CMD);
    assert_eq!(
        client.wait_line("NOTIFY ", Duration::from_secs(30)),
        "1 second"
    );

    server.cmd("coap set third", CMD);
    assert_eq!(
        client.wait_line("NOTIFY ", Duration::from_secs(30)),
        "2 third"
    );

    client.wait_line("CANCELLED", Duration::from_secs(10));

    // Let the deregistration arrive
    std::thread::sleep(Duration::from_secs(2));

    // The CLI prints what happened since its last command before the output of this one
    let output = server.cmd("coap set fourth", CMD);

    assert!(
        output.iter().any(|line| line.contains("GET OBS=1")),
        "no deregistration: {output:?}"
    );
    assert!(
        !output
            .iter()
            .any(|line| line.contains("sending coap notification")),
        "still subscribed: {output:?}"
    );
}
