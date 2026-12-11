//! App service tunnels (design §2.10, "Services"): a page of an app the
//! user granted reaches a TCP service on one of the user's nodes, on that
//! node's loopback, through iroh, from wherever the page is served.
//!
//! Each tunnelled TCP connection is one bidirectional QUIC stream on a
//! connection of its own ALPN (`stitch/svc/1` between unpinned nodes,
//! `stitch/svc/2` behind Peer identity v2's authentication), apart from
//! record sync, so a large upload never holds up sync or approvals. The
//! dialer keeps that connection per peer and opens a stream per TCP
//! connection: a request costs a stream, not a handshake.
//!
//! On each stream the dialer sends one `SvcOpen` frame (which app, which
//! of its services); the serving node's handler (the host's: it checks the
//! user's grant and connects to the granted port on its own loopback)
//! answers one `SvcReply` frame, then both copy bytes until either side
//! closes. Only peers trusted by `NodeState::allows` (`/1`), or still
//! admitted with the bundle they authenticated with (`/2`, judged again on
//! each stream and when trust changes), are served.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{EndpointAddr, EndpointId};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::Error;
use crate::auth;
use crate::link::{Net, PeerKey};
use crate::node::{AskError, NodeState};
use crate::proto::{read_message, write_message};
use crate::trust::{KeyId, NodeId, Signed};

/// ALPN of service tunnels between unpinned nodes.
pub const SVC_ALPN: &[u8] = b"stitch/svc/1";
/// ALPN of service tunnels behind v2 authentication.
pub const SVC_ALPN_2: &[u8] = b"stitch/svc/2";
/// The version an `SvcOpen` carries: 2 hears `SvcRefusal::Starting`
/// (a service started on demand, not up yet); 1 hears it as `Down`.
pub const SVC_VERSION: u32 = 2;
/// The oldest version served (and the one a dialer falls back to when a
/// node of an older build refuses its version).
pub const SVC_VERSION_MIN: u32 = 1;
/// How long reaching a peer may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the serving node may take to answer an open (its grant
/// checked, the service connected).
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Streams one connection serves at once.
const MAX_STREAMS: usize = 64;

/// What a stream asks for: a service an app declared, by the app's
/// conversation (its thread) and name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvcOpen {
  pub version: u32,
  /// The thread whose conversation the app is in (a pinned app's: its).
  pub thread: String,
  /// The app's name.
  pub app: String,
  /// The service's name in its manifest.
  pub service: String,
}

/// Why a stream was refused, for the page to tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SvcRefusal {
  /// The user has not granted it (or no longer does), or the grant names
  /// another node.
  Consent,
  /// Granted, but nothing listens on the port.
  Down,
  /// This node serves no tunnels, or something else failed.
  Unavailable,
  /// Granted, and started on demand: not up yet, ask again. Sent only to
  /// dialers of version 2 or later (older ones hear `Down`); appended
  /// last, so the earlier variants keep their encoding.
  Starting,
}

impl SvcRefusal {
  pub fn word(self) -> &'static str {
    match self {
      SvcRefusal::Consent => "consent",
      SvcRefusal::Down => "down",
      SvcRefusal::Unavailable => "unavailable",
      SvcRefusal::Starting => "starting",
    }
  }
}

/// The serving node's answer to an `SvcOpen`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SvcReply {
  /// Connected: the stream's bytes are the service's from here on.
  Ready,
  Refused {
    kind: SvcRefusal,
    why: String,
  },
}

/// The byte stream to a service the host hands back.
pub trait SvcIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> SvcIo for T {}

/// Serves an `SvcOpen` from a trusted peer (its name): the connected
/// service, or why not.
pub type SvcHandler = Box<
  dyn Fn(
      String,
      SvcOpen,
    ) -> Pin<
      Box<dyn Future<Output = std::result::Result<Box<dyn SvcIo>, (SvcRefusal, String)>> + Send>,
    > + Send
    + Sync,
>;

