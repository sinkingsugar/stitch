//! The guest's network (design §2.32): a Wisp server (v1) on the node's
//! loopback bridge, whose streams are real sockets of this device.
//!
//! The SDK's kernel runs in a worker, which takes its network as a spec
//! only, and Wisp is the spec that carries it over a WebSocket: the guest's
//! TCP stack ends in the page, each connection a Wisp stream to here,
//! where a `TcpStream` carries it. Names are resolved here, by the
//! system's resolver (the SDK gives the guest placeholder addresses and
//! passes the name on). UDP flows are Wisp UDP streams, each a connected
//! `UdpSocket` here (one datagram, one DATA packet), dropped after
//! `UDP_IDLE` quiet; a port that refuses (ICMP port unreachable here)
//! closes the stream as refused, which the SDK turns into the guest's own
//! port unreachable. Wisp has no half-close: a guest's `shutdown(WR)` does
//! not reach the server (the SDK's client drops it), and the server's end
//! of data closes the stream both ways. The policy (`reachable`): this
//! device itself is not reachable, by its loopback or any address of its
//! own interfaces (the node's servers listen there), nor link-local
//! addresses (169.254.0.0/16, fe80::/10: a cloud's metadata service);
//! the LAN, a VPN's peers (Tailscale) and the internet are.
//!
//! **Real names** (`RESOLVER`): the SDK's stack answers the guest's DNS
//! with placeholder addresses (198.18.0.0/15) and hands a stream the name
//! back. A session's `/etc/resolv.conf` names `RESOLVER` instead, a
//! TEST-NET address no network has: its UDP port 53 is answered here, A
//! and AAAA queries from the system's resolver (`getaddrinfo`: the
//! device's own DNS, VPN and LAN names included), so programs see real
//! addresses. Other types (MX, TXT, SRV) answer NOTIMP; `dig @1.1.1.1`
//! asks a real server for them.
//!
//! Packets: `[type u8][stream u32 LE][payload]`; CONNECT (1) `[kind u8:
//! 1 TCP, 2 UDP][port u16 LE][host]`, DATA (2), CONTINUE (3) `[credit u32
//! LE]` (the packets the client may send on a stream before the next
//! CONTINUE; stream 0's, sent first, is every stream's to begin with),
//! CLOSE (4) `[reason u8]`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const CONNECT: u8 = 1;
const DATA: u8 = 2;
const CONTINUE: u8 = 3;
const CLOSE: u8 = 4;

/// Packets a stream may have in flight (the client's credit).
const CREDIT: u32 = 128;

const REASON_DONE: u8 = 2;
const REASON_INVALID: u8 = 65;
const REASON_UNREACHABLE: u8 = 66;
const REASON_TIMEOUT: u8 = 67;
const REASON_REFUSED: u8 = 68;
const REASON_BLOCKED: u8 = 72;
const REASON_THROTTLED: u8 = 73;
/// Streams open at once on one connection, at most.
const MAX_STREAMS: usize = 1024;
/// Packets waiting for the page, at most.
const OUT_PACKETS: usize = 1024;
/// A UDP stream's queue of datagrams for its socket.
const UDP_QUEUE: usize = 512;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A UDP stream with no datagram either way for this long is closed.
const UDP_IDLE: Duration = Duration::from_secs(120);

/// The guest's resolver (`/etc/resolv.conf` in a session), answered here:
/// TEST-NET-1, which no network routes.
pub(crate) const RESOLVER: &str = "192.0.2.53";

fn packet(kind: u8, id: u32, payload: &[u8]) -> Vec<u8> {
  let mut p = Vec::with_capacity(5 + payload.len());
  p.push(kind);
  p.extend_from_slice(&id.to_le_bytes());
  p.extend_from_slice(payload);
  p
}

/// A CONNECT's payload: TCP or not, the port, the host.
pub(crate) fn parse_connect(payload: &[u8]) -> Option<(bool, u16, String)> {
  if payload.len() < 4 {
    return None;
  }
  let port = u16::from_le_bytes([payload[1], payload[2]]);
  let host = std::str::from_utf8(&payload[3..]).ok()?.to_owned();
  Some((payload[0] == 1, port, host))
}

