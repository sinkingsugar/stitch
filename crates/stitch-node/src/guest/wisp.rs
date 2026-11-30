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
//! of data closes the stream both ways. The only policy: this device's own
//! loopback is not reachable (the node's servers live there), the LAN and
//! beyond are.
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

/// Whether the guest may reach `addr`: not this device's own loopback.
pub(crate) fn reachable(addr: &SocketAddr) -> bool {
  let ip = addr.ip();
  let ip = match ip {
    std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
    v4 => v4,
  };
  !(ip.is_loopback() || ip.is_unspecified())
}

struct Stream {
  /// Data for the socket; dropped to close it.
  tx: mpsc::UnboundedSender<Vec<u8>>,
  received: u32,
  udp: bool,
  reader: tokio::task::AbortHandle,
}

/// Serves one Wisp connection until it closes; its streams' sockets close
/// with it.
pub(crate) async fn serve<S>(ws: WebSocketStream<S>)
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
  let (mut sink, mut source) = ws.split();
  let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
  let writer = tokio::spawn(async move {
    while let Some(p) = out_rx.recv().await {
      if sink.send(Message::Binary(p.into())).await.is_err() {
        break;
      }
    }
    let _ = sink.close().await;
  });
  let _ = out.send(packet(CONTINUE, 0, &CREDIT.to_le_bytes()));
  let mut streams: HashMap<u32, Stream> = HashMap::new();
  // Streams whose socket ended on its own, told by their tasks.
  let (ended_tx, mut ended_rx) = mpsc::unbounded_channel::<u32>();
  loop {
    let msg = tokio::select! {
      m = source.next() => m,
      Some(id) = ended_rx.recv() => {
        streams.remove(&id);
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
          let _ = out.send(packet(CLOSE, id, &[REASON_INVALID]));
          continue;
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let task = if tcp {
          tokio::spawn(stream(id, host, port, rx, out.clone(), ended_tx.clone()))
        } else {
          tokio::spawn(datagrams(id, host, port, rx, out.clone(), ended_tx.clone()))
        };
        streams.insert(
          id,
          Stream {
            tx,
            received: 0,
            udp: !tcp,
            reader: task.abort_handle(),
          },
        );
      }
      DATA => {
        if let Some(s) = streams.get_mut(&id) {
          let _ = s.tx.send(payload.to_vec());
          // UDP streams take no credit (the SDK sends their datagrams as
          // they come).
          s.received += 1;
          if !s.udp && s.received >= CREDIT / 2 {
            s.received = 0;
            let _ = out.send(packet(CONTINUE, id, &CREDIT.to_le_bytes()));
          }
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

async fn stream(
  id: u32,
  host: String,
  port: u16,
  mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
  out: mpsc::UnboundedSender<Vec<u8>>,
  ended: mpsc::UnboundedSender<u32>,
) {
  let sock = match connect(&host, port).await {
    Ok(s) => s,
    Err(reason) => {
      let _ = out.send(packet(CLOSE, id, &[reason]));
      let _ = ended.send(id);
      return;
    }
  };
  let (mut r, mut w) = sock.into_split();
  // To the socket: what the guest sends, until it closes the stream.
  tokio::spawn(async move {
    while let Some(d) = rx.recv().await {
      if w.write_all(&d).await.is_err() {
        return;
      }
    }
    let _ = w.shutdown().await;
  });
  let mut buf = vec![0u8; 32 * 1024];
  loop {
    match r.read(&mut buf).await {
      Ok(0) => {
        let _ = out.send(packet(CLOSE, id, &[REASON_DONE]));
        break;
      }
      Ok(n) => {
        if out.send(packet(DATA, id, &buf[..n])).is_err() {
          break;
        }
      }
      Err(_) => {
        let _ = out.send(packet(CLOSE, id, &[REASON_UNREACHABLE]));
        break;
      }
    }
  }
  let _ = ended.send(id);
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
  mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
  out: mpsc::UnboundedSender<Vec<u8>>,
  ended: mpsc::UnboundedSender<u32>,
) {
  if host == RESOLVER {
    if port == 53 {
      while let Ok(Some(q)) = tokio::time::timeout(UDP_IDLE, rx.recv()).await {
        let out = out.clone();
        tokio::spawn(async move {
          if let Some(r) = answer(&q).await {
            let _ = out.send(packet(DATA, id, &r));
          }
        });
      }
      let _ = out.send(packet(CLOSE, id, &[REASON_DONE]));
    } else {
      let _ = out.send(packet(CLOSE, id, &[REASON_REFUSED]));
    }
    let _ = ended.send(id);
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
        d = tokio::time::timeout(UDP_IDLE, rx.recv()) => match d {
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
            if out.send(packet(DATA, id, &buf[..n])).is_err() {
              return Ok(());
            }
          }
          Err(e) => return Err(udp_reason(&e)),
        },
      }
    }
  }
  .await;
  let _ = out.send(packet(CLOSE, id, &[reason.err().unwrap_or(REASON_DONE)]));
  let _ = ended.send(id);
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
      ("192.168.1.10:22", true),
      ("151.101.2.132:443", true),
    ] {
      assert_eq!(reachable(&a.parse().unwrap()), ok, "{a}");
    }
  }

  /// A Wisp client over a WebSocket to `serve`: the first credit,
  /// refusals as CLOSE with their reason, UDP both ways and refused, the
  /// resolver (the end-to-end test carries
  /// real data: `apk add` in the guest).
  #[tokio::test]
  async fn streams_carry_data_and_closes() {
    let (a, b) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(async move {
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
    let next = |m: Option<Result<Message, _>>| match m {
      Some(Ok(Message::Binary(b))) => b.to_vec(),
      other => panic!("{other:?}"),
    };
    let first = next(ws.next().await);
    assert_eq!(first[0], CONTINUE);
    assert_eq!(u32::from_le_bytes(first[5..9].try_into().unwrap()), CREDIT);
    // Loopback is refused as blocked.
    let mut c = vec![1u8];
    c.extend_from_slice(&9u16.to_le_bytes());
    c.extend_from_slice(b"127.0.0.1");
    ws.send(Message::Binary(packet(CONNECT, 7, &c).into()))
      .await
      .unwrap();
    let closed = next(ws.next().await);
    assert_eq!((closed[0], closed[5]), (CLOSE, REASON_BLOCKED));
    assert_eq!(u32::from_le_bytes(closed[1..5].try_into().unwrap()), 7);
    let udp = |port: u16, host: &str| {
      let mut u = vec![2u8];
      u.extend_from_slice(&port.to_le_bytes());
      u.extend_from_slice(host.as_bytes());
      u
    };
    // UDP: an echo carries a datagram both ways; a closed port is refused.
    if let Some(ip) = lan_address() {
      let echo = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
      let port = echo.local_addr().unwrap().port();
      tokio::spawn(async move {
        let mut b = [0u8; 100];
        while let Ok((n, from)) = echo.recv_from(&mut b).await {
          let _ = echo.send_to(&b[..n], from).await;
        }
      });
      ws.send(Message::Binary(
        packet(CONNECT, 8, &udp(port, &ip.to_string())).into(),
      ))
      .await
      .unwrap();
      ws.send(Message::Binary(packet(DATA, 8, b"ping").into()))
        .await
        .unwrap();
      let d = next(ws.next().await);
      assert_eq!((d[0], &d[5..]), (DATA, &b"ping"[..]));
      let gone = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
      let closed_port = gone.local_addr().unwrap().port();
      drop(gone);
      ws.send(Message::Binary(
        packet(CONNECT, 9, &udp(closed_port, &ip.to_string())).into(),
      ))
      .await
      .unwrap();
      for d in [&b"x"[..], b"y", b"z"] {
        ws.send(Message::Binary(packet(DATA, 9, d).into()))
          .await
          .unwrap();
      }
      let closed = next(ws.next().await);
      assert_eq!(
        (closed[0], closed[5]),
        (CLOSE, REASON_REFUSED),
        "{closed:?}"
      );
    } else {
      eprintln!("no non-loopback address here: UDP to a socket not checked");
    }
    // Loopback is refused for UDP too.
    ws.send(Message::Binary(
      packet(CONNECT, 11, &udp(53, "127.0.0.1")).into(),
    ))
    .await
    .unwrap();
    let closed = next(ws.next().await);
    assert_eq!((closed[0], closed[5]), (CLOSE, REASON_BLOCKED));
    // The resolver answers from the system's.
    ws.send(Message::Binary(
      packet(CONNECT, 10, &udp(53, RESOLVER)).into(),
    ))
    .await
    .unwrap();
    let mut q = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    q.extend_from_slice(b"\x09localhost\x00\x00\x01\x00\x01");
    ws.send(Message::Binary(packet(DATA, 10, &q).into()))
      .await
      .unwrap();
    let d = next(ws.next().await);
    assert_eq!(d[0], DATA);
    let r = &d[5..];
    assert_eq!((r[0], r[1], r[3] & 0x0f), (0x12, 0x34, 0));
    assert!(r.ends_with(&[127, 0, 0, 1]), "{r:?}");
    drop(ws);
    server.await.unwrap();
  }
}