/// Who an accepted `/2` connection authenticated as: its node, the
/// bundle it signed with, what it carried (`None`: `/1`, by endpoint).
type Who = Option<(NodeId, KeyId, Arc<Vec<Signed>>)>;

/// What a node keeps for tunnels.
#[derive(Default)]
pub(crate) struct SvcState {
  pub(crate) handler: OnceLock<SvcHandler>,
  /// Connections dialed, by peer: one per peer, a stream per tunnel.
  dialed: Mutex<HashMap<EndpointId, Connection>>,
  /// Connections accepted, with who they were authenticated as (`None`:
  /// on `/1`, by endpoint), so a node no longer trusted loses them.
  accepted: Mutex<Vec<(Connection, Who)>>,
}

/// Closes the tunnels accepted from peers no longer trusted (trust read
/// afresh: `NodeState::recheck_trust`). Blocking.
pub(crate) fn close_unadmitted(state: &NodeState) {
  let held: Vec<_> = {
    let mut a = state.svc.accepted.lock().expect("svc lock");
    a.retain(|(c, _)| c.close_reason().is_none());
    a.clone()
  };
  for (conn, who) in held {
    let ok = match &who {
      Some((node, key, carried)) => state.still_admitted(*node, *key, carried),
      None => state.allows(&conn.remote_id()).is_some(),
    };
    if !ok {
      conn.close(1u32.into(), b"not one of this user's nodes");
    }
  }
}

/// A tunnel to a service, open: the service's bytes both ways.
pub struct SvcStream {
  recv: RecvStream,
  send: SendStream,
  _conn: Connection,
}

impl AsyncRead for SvcStream {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<std::io::Result<()>> {
    Pin::new(&mut self.recv).poll_read(cx, buf)
  }
}

impl AsyncWrite for SvcStream {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<std::io::Result<usize>> {
    AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
  }

  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
  }
}

/// Why `open_svc` failed.
#[derive(Debug)]
pub enum SvcError {
  /// The peer could not be reached, or the connection failed.
  Unreachable(String),
  /// The peer refused the tunnel.
  Refused(SvcRefusal, String),
}

impl std::fmt::Display for SvcError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      SvcError::Unreachable(why) => write!(f, "unreachable: {why}"),
      SvcError::Refused(_, why) => write!(f, "{why}"),
    }
  }
}

impl Net {
  /// Opens a tunnel to a service of `peer` (a trusted node): on the
  /// connection kept with it for tunnels, else one dialed (`stitch/svc/2`,
  /// authenticated, when the peer is a node of this node's fleet;
  /// `stitch/svc/1` between unpinned nodes).
  pub async fn open_svc(
    &self,
    peer: EndpointAddr,
    open: &SvcOpen,
  ) -> std::result::Result<SvcStream, SvcError> {
    match self.open_svc_once(peer.clone(), open).await {
      // A node of an older build refuses a newer version as unavailable:
      // asked again in the oldest one (it then never hears `Starting`).
      Err(SvcError::Refused(SvcRefusal::Unavailable, _)) if open.version > SVC_VERSION_MIN => {
        let older = SvcOpen {
          version: SVC_VERSION_MIN,
          ..open.clone()
        };
        self.open_svc_once(peer, &older).await
      }
      r => r,
    }
  }