/// Whether the guest may reach `addr` (the policy above).
pub(crate) fn reachable(addr: &SocketAddr) -> bool {
  let ip = canonical(addr.ip());
  if never(ip) {
    return false;
  }
  #[cfg(test)]
  if EXCEPT
    .lock()
    .unwrap()
    .contains(&SocketAddr::new(ip, addr.port()))
  {
    return true;
  }
  !own_addresses().contains(&ip)
}

/// Sockets of this device a test lets the guest reach (its echo server on
/// the LAN address): there is no other machine to reach in a test.
#[cfg(test)]
pub(crate) static EXCEPT: std::sync::Mutex<Vec<SocketAddr>> = std::sync::Mutex::new(Vec::new());

fn canonical(ip: IpAddr) -> IpAddr {
  match ip {
    IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
    v4 => v4,
  }
}

/// Addresses never reached, whatever this device's: loopback, unspecified
/// (`0.0.0.0/8` reaches this host on Linux), link-local.
fn never(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(v4) => v4.is_loopback() || v4.is_link_local() || v4.octets()[0] == 0,
    IpAddr::V6(v6) => {
      v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
    }
  }
}

/// This device's own interface addresses, read again every 30 seconds (an
/// interface or a VPN comes and goes).
fn own_addresses() -> Vec<IpAddr> {
  type Seen = (std::time::Instant, Vec<IpAddr>);
  static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
  let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
  if let Some((at, a)) = seen.as_ref()
    && at.elapsed() < Duration::from_secs(30)
  {
    return a.clone();
  }
  let a = interface_addresses();
  *seen = Some((std::time::Instant::now(), a.clone()));
  a
}

/// `getifaddrs`: every address of every interface.
#[allow(unsafe_code)]
fn interface_addresses() -> Vec<IpAddr> {
  let mut out = Vec::new();
  let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
  // SAFETY: getifaddrs fills `head` with a list freed by freeifaddrs; each
  // address is read by its family's struct, as the man page says.
  unsafe {
    if libc::getifaddrs(&mut head) != 0 {
      return out;
    }
    let mut p = head;
    while !p.is_null() {
      let a = (*p).ifa_addr;
      if !a.is_null() {
        match i32::from((*a).sa_family) {
          libc::AF_INET => {
            let sin = &*(a as *const libc::sockaddr_in);
            out.push(IpAddr::V4(std::net::Ipv4Addr::from(u32::from_be(
              sin.sin_addr.s_addr,
            ))));
          }
          libc::AF_INET6 => {
            let sin6 = &*(a as *const libc::sockaddr_in6);
            out.push(IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr)));
          }
          _ => {}
        }
      }
      p = (*p).ifa_next;
    }
    libc::freeifaddrs(head);
  }
  out.into_iter().map(canonical).collect()
}

struct Stream {
  /// Data for the socket; dropped to close it.
  tx: mpsc::Sender<Vec<u8>>,
  /// Which stream of the connection (an ID is used again once closed).
  n: u64,
  reader: tokio::task::AbortHandle,
}

impl Stream {
  /// A UDP stream's queue is the larger one (`datagrams`).
  fn udp(&self) -> bool {
    self.tx.max_capacity() == UDP_QUEUE
  }
}

/// Serves one Wisp connection until it closes; its streams' sockets close
/// with it.
pub(crate) async fn serve<S>(ws: WebSocketStream<S>)
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
  serve_with(ws, UDP_IDLE).await;
}

