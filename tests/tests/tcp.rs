//! The native TCP sockets over the UDP-multicast simulated medium: one
//! `tcp_node` echoes back what the other sends, and the sender checks the echo.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// Shared with the smoke test, which uses the rest of it
#[allow(dead_code)]
mod common;

use common::{drain_stdout, port_base};

/// The TCP port the server listens on.
const PORT: &str = "1212";

/// How much data the client sends: a few times the socket buffers, so that
/// both the windows and the buffer wraparounds come into play.
const LEN: usize = 10_000;

/// A spawned `tcp_node` process.
struct TcpNode {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl TcpNode {
    fn spawn(args: &[&str], port_base: u16) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tcp_node"))
            .args(args)
            .env("PORT_BASE", port_base.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn tcp_node");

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

impl Drop for TcpNode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn tcp_echo() {
    let port_base = port_base(26000);

    let mut server = TcpNode::spawn(&["1", "server", PORT], port_base);
    let addr = server.wait_line("LISTENING ", Duration::from_secs(60));

    let mut client = TcpNode::spawn(&["2", "client", &addr, PORT, &LEN.to_string()], port_base);
    let sent = client.wait_line("OK ", Duration::from_secs(240));
    assert_eq!(sent, LEN.to_string());

    let echoed = server.wait_line("ECHOED ", Duration::from_secs(30));
    assert_eq!(echoed, LEN.to_string());
}