  async fn open_svc_once(
    &self,
    peer: EndpointAddr,
    open: &SvcOpen,
  ) -> std::result::Result<SvcStream, SvcError> {
    // A kept connection that died in between fails at its first stream:
    // dialed afresh once.
    for fresh in [false, true] {
      let conn = self.svc_conn(&peer, fresh).await?;
      let (mut send, mut recv) = match conn.open_bi().await {
        Ok(s) => s,
        Err(_) if !fresh => {
          self
            .state()
            .svc
            .dialed
            .lock()
            .expect("svc lock")
            .remove(&peer.id);
          continue;
        }
        Err(e) => return Err(SvcError::Unreachable(e.to_string())),
      };
      let asked = async {
        write_message(&mut send, open, "svc open").await?;
        read_message::<SvcReply>(&mut recv).await
      };
      let reply = match tokio::time::timeout(REPLY_TIMEOUT, asked).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) if !fresh => {
          self
            .state()
            .svc
            .dialed
            .lock()
            .expect("svc lock")
            .remove(&peer.id);
          continue;
        }
        Ok(Err(e)) => return Err(SvcError::Unreachable(e.to_string())),
        Err(_) => {
          return Err(SvcError::Unreachable(format!(
            "no answer within {}s",
            REPLY_TIMEOUT.as_secs()
          )));
        }
      };
      return match reply {
        SvcReply::Ready => Ok(SvcStream {
          recv,
          send,
          _conn: conn,
        }),
        SvcReply::Refused { kind, why } => Err(SvcError::Refused(kind, why)),
      };
    }
    unreachable!("the second attempt returns")
  }

  /// The connection kept with `peer` for tunnels, else one dialed.
  async fn svc_conn(
    &self,
    peer: &EndpointAddr,
    fresh: bool,
  ) -> std::result::Result<Connection, SvcError> {
    if !fresh
      && let Some(c) = self
        .state()
        .svc
        .dialed
        .lock()
        .expect("svc lock")
        .get(&peer.id)
        .filter(|c| c.close_reason().is_none())
    {
      return Ok(c.clone());
    }
    let conn = if let PeerKey::Node(node) = self.peer_key(&peer.id).await {
      // An upgraded node: `/2` alone, never a fallback to `/1`.
      match self
        .dial_v2(peer, node, SVC_ALPN_2, Some(CONNECT_TIMEOUT))
        .await
      {
        Ok((conn, _)) => conn,
        Err(AskError::Unreachable(why)) => return Err(SvcError::Unreachable(why)),
        Err(AskError::Failed(e)) => return Err(SvcError::Unreachable(e.to_string())),
      }
    } else {
      if !self.v1_allowed(&peer.id).await {
        return Err(SvcError::Unreachable(format!(
          "{}: not a legacy peer of this pinned node: stitch/svc/1 refused",
          peer.id.fmt_short()
        )));
      }
      let dial = self.endpoint().connect(peer.clone(), SVC_ALPN);
      match tokio::time::timeout(CONNECT_TIMEOUT, dial).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return Err(SvcError::Unreachable(e.to_string())),
        Err(_) => {
          return Err(SvcError::Unreachable(format!(
            "not reached within {}s",
            CONNECT_TIMEOUT.as_secs()
          )));
        }
      }
    };
    self
      .state()
      .svc
      .dialed
      .lock()
      .expect("svc lock")
      .insert(peer.id, conn.clone());
    Ok(conn)
  }
}

/// Serves the streams of an accepted tunnel connection, each checked
/// against trust as it comes.
async fn serve(state: Arc<NodeState>, conn: Connection, peer: String, who: Who) {
  state
    .svc
    .accepted
    .lock()
    .expect("svc lock")
    .push((conn.clone(), who.clone()));
  let slots = Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS));
  while let Ok((send, recv)) = conn.accept_bi().await {
    let Ok(permit) = slots.clone().acquire_owned().await else {
      break;
    };
    let (state, conn2, peer, who) = (state.clone(), conn.clone(), peer.clone(), who.clone());
    tokio::spawn(async move {
      let _permit = permit;
      let still = {
        let (st, remote) = (state.clone(), conn2.remote_id());
        tokio::task::spawn_blocking(move || match &who {
          Some((node, key, carried)) => st.still_admitted(*node, *key, carried),
          None => st.allows(&remote).is_some(),
        })
        .await
        .unwrap_or(false)
      };
      if !still {
        conn2.close(1u32.into(), b"not one of this user's nodes");
        return;
      }
      serve_stream(&state, conn2, peer, send, recv).await;
    });
  }
  let mut a = state.svc.accepted.lock().expect("svc lock");
  a.retain(|(c, _)| c.close_reason().is_none());
}