/// `serve`, its quiet UDP streams closed after `udp_idle`.
async fn serve_with<S>(ws: WebSocketStream<S>, udp_idle: Duration)
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
  let (mut sink, mut source) = ws.split();
  // Bounded: a socket that reads faster than the page takes waits, and
  // its peer with it (TCP's own flow control).
  let (out, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_PACKETS);
  let writer = tokio::spawn(async move {
    while let Some(p) = out_rx.recv().await {
      if sink.send(Message::Binary(p.into())).await.is_err() {
        break;
      }
    }
    let _ = sink.close().await;
  });
  let _ = out.send(packet(CONTINUE, 0, &CREDIT.to_le_bytes())).await;
  let mut streams: HashMap<u32, Stream> = HashMap::new();
  // Streams whose socket ended on its own, told by their tasks.
  let (ended_tx, mut ended_rx) = mpsc::unbounded_channel::<(u32, u64)>();
  let mut opened: u64 = 0;
  loop {
    let msg = tokio::select! {
      m = source.next() => m,
      Some((id, n)) = ended_rx.recv() => {
        // Not a stream that took its ID since.
        if streams.get(&id).is_some_and(|s| s.n == n) {
          streams.remove(&id);
        }
        continue;
      }
    };
    let Some(Ok(msg)) = msg else { break };
    let p = match msg {
      Message::Binary(b) => b,
      Message::Close(_) => break,
      _ => continue,
    };
    if p.len() < 5 {
      continue;
    }
    let id = u32::from_le_bytes([p[1], p[2], p[3], p[4]]);
    let payload = &p[5..];
    match p[0] {
      CONNECT => {
        let Some((tcp, port, host)) = parse_connect(payload) else {
          let _ = out.send(packet(CLOSE, id, &[REASON_INVALID])).await;
          continue;
        };
        // An ID in use: its stream ends first (never left running unseen).
        if let Some(old) = streams.remove(&id) {
          old.reader.abort();
        }
        if streams.len() >= MAX_STREAMS {
          let _ = out.send(packet(CLOSE, id, &[REASON_THROTTLED])).await;
          continue;
        }
        opened += 1;
        // Room for what the client may send on its credit (twice the
        // window: a CONTINUE goes once half of it was written).
        let (tx, rx) = mpsc::channel(if tcp { 2 * CREDIT as usize } else { UDP_QUEUE });
        let ended = (ended_tx.clone(), opened);
        let task = if tcp {
          tokio::spawn(stream(id, host, port, rx, out.clone(), ended))
        } else {
          tokio::spawn(datagrams(id, host, port, rx, out.clone(), ended, udp_idle))
        };
        streams.insert(
          id,
          Stream {
            tx,
            n: opened,
            reader: task.abort_handle(),
          },
        );
      }
      DATA => {
        // Credit comes back as the socket takes the data (`stream`'s
        // writer); a client past its credit loses the stream. UDP takes
        // none (the SDK sends datagrams as they come): one too many is
        // dropped, as a network would.
        let full = streams.get(&id).is_some_and(|s| {
          matches!(
            s.tx.try_send(payload.to_vec()),
            Err(mpsc::error::TrySendError::Full(_))
          ) && !s.udp()
        });
        if full && let Some(s) = streams.remove(&id) {
          s.reader.abort();
          let _ = out.send(packet(CLOSE, id, &[REASON_THROTTLED])).await;
        }
      }
      CLOSE => {
        if let Some(s) = streams.remove(&id) {
          // Its data still goes out (the writer drains what it has), then
          // the socket closes; its reader stops at once.
          drop(s.tx);
          s.reader.abort();
        }
      }
      _ => {}
    }
  }
  for (_, s) in streams.drain() {
    s.reader.abort();
  }
  drop(out);
  let _ = writer.await;
}

/// The addresses of `host` the guest may reach; why not, when none.
async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, u8> {
  let addrs: Vec<SocketAddr> =
    match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port))).await {
      Ok(Ok(a)) => a.collect(),
      Ok(Err(_)) => return Err(REASON_UNREACHABLE),
      Err(_) => return Err(REASON_TIMEOUT),
    };
  let allowed: Vec<SocketAddr> = addrs.iter().copied().filter(reachable).collect();
  if allowed.is_empty() {
    return Err(if addrs.is_empty() {
      REASON_UNREACHABLE
    } else {
      REASON_BLOCKED
    });
  }
  Ok(allowed)
}

async fn connect(host: &str, port: u16) -> Result<TcpStream, u8> {
  let allowed = resolve(host, port).await?;
  let mut last = REASON_UNREACHABLE;
  for a in allowed {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(a)).await {
      Ok(Ok(s)) => {
        let _ = s.set_nodelay(true);
        return Ok(s);
      }
      Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => last = REASON_REFUSED,
      Ok(Err(_)) => {}
      Err(_) => last = REASON_TIMEOUT,
    }
  }
  Err(last)
}

