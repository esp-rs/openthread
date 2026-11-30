//! The native UDP sockets over the UDP-multicast simulated medium: one
//! `udp_node` sends bursts of packets to another, which is slow to read them.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// Shared with the smoke test, which uses the rest of it
#[allow(dead_code)]
mod common;

use common::{drain_stdout, port_base};

/// The UDP port the receiver listens on.
const PORT: u16 = 1212;

/// A second port the receiver listens on, for the tests with two sockets.
const OTHER_PORT: u16 = 1213;

/// The length of each packet `udp_node` sends.
const PACKET_LEN: usize = 100;

/// A spawned `udp_node` process.
struct UdpNode {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl UdpNode {
    fn spawn(args: &[&str], port_base: u16) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_udp_node"))
            .args(args)
            .env("PORT_BASE", port_base.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn udp_node");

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
}

impl Drop for UdpNode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Send each port of `targets` in turn its count of packets, to a receiver with a socket
/// for each port, which reads none of them for a while and then reads them into a buffer
/// of `buf_len` bytes; with `reopen`, it closes and reopens its sockets before reading.
///
/// Returns, for each port, the sequence numbers of the packets the receiver got whole, and
/// of those it got truncated.
fn burst(
    targets: &[(u16, u16)],
    buf_len: usize,
    reopen: bool,
    port_base: u16,
) -> Vec<(Vec<u16>, Vec<u16>)> {
    let ports = join(targets.iter().map(|(port, _)| port));
    let buf_len = buf_len.to_string();

    let mut args = vec!["1", "receiver", &ports, &buf_len];
    if reopen {
        args.push("reopen");
    }

    let mut receiver = UdpNode::spawn(&args, port_base);
    let addr = receiver.wait_line("LISTENING ", Duration::from_secs(60));

    let sends = join(
        targets
            .iter()
            .map(|(port, count)| format!("{port}:{count}")),
    );
    let mut sender = UdpNode::spawn(&["2", "sender", &addr, &sends], port_base);
    let sent = sender.wait_line("SENT ", Duration::from_secs(60));
    let count = targets.iter().map(|(_, count)| count).sum::<u16>();
    assert_eq!(sent, count.to_string());

    targets
        .iter()
        .map(|(port, _)| {
            let received =
                receiver.wait_line(&format!("RECEIVED {port}:"), Duration::from_secs(30));
            let truncated =
                receiver.wait_line(&format!("TRUNCATED {port}:"), Duration::from_secs(5));

            (seqs(&received), seqs(&truncated))
        })
        .collect()
}

/// `items`, comma-separated.
fn join(items: impl Iterator<Item = impl ToString>) -> String {
    items
        .map(|item| item.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Parse a comma-separated list of sequence numbers.
fn seqs(list: &str) -> Vec<u16> {
    list.split(',')
        .filter(|seq| !seq.is_empty())
        .map(|seq| seq.parse().unwrap())
        .collect()
}

/// A burst that fits in the RX buffer is queued whole.
#[test]
fn udp_burst_queued() {
    let results = burst(&[(PORT, 8)], PACKET_LEN, false, port_base(12000));

    assert_eq!(results, [((0..8).collect(), vec![])]);
}

/// From a burst larger than the RX buffer, the newest packets are kept: with the
/// default buffer of 3000 bytes, each 100-byte packet takes 140, so 21 fit.
#[test]
fn udp_burst_over_buffer() {
    let results = burst(&[(PORT, 30)], PACKET_LEN, false, port_base(16500));

    assert_eq!(results, [((9..30).collect(), vec![])]);
}

/// The socket that holds the most loses its oldest packets: the few packets of
/// another socket survive the burst, although they are older. They take 700 of
/// the 3000 bytes, which leaves room for 16 of the burst.
#[test]
fn udp_burst_over_buffer_two_sockets() {
    let results = burst(
        &[(OTHER_PORT, 5), (PORT, 30)],
        PACKET_LEN,
        false,
        port_base(25000),
    );

    assert_eq!(
        results,
        [((0..5).collect(), vec![]), ((14..30).collect(), vec![])]
    );
}

/// A packet longer than the receive buffer: `recv` reads what fits and fails with
/// `NO_BUFS`, and the next `recv` gets the next packet.
#[test]
fn udp_truncated() {
    let results = burst(&[(PORT, 3)], PACKET_LEN / 2, false, port_base(4000));

    assert_eq!(results, [(vec![], vec![0, 1, 2])]);
}

/// A new socket that takes the slot of a closed one does not get the packets left
/// queued for the closed one.
#[test]
fn udp_reopen() {
    let results = burst(&[(PORT, 8)], PACKET_LEN, true, port_base(28500));

    assert_eq!(results, [(vec![], vec![])]);
}