async fn serve_stream(
  state: &NodeState,
  conn: Connection,
  peer: String,
  mut send: SendStream,
  mut recv: RecvStream,
) {
  let open = match tokio::time::timeout(REPLY_TIMEOUT, read_message::<SvcOpen>(&mut recv)).await {
    Ok(Ok(o)) => o,
    _ => return,
  };
  let refuse = |kind, why: String| SvcReply::Refused { kind, why };
  let connected = if !(SVC_VERSION_MIN..=SVC_VERSION).contains(&open.version) {
    Err(refuse(
      SvcRefusal::Unavailable,
      format!(
        "tunnel version {} not served here (this node speaks {SVC_VERSION})",
        open.version
      ),
    ))
  } else {
    match state.svc.handler.get() {
      None => Err(refuse(
        SvcRefusal::Unavailable,
        format!("{} serves no app services", state.node),
      )),
      Some(h) => {
        let version = open.version;
        h(peer, open).await.map_err(|(k, why)| match k {
          // A dialer of version 1 cannot read `Starting`.
          SvcRefusal::Starting if version < 2 => refuse(SvcRefusal::Down, why),
          k => refuse(k, why),
        })
      }
    }
  };
  let mut io = match connected {
    Ok(io) => io,
    Err(r) => {
      let _ = write_message(&mut send, &r, "svc reply").await;
      let _ = send.finish();
      // Wait for the peer to read it before the stream goes.
      let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
      return;
    }
  };
  if write_message(&mut send, &SvcReply::Ready, "svc reply")
    .await
    .is_err()
  {
    return;
  }
  let mut tunnel = SvcStream {
    recv,
    send,
    _conn: conn,
  };
  let _ = tokio::io::copy_bidirectional(&mut tunnel, &mut io).await;
  let _ = tunnel.send.finish();
}

/// `stitch/svc/1`: tunnels between unpinned nodes, from trusted peers.
#[derive(Clone)]
pub(crate) struct SvcProtocolHandler {
  pub state: Arc<NodeState>,
}

impl std::fmt::Debug for SvcProtocolHandler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "SvcProtocolHandler({})", self.state.node)
  }
}

impl ProtocolHandler for SvcProtocolHandler {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    let remote = conn.remote_id();
    let state = self.state.clone();
    let allowed = tokio::task::spawn_blocking(move || state.allows(&remote))
      .await
      .ok()
      .flatten();
    let Some(peer) = allowed else {
      conn.close(1u32.into(), b"not one of this user's nodes");
      return Ok(());
    };
    serve(self.state.clone(), conn, peer, None).await;
    Ok(())
  }
}

/// `stitch/svc/2`: tunnels behind the connection's authentication
/// (`auth::respond`), whose streams follow it.
#[derive(Clone)]
pub(crate) struct SvcProtocolHandler2 {
  pub state: Arc<NodeState>,
  pub id: EndpointId,
}

impl std::fmt::Debug for SvcProtocolHandler2 {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "SvcProtocolHandler2({})", self.state.node)
  }
}

impl ProtocolHandler for SvcProtocolHandler2 {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    let authed = match auth::respond(&self.state, &conn, SVC_ALPN_2, self.id).await {
      Ok(a) => a,
      Err(e) => {
        if self.state.v2().is_some() {
          eprintln!("stitch/svc/2 from {}: {e}", conn.remote_id().fmt_short());
        }
        return Ok(());
      }
    };
    let who = Some((authed.node, authed.key, authed.statements.clone()));
    serve(self.state.clone(), conn, authed.name, who).await;
    Ok(())
  }
}

impl From<SvcError> for Error {
  fn from(e: SvcError) -> Error {
    match e {
      SvcError::Unreachable(why) => Error::Net(why),
      SvcError::Refused(_, why) => Error::Refused(why),
    }
  }
}