type Ended = (mpsc::UnboundedSender<(u32, u64)>, u64);

async fn stream(
  id: u32,
  host: String,
  port: u16,
  mut rx: mpsc::Receiver<Vec<u8>>,
  out: mpsc::Sender<Vec<u8>>,
  (ended, n): Ended,
) {
  let sock = match connect(&host, port).await {
    Ok(s) => s,
    Err(reason) => {
      let _ = out.send(packet(CLOSE, id, &[reason])).await;
      let _ = ended.send((id, n));
      return;
    }
  };
  let (mut r, mut w) = sock.into_split();
  // To the socket: what the guest sends, until it closes the stream; its
  // credit renewed as the socket takes it (half the window written).
  let credit = out.clone();
  tokio::spawn(async move {
    let mut written = 0;
    while let Some(d) = rx.recv().await {
      if w.write_all(&d).await.is_err() {
        return;
      }
      written += 1;
      if written >= CREDIT / 2 {
        written = 0;
        if credit
          .send(packet(CONTINUE, id, &CREDIT.to_le_bytes()))
          .await
          .is_err()
        {
          return;
        }
      }
    }
    let _ = w.shutdown().await;
  });
  let mut buf = vec![0u8; 32 * 1024];
  loop {
    match r.read(&mut buf).await {
      Ok(0) => {
        let _ = out.send(packet(CLOSE, id, &[REASON_DONE])).await;
        break;
      }
      Ok(k) => {
        if out.send(packet(DATA, id, &buf[..k])).await.is_err() {
          break;
        }
      }
      Err(_) => {
        let _ = out.send(packet(CLOSE, id, &[REASON_UNREACHABLE])).await;
        break;
      }
    }
  }
  let _ = ended.send((id, n));
}

/// Why a UDP send or receive failed, as a CLOSE's reason: refused for a
/// port unreachable (the guest gets its own).
fn udp_reason(e: &std::io::Error) -> u8 {
  if e.kind() == std::io::ErrorKind::ConnectionRefused {
    REASON_REFUSED
  } else {
    REASON_UNREACHABLE
  }
}

