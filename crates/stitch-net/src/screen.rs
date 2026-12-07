//! Live desktop screen streaming and remote input over iroh (`stitch/screen/1`).
//!
//! Each interactive remote desktop or handoff session uses its own QUIC
//! connection on `SCREEN_ALPN`, separate from record sync (`stitch/node/1`),
//! so large image frames never block control, sync or approval traffic.
//!
//! Only peers trusted by `NodeState::allows` are accepted. Framing reuses the
//! length-prefixed postcard helpers from `proto`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use iroh::EndpointAddr;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use serde::{Deserialize, Serialize};

use crate::auth::{self, SCREEN_ALPN_2};
use crate::link::{Net, PeerKey};
use crate::node::{AskError, NodeState};
use crate::proto::{read_message, write_message};
use crate::{Error, Result};

/// ALPN for live desktop screen streaming and input.
pub const SCREEN_ALPN: &[u8] = b"stitch/screen/1";
/// Current wire version of `stitch/screen/1`.
pub const SCREEN_VERSION: u32 = 1;
/// The wire version on `stitch/screen/2` (Peer identity v2, design §2.6):
/// the same messages, behind the connection's authentication.
pub const SCREEN_VERSION_2: u32 = 2;
/// Connect timeout for opening a remote screen session.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Serves an accepted `stitch/screen/1` stream from a trusted peer.
pub type ScreenHandler =
  Box<dyn Fn(String, ScreenStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Codec of an encoded screen frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenCodec {
  Jpeg,
  Webp,
  Png,
  /// Reserved for future hardware-encoded video streaming.
  H264,
  /// Reserved for future hardware-encoded video streaming.
  Hevc,
}

impl ScreenCodec {
  pub fn mime(self) -> &'static str {
    match self {
      ScreenCodec::Jpeg => "image/jpeg",
      ScreenCodec::Webp => "image/webp",
      ScreenCodec::Png => "image/png",
      ScreenCodec::H264 => "video/h264",
      ScreenCodec::Hevc => "video/hevc",
    }
  }
}

/// A capturable display, window or pluggable external surface on a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenTarget {
  /// Stable target identifier on that node (e.g. `display:0`, `window:0x...`, `ext:name:id`).
  pub id: String,
  /// Human-readable label shown to the user and agent.
  pub title: String,
  /// Target kind: `"display"`, `"window"`, or `"surface"`.
  pub kind: String,
  /// Logical width in target pixel coordinates.
  pub width: u32,
  /// Logical height in target pixel coordinates.
  pub height: u32,
  /// Whether this target accepts pointer/keyboard input.
  pub interactive: bool,
}

/// Pointer button for remote input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenButton {
  Left,
  Right,
  Middle,
}

/// Key action for remote keyboard input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenKeyAction {
  Down,
  Up,
  Press,
}

/// Pointer or keyboard input event in the target's logical pixel coordinate space.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScreenInput {
  Move {
    x: f64,
    y: f64,
  },
  Button {
    x: f64,
    y: f64,
    button: ScreenButton,
    down: bool,
  },
  Click {
    x: f64,
    y: f64,
    button: ScreenButton,
    count: u8,
  },
  Scroll {
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
  },
  Key {
    key: String,
    action: ScreenKeyAction,
    #[serde(default)]
    modifiers: Vec<String>,
  },
  /// Literal UTF-8 text (paste, mobile keyboard, autofill).
  Text {
    text: String,
  },
}

/// Client-to-server messages on a `stitch/screen/1` stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ScreenClientMsg {
  Hello {
    version: u32,
    handoff: Option<String>,
    target: Option<String>,
    fps: u8,
    max_width: u32,
    quality: u8,
  },
  ListTargets,
  SelectTarget {
    target: String,
  },
  Input(ScreenInput),
  Tune {
    fps: u8,
    max_width: u32,
    quality: u8,
  },
  RequestFrame,
  HandBack {
    done: bool,
    note: Option<String>,
  },
  Bye,
}

/// Server-to-client messages on a `stitch/screen/1` stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ScreenServerMsg {
  Welcome {
    version: u32,
    node: String,
    target: ScreenTarget,
    handoff: Option<String>,
    reason: Option<String>,
  },
  Targets(Vec<ScreenTarget>),
  Frame {
    seq: u64,
    width: u32,
    height: u32,
    encoded_width: u32,
    encoded_height: u32,
    codec: ScreenCodec,
    data: Vec<u8>,
  },
  Notice {
    message: String,
  },
  Error {
    message: String,
    fatal: bool,
  },
  Ended {
    reason: String,
  },
}

/// One bidirectional `stitch/screen/1` stream.
pub struct ScreenStream {
  send: SendStream,
  recv: RecvStream,
  conn: Connection,
}

impl ScreenStream {
  pub(crate) fn new(conn: Connection, send: SendStream, recv: RecvStream) -> Self {
    Self { send, recv, conn }
  }

  /// The screen protocol version of this stream's connection:
  /// `SCREEN_VERSION_2` on `stitch/screen/2`, else `SCREEN_VERSION`. What
  /// a `Hello` and a `Welcome` on it carry.
  pub fn version(&self) -> u32 {
    if self.conn.alpn() == SCREEN_ALPN_2 {
      SCREEN_VERSION_2
    } else {
      SCREEN_VERSION
    }
  }

  pub fn split(self) -> (ScreenSender, ScreenReceiver) {
    (
      ScreenSender {
        send: self.send,
        conn: self.conn.clone(),
      },
      ScreenReceiver {
        recv: self.recv,
        _conn: self.conn,
      },
    )
  }

