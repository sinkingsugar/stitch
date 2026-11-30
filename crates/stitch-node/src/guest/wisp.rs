//! The guest's network (design §2.32): a Wisp server (v1) on the node's
//! loopback bridge, whose streams are real sockets of this device.
//!
//! The SDK's kernel runs in a worker, which takes its network as a spec
//! only, and Wisp is the spec that carries it over a WebSocket: the guest's
//! TCP stack ends in the page, each connection a Wisp stream to here,
//! where a `TcpStream` carries it. Names are resolved here, by the
//! system's resolver (the SDK gives the guest placeholder addresses and
//! passes the name on). No UDP beyond the guest's DNS (refused: the SDK
//! answers DNS itself). Wisp has no half-close: a guest's `shutdown(WR)`
//! does not reach the server, and the server's end of data closes the
//! stream both ways. The only policy: this device's own loopback is not
//! reachable (the node's servers live there), the LAN and beyond are.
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
        if !tcp {
          let _ = out.send(packet(CLOSE, id, &[REASON_INVALID]));
          continue;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(stream(id, host, port, rx, out.clone(), ended_tx.clone()));
        streams.insert(
          id,
          Stream {
            tx,
            received: 0,
            reader: task.abort_handle(),
          },
        );
      }
      DATA => {
        if let Some(s) = streams.get_mut(&id) {
          let _ = s.tx.send(payload.to_vec());
          s.received += 1;
          if s.received >= CREDIT / 2 {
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

async fn connect(host: &str, port: u16) -> Result<TcpStream, u8> {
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

  /// A Wisp client over a WebSocket to `serve`: the first credit, and
  /// refusals as CLOSE with their reason (the end-to-end test carries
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
    // UDP is refused.
    let mut u = vec![2u8];
    u.extend_from_slice(&53u16.to_le_bytes());
    u.extend_from_slice(b"1.1.1.1");
    ws.send(Message::Binary(packet(CONNECT, 8, &u).into()))
      .await
      .unwrap();
    let closed = next(ws.next().await);
    assert_eq!((closed[0], closed[5]), (CLOSE, REASON_INVALID));
    drop(ws);
    server.await.unwrap();
  }
}