/// A UDP stream: a connected socket here, or the guest's resolver
/// (`RESOLVER`) answered here.
async fn datagrams(
  id: u32,
  host: String,
  port: u16,
  mut rx: mpsc::Receiver<Vec<u8>>,
  out: mpsc::Sender<Vec<u8>>,
  (ended, which): Ended,
  idle: Duration,
) {
  if host == RESOLVER {
    if port == 53 {
      while let Ok(Some(q)) = tokio::time::timeout(idle, rx.recv()).await {
        let out = out.clone();
        tokio::spawn(async move {
          if let Some(r) = answer(&q).await {
            let _ = out.send(packet(DATA, id, &r)).await;
          }
        });
      }
      let _ = out.send(packet(CLOSE, id, &[REASON_DONE])).await;
    } else {
      let _ = out.send(packet(CLOSE, id, &[REASON_REFUSED])).await;
    }
    let _ = ended.send((id, which));
    return;
  }
  let reason = async {
    let to = resolve(&host, port).await?[0];
    let bind: SocketAddr = if to.is_ipv4() {
      ([0, 0, 0, 0], 0).into()
    } else {
      (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let sock = tokio::net::UdpSocket::bind(bind)
      .await
      .map_err(|_| REASON_UNREACHABLE)?;
    sock.connect(to).await.map_err(|_| REASON_UNREACHABLE)?;
    let mut buf = vec![0u8; 65_536];
    loop {
      tokio::select! {
        d = tokio::time::timeout(idle, rx.recv()) => match d {
          Ok(Some(d)) => {
            if let Err(e) = sock.send(&d).await {
              return Err(udp_reason(&e));
            }
          }
          // The guest closed it, or it went quiet.
          Ok(None) | Err(_) => return Ok(()),
        },
        r = sock.recv(&mut buf) => match r {
          Ok(n) => {
            if out.send(packet(DATA, id, &buf[..n])).await.is_err() {
              return Ok(());
            }
          }
          Err(e) => return Err(udp_reason(&e)),
        },
      }
    }
  }
  .await;
  let _ = out
    .send(packet(CLOSE, id, &[reason.err().unwrap_or(REASON_DONE)]))
    .await;
  let _ = ended.send((id, which));
}

/// A DNS query's name, type and class, and where its question ends; none
/// for what is not one plain question.
fn question(q: &[u8]) -> Option<(String, u16, u16, usize)> {
  if q.len() < 12 || q[2] & 0x80 != 0 || u16::from_be_bytes([q[4], q[5]]) != 1 {
    return None;
  }
  let mut labels = Vec::new();
  let mut i = 12;
  loop {
    let n = *q.get(i)? as usize;
    if n == 0 {
      break;
    }
    if n & 0xc0 != 0 {
      return None;
    }
    labels.push(std::str::from_utf8(q.get(i + 1..i + 1 + n)?).ok()?);
    i += 1 + n;
  }
  let t = u16::from_be_bytes([*q.get(i + 1)?, *q.get(i + 2)?]);
  let c = u16::from_be_bytes([*q.get(i + 3)?, *q.get(i + 4)?]);
  Some((labels.join("."), t, c, i + 5))
}

/// The answer to a query (`rcode`, and `addrs` as A or AAAA records as
/// asked), its question echoed.
fn reply(q: &[u8], end: usize, qtype: u16, rcode: u8, addrs: &[std::net::IpAddr]) -> Vec<u8> {
  let records: Vec<Vec<u8>> = addrs
    .iter()
    .filter_map(|a| match (a, qtype) {
      (std::net::IpAddr::V4(v4), 1) => Some(v4.octets().to_vec()),
      (std::net::IpAddr::V6(v6), 28) => Some(v6.octets().to_vec()),
      _ => None,
    })
    .collect();
  let mut r = q[..end].to_vec();
  // A response, recursion desired as asked, recursion available.
  r[2] = 0x80 | (q[2] & 0x01);
  r[3] = 0x80 | (rcode & 0x0f);
  r[6..8].copy_from_slice(&u16::try_from(records.len()).unwrap_or(0).to_be_bytes());
  r[8..12].fill(0);
  for d in records {
    r.extend_from_slice(&[0xc0, 0x0c]);
    r.extend_from_slice(&qtype.to_be_bytes());
    r.extend_from_slice(&1u16.to_be_bytes());
    r.extend_from_slice(&60u32.to_be_bytes());
    r.extend_from_slice(&u16::try_from(d.len()).unwrap_or(0).to_be_bytes());
    r.extend_from_slice(&d);
  }
  r
}

/// Answers a query to the guest's resolver from the system's.
async fn answer(q: &[u8]) -> Option<Vec<u8>> {
  let (name, qtype, qclass, end) = question(q)?;
  if qclass != 1 || !matches!(qtype, 1 | 28) {
    // NOTIMP.
    return Some(reply(q, end, qtype, 4, &[]));
  }
  let looked = tokio::time::timeout(
    Duration::from_secs(10),
    tokio::net::lookup_host((name.as_str(), 0)),
  )
  .await;
  Some(match looked {
    Ok(Ok(found)) => {
      let mut addrs: Vec<std::net::IpAddr> = Vec::new();
      for a in found {
        if !addrs.contains(&a.ip()) {
          addrs.push(a.ip());
        }
      }
      reply(q, end, qtype, 0, &addrs)
    }
    // NXDOMAIN (getaddrinfo does not tell it from a failure).
    Ok(Err(_)) => reply(q, end, qtype, 3, &[]),
    // SERVFAIL.
    Err(_) => reply(q, end, qtype, 2, &[]),
  })
}

/// This device's address on its network (the route to the internet's),
/// for tests that need one the guest may reach.
#[cfg(test)]
pub(crate) fn lan_address() -> Option<std::net::IpAddr> {
  let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
  s.connect("192.0.2.1:9").ok()?;
  let ip = s.local_addr().ok()?.ip();
  (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// A UDP port of `ip` nothing listens on, and whether this host says so
/// to who sends there (a firewall may drop the ICMP message): found with
/// plain sockets.
#[cfg(test)]
pub(crate) fn closed_port(ip: IpAddr) -> (u16, bool) {
  let gone = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
  let port = gone.local_addr().unwrap().port();
  drop(gone);
  let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
  s.connect((ip, port)).unwrap();
  s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
  let refused = |e: std::io::Error| e.kind() == std::io::ErrorKind::ConnectionRefused;
  let told =
    (0..3).any(|_| s.send(b"x").is_err_and(refused) || s.recv(&mut [0u8; 8]).is_err_and(refused));
  (port, told)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_connect_names_its_kind_port_and_host() {
    let mut p = vec![1u8];
    p.extend_from_slice(&443u16.to_le_bytes());
    p.extend_from_slice(b"dl-cdn.alpinelinux.org");
    assert_eq!(
      parse_connect(&p),
      Some((true, 443, "dl-cdn.alpinelinux.org".into()))
    );
    assert_eq!(parse_connect(&[1, 2]), None);
  }

  #[test]
  fn queries_are_answered_with_the_records_asked() {
    let mut q = vec![0xab, 0xcd, 0x01, 0x20, 0, 1, 0, 0, 0, 0, 0, 0];
    q.extend_from_slice(b"\x07example\x03org\x00\x00\x1c\x00\x01");
    let (name, t, c, end) = question(&q).unwrap();
    assert_eq!((name.as_str(), t, c, end), ("example.org", 28, 1, q.len()));
    let addrs = [
      "93.184.215.14".parse().unwrap(),
      "2606:2800::1".parse().unwrap(),
    ];
    let r = reply(&q, end, t, 0, &addrs);
    // One AAAA, the A left out.
    assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1);
    assert_eq!(r.len(), q.len() + 12 + 16);
    assert_eq!((r[2], r[3]), (0x81, 0x80));
    let nx = reply(&q, end, t, 3, &[]);
    assert_eq!((nx[3] & 0x0f, nx[7]), (3, 0));
    // A response, or a cut question, is no query.
    let mut resp = q.clone();
    resp[2] |= 0x80;
    assert!(question(&resp).is_none());
    assert!(question(&q[..14]).is_none());
  }

  #[test]
  fn this_device_s_loopback_is_out_of_reach() {
    for (a, ok) in [
      ("127.0.0.1:80", false),
      ("[::1]:80", false),
      ("[::ffff:127.0.0.1]:80", false),
      ("0.0.0.0:80", false),
      ("0.1.2.3:80", false),
      ("169.254.169.254:80", false),
      ("[fe80::1]:80", false),
      ("[::ffff:169.254.169.254]:80", false),
      ("192.168.1.10:22", true),
      ("10.0.0.5:22", true),
      // Tailscale's CGNAT range and the internet.
      ("100.101.102.103:22", true),
      ("151.101.2.132:443", true),
    ] {
      assert_eq!(reachable(&a.parse().unwrap()), ok, "{a}");
    }
    // This device's own addresses, whichever interface.
    let own = interface_addresses();
    assert!(own.iter().any(IpAddr::is_loopback), "{own:?}");
    for ip in own {
      assert!(!reachable(&SocketAddr::new(ip, 22)), "{ip}");
    }
    if let Some(ip) = lan_address() {
      assert!(!reachable(&SocketAddr::new(ip, 22)), "{ip}");
    }
  }

  type Ws = WebSocketStream<tokio::io::DuplexStream>;

  /// A client of `serve_with`, past the first credit.
  async fn client(udp_idle: Duration) -> (Ws, tokio::task::JoinHandle<()>) {
    use tokio_tungstenite::tungstenite::protocol::Role;
    let (a, b) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(async move {
      let ws = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
      serve_with(ws, udp_idle).await;
    });
    let mut ws = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let first = next(&mut ws).await;
    assert_eq!(first[0], CONTINUE);
    assert_eq!(u32::from_le_bytes(first[5..9].try_into().unwrap()), CREDIT);
    (ws, server)
  }

  async fn next(ws: &mut Ws) -> Vec<u8> {
    match ws.next().await {
      Some(Ok(Message::Binary(b))) => b.to_vec(),
      other => panic!("{other:?}"),
    }
  }

  async fn say(ws: &mut Ws, kind: u8, id: u32, payload: &[u8]) {
    ws.send(Message::Binary(packet(kind, id, payload).into()))
      .await
      .unwrap();
  }

  /// A CONNECT's payload for UDP.
  fn udp(port: u16, host: &str) -> Vec<u8> {
    let mut u = vec![2u8];
    u.extend_from_slice(&port.to_le_bytes());
    u.extend_from_slice(host.as_bytes());
    u
  }

  /// A socket's "connection refused" (a closed port, as the host reports
  /// it) is the guest's refusal, wherever the host reports it or not.
  #[test]
  fn a_refused_datagram_is_said_refused() {
    let of = |k: std::io::ErrorKind| udp_reason(&k.into());
    assert_eq!(of(std::io::ErrorKind::ConnectionRefused), REASON_REFUSED);
    assert_eq!(
      udp_reason(&std::io::Error::from_raw_os_error(libc::ECONNREFUSED)),
      REASON_REFUSED
    );
    for other in [
      std::io::ErrorKind::NetworkUnreachable,
      std::io::ErrorKind::HostUnreachable,
      std::io::ErrorKind::PermissionDenied,
    ] {
      assert_eq!(of(other), REASON_UNREACHABLE);
    }
  }

  /// A UDP stream with nothing said either way is closed as done, once
  /// idle: to a socket that never answers, and to a closed port on a host
  /// that does not report it.
  #[tokio::test]
  async fn a_quiet_datagram_stream_is_closed_once_idle() {
    let Some(ip) = lan_address() else {
      eprintln!("no non-loopback address here: UDP to a socket not checked");
      return;
    };
    let idle = Duration::from_millis(300);
    let (mut ws, server) = client(idle).await;
    let silent = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let mut ports = vec![silent.local_addr().unwrap().port()];
    let (closed, told) = closed_port(ip);
    if !told {
      ports.push(closed);
    }
    for (id, port) in (20..).zip(ports) {
      EXCEPT.lock().unwrap().push(SocketAddr::new(ip, port));
      let begun = std::time::Instant::now();
      say(&mut ws, CONNECT, id, &udp(port, &ip.to_string())).await;
      say(&mut ws, DATA, id, b"anyone?").await;
      let p = next(&mut ws).await;
      assert_eq!(p, packet(CLOSE, id, &[REASON_DONE]));
      assert!(begun.elapsed() >= idle, "{:?}", begun.elapsed());
    }
    drop(ws);
    server.await.unwrap();
  }

  /// A Wisp client over a WebSocket to `serve`: the first credit,
  /// refusals as CLOSE with their reason, UDP both ways and refused, the
  /// resolver (the end-to-end test carries
  /// real data: `apk add` in the guest).
  #[tokio::test]
  async fn streams_carry_data_and_closes() {
    let (mut ws, server) = client(UDP_IDLE).await;
    // Loopback is refused as blocked.
    let mut c = vec![1u8];
    c.extend_from_slice(&9u16.to_le_bytes());
    c.extend_from_slice(b"127.0.0.1");
    say(&mut ws, CONNECT, 7, &c).await;
    let closed = next(&mut ws).await;
    assert_eq!(closed, packet(CLOSE, 7, &[REASON_BLOCKED]));
    // UDP: an echo carries a datagram both ways; a closed port is refused,
    // where the host reports it (else it closes once idle, above).
    if let Some(ip) = lan_address() {
      let echo = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
      let port = echo.local_addr().unwrap().port();
      EXCEPT.lock().unwrap().push(SocketAddr::new(ip, port));
      tokio::spawn(async move {
        let mut b = [0u8; 100];
        while let Ok((n, from)) = echo.recv_from(&mut b).await {
          let _ = echo.send_to(&b[..n], from).await;
        }
      });
      say(&mut ws, CONNECT, 8, &udp(port, &ip.to_string())).await;
      say(&mut ws, DATA, 8, b"ping").await;
      let d = next(&mut ws).await;
      assert_eq!((d[0], &d[5..]), (DATA, &b"ping"[..]));
      let (gone, told) = closed_port(ip);
      if told {
        EXCEPT.lock().unwrap().push(SocketAddr::new(ip, gone));
        say(&mut ws, CONNECT, 9, &udp(gone, &ip.to_string())).await;
        for d in [&b"x"[..], b"y", b"z"] {
          say(&mut ws, DATA, 9, d).await;
        }
        let closed = next(&mut ws).await;
        assert_eq!(closed, packet(CLOSE, 9, &[REASON_REFUSED]));
      } else {
        eprintln!("this host does not report a closed UDP port: not refused here");
      }
    } else {
      eprintln!("no non-loopback address here: UDP to a socket not checked");
    }
    // Loopback is refused for UDP too.
    say(&mut ws, CONNECT, 11, &udp(53, "127.0.0.1")).await;
    let closed = next(&mut ws).await;
    assert_eq!(closed, packet(CLOSE, 11, &[REASON_BLOCKED]));
    // The resolver answers from the system's.
    say(&mut ws, CONNECT, 10, &udp(53, RESOLVER)).await;
    let mut q = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    q.extend_from_slice(b"\x09localhost\x00\x00\x01\x00\x01");
    say(&mut ws, DATA, 10, &q).await;
    let d = next(&mut ws).await;
    assert_eq!(d[0], DATA);
    let r = &d[5..];
    assert_eq!((r[0], r[1], r[3] & 0x0f), (0x12, 0x34, 0));
    assert!(r.ends_with(&[127, 0, 0, 1]), "{r:?}");
    drop(ws);
    server.await.unwrap();
  }

  /// An ID used again ends the stream that had it (its socket closed, not
  /// left running unseen); past `MAX_STREAMS` open, a stream is refused as
  /// throttled.
  #[tokio::test]
  async fn a_reused_id_ends_its_stream_and_streams_are_capped() {
    let (a, b) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
      let ws = WebSocketStream::from_raw_socket(
        b,
        tokio_tungstenite::tungstenite::protocol::Role::Server,
        None,
      )
      .await;
      serve(ws).await;
    });
    let mut ws = WebSocketStream::from_raw_socket(
      a,
      tokio_tungstenite::tungstenite::protocol::Role::Client,
      None,
    )
    .await;
    let _credit = ws.next().await;
    if let Some(ip) = lan_address() {
      let l = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
      let port = l.local_addr().unwrap().port();
      EXCEPT.lock().unwrap().push(SocketAddr::new(ip, port));
      let mut c = vec![1u8];
      c.extend_from_slice(&port.to_le_bytes());
      c.extend_from_slice(ip.to_string().as_bytes());
      ws.send(Message::Binary(packet(CONNECT, 5, &c).into()))
        .await
        .unwrap();
      let (mut first, _) = l.accept().await.unwrap();
      ws.send(Message::Binary(packet(CONNECT, 5, &c).into()))
        .await
        .unwrap();
      let (_second, _) = l.accept().await.unwrap();
      let mut b = [0u8; 8];
      let n = tokio::time::timeout(Duration::from_secs(5), first.read(&mut b))
        .await
        .expect("the first stream's socket closed")
        .unwrap_or(0);
      assert_eq!(n, 0, "the first stream ended");
    }
    let udp = {
      let mut u = vec![2u8];
      u.extend_from_slice(&53u16.to_le_bytes());
      u.extend_from_slice(RESOLVER.as_bytes());
      u
    };
    // One more than the cap (the TCP stream above may still be open).
    for id in 100..=100 + MAX_STREAMS as u32 {
      ws.send(Message::Binary(packet(CONNECT, id, &udp).into()))
        .await
        .unwrap();
    }
    loop {
      let Some(Ok(Message::Binary(p))) = ws.next().await else {
        panic!("no answer")
      };
      if p[0] == CLOSE && p[5] == REASON_THROTTLED {
        let id = u32::from_le_bytes(p[1..5].try_into().unwrap());
        assert!(id >= 99 + MAX_STREAMS as u32, "{id}");
        break;
      }
    }
  }
}