  pub async fn send_client(&mut self, msg: &ScreenClientMsg) -> Result<()> {
    write_message(&mut self.send, msg, "screen client").await
  }

  pub async fn recv_client(&mut self) -> Result<ScreenClientMsg> {
    read_message(&mut self.recv).await
  }

  pub async fn send_server(&mut self, msg: &ScreenServerMsg) -> Result<()> {
    write_message(&mut self.send, msg, "screen server").await
  }

  pub async fn recv_server(&mut self) -> Result<ScreenServerMsg> {
    read_message(&mut self.recv).await
  }

  pub fn close(mut self) {
    let _ = self.send.finish();
    self.conn.close(0u32.into(), b"done");
  }

  /// Finishes the send stream and waits briefly for the peer to read the last
  /// frame and close the connection.
  pub async fn finish(mut self) {
    let _ = self.send.finish();
    let _ = tokio::time::timeout(Duration::from_secs(2), self.conn.closed()).await;
    self.conn.close(0u32.into(), b"done");
  }
}

pub struct ScreenSender {
  send: SendStream,
  conn: Connection,
}

impl ScreenSender {
  pub async fn send_client(&mut self, msg: &ScreenClientMsg) -> Result<()> {
    write_message(&mut self.send, msg, "screen client").await
  }

  pub async fn send_server(&mut self, msg: &ScreenServerMsg) -> Result<()> {
    write_message(&mut self.send, msg, "screen server").await
  }

  pub fn close(mut self) {
    let _ = self.send.finish();
    self.conn.close(0u32.into(), b"done");
  }

  pub async fn finish(mut self) {
    let _ = self.send.finish();
    let _ = tokio::time::timeout(Duration::from_secs(2), self.conn.closed()).await;
    self.conn.close(0u32.into(), b"done");
  }
}

pub struct ScreenReceiver {
  recv: RecvStream,
  _conn: Connection,
}

impl ScreenReceiver {
  pub async fn recv_client(&mut self) -> Result<ScreenClientMsg> {
    read_message(&mut self.recv).await
  }

  pub async fn recv_server(&mut self) -> Result<ScreenServerMsg> {
    read_message(&mut self.recv).await
  }
}

impl Net {
  /// Opens a screen stream to a trusted peer node: on `stitch/screen/2`,
  /// authenticated, when this node pinned a fleet and the peer is a node
  /// of it with access; else (or when the peer does not serve `/2`) on
  /// `stitch/screen/1`, as before.
  pub async fn open_screen(&self, peer: EndpointAddr) -> Result<ScreenStream> {
    if let PeerKey::Node(node) = self.peer_key(&peer.id).await {
      // An upgraded node: `/2` alone, never a fallback to `/1`.
      return match self
        .dial_v2(&peer, node, SCREEN_ALPN_2, Some(CONNECT_TIMEOUT))
        .await
      {
        Ok((conn, _)) => {
          let (send, recv) = conn.open_bi().await.map_err(Error::net)?;
          Ok(ScreenStream::new(conn, send, recv))
        }
        Err(AskError::Unreachable(why)) => Err(Error::Net(why)),
        Err(AskError::Failed(e)) => Err(e),
      };
    }
    if !self.v1_allowed(&peer.id).await {
      return Err(Error::Refused(format!(
        "{}: not a legacy peer of this pinned node: stitch/screen/1 refused",
        peer.id.fmt_short()
      )));
    }
    let conn = tokio::time::timeout(CONNECT_TIMEOUT, self.endpoint().connect(peer, SCREEN_ALPN))
      .await
      .map_err(|_| Error::Net("timed out connecting for screen stream".into()))?
      .map_err(Error::net)?;
    let (send, recv) = conn.open_bi().await.map_err(Error::net)?;
    Ok(ScreenStream::new(conn, send, recv))
  }
}

#[derive(Clone)]
pub(crate) struct ScreenProtocolHandler {
  pub state: Arc<NodeState>,
}

impl std::fmt::Debug for ScreenProtocolHandler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "ScreenProtocolHandler({})", self.state.node)
  }
}

impl ProtocolHandler for ScreenProtocolHandler {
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
    let Some(handler) = self.state.screen_handler.get() else {
      conn.close(2u32.into(), b"screen streaming unavailable on this node");
      return Ok(());
    };
    let Ok((send, recv)) = conn.accept_bi().await else {
      return Ok(());
    };
    let stream = ScreenStream::new(conn, send, recv);
    (handler)(peer, stream).await;
    Ok(())
  }
}

/// `stitch/screen/2`: the screen stream is the connection's second stream,
/// accepted only once the peer authenticated (`auth::respond`).
#[derive(Clone)]
pub(crate) struct ScreenProtocolHandler2 {
  pub state: Arc<NodeState>,
  pub id: iroh::EndpointId,
}

impl std::fmt::Debug for ScreenProtocolHandler2 {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "ScreenProtocolHandler2({})", self.state.node)
  }
}

impl ProtocolHandler for ScreenProtocolHandler2 {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    let authed = match auth::respond(&self.state, &conn, SCREEN_ALPN_2, self.id).await {
      Ok(a) => a,
      Err(e) => {
        if self.state.v2().is_some() {
          eprintln!("stitch/screen/2 from {}: {e}", conn.remote_id().fmt_short());
        }
        return Ok(());
      }
    };
    let Some(handler) = self.state.screen_handler.get() else {
      conn.close(2u32.into(), b"screen streaming unavailable on this node");
      return Ok(());
    };
    let Ok((send, recv)) = conn.accept_bi().await else {
      return Ok(());
    };
    let stream = ScreenStream::new(conn, send, recv);
    (handler)(authed.name, stream).await;
    Ok(())
  }
}
