//! Ports for the nodes of a test. Included beside other support files: not
//! every test uses all of it.
#![allow(dead_code)]

use std::time::Duration;

/// A port (UDP and TCP) no other test, here or in a parallel test process,
/// is about to use. "Bind port 0, read it, close it" handed the same
/// ephemeral port to two nodes, or to another process's outgoing socket,
/// before the node bound it ("Failed to bind sockets"). These come from
/// below the ephemeral range, each process starting at its own offset and
/// every port checked free on all addresses a node binds, and reserved for
/// this process (`reserve`).
pub fn free_port() -> u16 {
  use std::sync::atomic::{AtomicU16, Ordering};
  static NEXT: AtomicU16 = AtomicU16::new(0);
  const BASE: u32 = 20_000;
  const SPAN: u32 = 12_000;
  let start = std::process::id().wrapping_mul(2_654_435_761) % SPAN;
  loop {
    let n = NEXT.fetch_add(1, Ordering::SeqCst) as u32;
    let port = (BASE + (start + n) % SPAN) as u16;
    if !reserve(port) {
      continue;
    }
    // One after the other: a dual-stack `::` socket conflicts with the
    // `0.0.0.0` one on the same port.
    let v4 = std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok();
    let v6 = std::net::UdpSocket::bind(("::", port)).is_ok();
    let tcp = std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
      && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok();
    // No IPv6 here is no reason to skip a port.
    if v4 && tcp && (v6 || std::net::UdpSocket::bind(("::1", 0)).is_err()) {
      return port;
    }
  }
}

/// Reserves `port` for this test process until it exits: a lock on a file
/// named for it, which another process's `free_port` skips. A port is
/// checked free seconds before its node binds it (a pair's second node
/// binds after the first started), and another process checking it in
/// that time took it too: "Failed to bind sockets", under parallel test
/// runs. The lock goes with the process, however it ends.
fn reserve(port: u16) -> bool {
  static HELD: std::sync::Mutex<Vec<std::fs::File>> = std::sync::Mutex::new(Vec::new());
  let path = std::env::temp_dir().join(format!("stitch-test-udp-{port}.lock"));
  let Ok(file) = std::fs::OpenOptions::new()
    .create(true)
    .truncate(false)
    .write(true)
    .open(&path)
  else {
    // Nowhere to note it: checked free, as before.
    return true;
  };
  if file.try_lock().is_err() {
    return false;
  }
  HELD.lock().unwrap().push(file);
  true
}

/// The link of `key` on `port`, once what had it before lets it go: a link
/// just closed, whose descriptor a child process forked meanwhile holds
/// until it execs (see `restart`).
pub async fn bind_on(key: &iroh::SecretKey, port: u16) -> iroh::Endpoint {
  let begun = std::time::Instant::now();
  loop {
    match stitch_net::bind(key.clone(), stitch_net::Discovery::Local, Some(port)).await {
      Ok(e) => return e,
      Err(e) if begun.elapsed() > Duration::from_secs(10) => panic!("{e}"),
      Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
    }
  }
}
