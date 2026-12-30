//! Dedicated spaces iroh endpoint (`spaces-endpoint.key`) and isolated ALPN
//! router (docs/spaces/identity-protocol-memory.md §1.1, §3.1).
//!
//! - Uses its own `spaces-endpoint.key` (never the personal node's `node.key`),
//!   created lazily on first space and rotatable independently.
//! - Registers **only** `stitch/space/1` and `stitch/space-join/1`. Personal
//!   protocols (`stitch/node/*`, `stitch/pair/*`, `stitch/screen/*`, etc.) do
//!   not exist on this endpoint.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iroh::endpoint::{Connection, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use tokio::time::timeout;

use crate::auth::{HANDSHAKE_TIME, PeerAuth, auth_initiator, auth_responder};
use crate::join::{JoinConfirmer, JoinedSpace, handle_join, join_space_with_confirm};
use crate::pq::shared_crypto_provider;
use crate::sync::{
  KEPT_ANSWER_TIME, SyncReport, serve_sync_stream, sweep_tips_from_peer, sync_answered_in,
  sync_with_peer, tell_peer,
};
use crate::wire::{EndpointHint, SPACE_ALPN_1, SPACE_JOIN_ALPN_1, SpaceInvite};
use crate::{Error, Result, SpaceManager};

/// Discovery mode for the spaces endpoint (`Local` for tests/LAN-only, `N0` for
/// public iroh relay + DNS lookup).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discovery {
  N0,
  Local,
}

/// Load or create the dedicated 32-byte `spaces-endpoint.key` (`0600`).
pub fn load_or_create_endpoint_key(path: &Path) -> Result<SecretKey> {
  if path.exists() {
    let bytes = fs::read(path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
    let arr: [u8; 32] = bytes
      .try_into()
      .map_err(|_| Error::Protocol(format!("{}: expected 32-byte key", path.display())))?;
    return Ok(SecretKey::from_bytes(&arr));
  }
  generate_and_save_endpoint_key(path)
}

/// Generate and atomically write a fresh `spaces-endpoint.key` (used both on
/// lazy creation and when rotating the spaces endpoint independently of the
/// personal fleet).
pub fn generate_and_save_endpoint_key(path: &Path) -> Result<SecretKey> {
  let mut bytes = [0u8; 32];
  rand::fill(&mut bytes);
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent).map_err(|e| Error::Io(format!("{}: {e}", parent.display())))?;
  }
  let tmp = path.with_extension("key.tmp");
  stitch_sig::create_private(&tmp, &bytes).map_err(|e| Error::Io(e.to_string()))?;
  fs::rename(&tmp, path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
  Ok(SecretKey::from_bytes(&bytes))
}

/// A live dedicated spaces endpoint running only `stitch/space/1` and
/// `stitch/space-join/1`.
pub struct SpacesEndpoint {
  key_path: PathBuf,
  discovery: Discovery,
  endpoint: Endpoint,
  router: Router,
  manager: Arc<SpaceManager>,
}

impl SpacesEndpoint {
  /// Bind a spaces endpoint with key stored at `key_path` (created lazily if
  /// absent) serving only `stitch/space/1` and `stitch/space-join/1`.
  pub async fn bind(
    key_path: impl Into<PathBuf>,
    discovery: Discovery,
    manager: Arc<SpaceManager>,
  ) -> Result<Self> {
    let key_path = key_path.into();
    let secret = load_or_create_endpoint_key(&key_path)?;
    Self::bind_with_key(key_path, discovery, secret, manager).await
  }

  async fn bind_with_key(
    key_path: PathBuf,
    discovery: Discovery,
    secret: SecretKey,
    manager: Arc<SpaceManager>,
  ) -> Result<Self> {
    let mut builder = match discovery {
      Discovery::N0 => Endpoint::builder(presets::N0),
      Discovery::Local => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
    };
    builder = builder
      .crypto_provider(shared_crypto_provider())
      .secret_key(secret)
      .alpns(vec![SPACE_ALPN_1.to_vec(), SPACE_JOIN_ALPN_1.to_vec()]);
    let endpoint = builder
      .bind()
      .await
      .map_err(|e| Error::Net(format!("bind spaces endpoint: {e}")))?;

    let local_ep = endpoint.id();
    let router = Router::builder(endpoint.clone())
      .accept(
        SPACE_ALPN_1,
        SpaceProtocolHandler {
          manager: manager.clone(),
          local_ep,
        },
      )
      .accept(
        SPACE_JOIN_ALPN_1,
        SpaceJoinProtocolHandler {
          manager: manager.clone(),
          local_ep,
        },
      )
      .spawn();

    Ok(Self {
      key_path,
      discovery,
      endpoint,
      router,
      manager,
    })
  }

  pub fn id(&self) -> EndpointId {
    self.endpoint.id()
  }

  pub fn addr(&self) -> EndpointAddr {
    self.endpoint.addr()
  }

  pub fn endpoint_hint(&self) -> EndpointHint {
    EndpointHint::from_addr(&self.addr())
  }

  pub fn manager(&self) -> &Arc<SpaceManager> {
    &self.manager
  }

  /// Rotate `spaces-endpoint.key` independently of the personal fleet: closes
  /// the old endpoint/router and binds a new one with a fresh `EndpointId`.
  /// Caller then publishes fresh `SpaceRoute` statements in remaining spaces.
  pub async fn rotate(self) -> Result<Self> {
    let key_path = self.key_path;
    let discovery = self.discovery;
    let manager = self.manager;
    manager.close_all_connections();
    let _ = self.router.shutdown().await;
    self.endpoint.close().await;
    let secret = generate_and_save_endpoint_key(&key_path)?;
    Self::bind_with_key(key_path, discovery, secret, manager).await
  }

  /// Dial an inviter on `stitch/space-join/1` and execute the join handshake.
  pub async fn join(&self, invite: &SpaceInvite, display_name: String) -> Result<JoinedSpace> {
    self.join_with_confirm(invite, display_name, None).await
  }

  /// Dial an inviter on `stitch/space-join/1` with an optional joiner-side SAS
  /// confirmation callback (Finding 12).
  pub async fn join_with_confirm(
    &self,
    invite: &SpaceInvite,
    display_name: String,
    confirmer: Option<JoinConfirmer>,
  ) -> Result<JoinedSpace> {
    let mut last_err = Error::Net("no invite endpoints reachable".into());
    for hint in &invite.endpoints {
      let addr = hint.to_addr()?;
      match self.endpoint.connect(addr, SPACE_JOIN_ALPN_1).await {
        Ok(conn) => {
          struct CloseOnDrop<'a>(&'a Connection, bool);
          impl Drop for CloseOnDrop<'_> {
            fn drop(&mut self) {
              if !self.1 {
                self.0.close(0u32.into(), b"join cancelled");
              }
            }
          }
          let mut guard = CloseOnDrop(&conn, false);
          let res =
            join_space_with_confirm(&conn, self.id(), invite, display_name, confirmer).await;
          guard.1 = true;
          conn.close(0u32.into(), b"join done");
          return res;
        }
        Err(e) => {
          last_err = Error::Net(format!("connect join: {e}"));
        }
      }
    }
    Err(last_err)
  }

  /// Connect and authenticate on `stitch/space/1` for `space` to `peer_addr`,
  /// reusing an already-open authenticated connection to `peer_addr.id` when
  /// still live (never accumulating stale outbound handles).
  pub async fn connect_space(
    &self,
    space: stitch_space::SpaceId,
    peer_addr: EndpointAddr,
  ) -> Result<(Connection, PeerAuth)> {
    if let Some((conn, auth)) = self.manager.reuse_connection(&space, peer_addr.id) {
      return Ok((conn, auth));
    }
    let conn = self
      .endpoint
      .connect(peer_addr, SPACE_ALPN_1)
      .await
      .map_err(|e| Error::Net(format!("connect space: {e}")))?;
    let auth = match timeout(
      HANDSHAKE_TIME,
      auth_initiator(&conn, self.id(), &self.manager, space),
    )
    .await
    {
      Ok(Ok(a)) => a,
      Ok(Err(e)) => {
        conn.close(1u32.into(), b"auth failed");
        return Err(e);
      }
      Err(_) => {
        conn.close(2u32.into(), b"auth timeout");
        return Err(Error::Net("space auth timed out".into()));
      }
    };
    self.manager.register_connection(&auth, conn.clone(), true);
    Ok((conn, auth))
  }

  /// Connect, authenticate, run one bidirectional sync pass with an explicit
  /// `allowance` (still deducting ingested non-backlog bytes from the
  /// manager's daily tracker), and cleanly close & unregister the connection.
  pub async fn sync_peer(
    &self,
    space: stitch_space::SpaceId,
    peer_addr: EndpointAddr,
    allowance: &stitch_space::Allowance,
  ) -> Result<SyncReport> {
    let (conn, auth) = self.connect_space(space, peer_addr).await?;
    let report = sync_with_peer(&conn, &auth, &self.manager, space, allowance).await;
    self.manager.unregister_connection(&auth, &conn);
    conn.close(0u32.into(), b"sync done");
    report
  }

  /// Bidirectional sync using `SpaceManager`'s persistent per-member
  /// `DailyAllowance` (one-shot: closes connection afterwards).
  pub async fn sync_peer_tracked(
    &self,
    space: stitch_space::SpaceId,
    peer_addr: EndpointAddr,
  ) -> Result<SyncReport> {
    let allowance = self.manager.allowance_snapshot(&space);
    self.sync_peer(space, peer_addr, &allowance).await
  }

  /// Bidirectional sync reusing a **kept** authenticated QUIC connection to
  /// `peer_addr` (1 RTT per live message push, no repeated PQ handshakes).
  /// If a reused connection has gone stale, closes it and transparently
  /// reconnects once. Kept connections are still torn down immediately by
  /// `SpaceManager::enforce_cutoffs` on removal/revocation and on shutdown.
  pub async fn sync_peer_kept(
    &self,
    space: stitch_space::SpaceId,
    peer_addr: EndpointAddr,
  ) -> Result<SyncReport> {
    let allowance = self.manager.allowance_snapshot(&space);
    if let Some((conn, auth)) = self.manager.reuse_connection(&space, peer_addr.id) {
      let done = sync_answered_in(
        &conn,
        &auth,
        &self.manager,
        space,
        &allowance,
        KEPT_ANSWER_TIME,
      );
      match done.await {
        Ok(report) => return Ok(report),
        Err(_) => {
          self.manager.unregister_connection(&auth, &conn);
          conn.close(1u32.into(), b"stale");
        }
      }
    }
    let (conn, auth) = self.connect_space(space, peer_addr).await?;
    match sync_with_peer(&conn, &auth, &self.manager, space, &allowance).await {
      Ok(report) => Ok(report),
      Err(e) => {
        self.manager.unregister_connection(&auth, &conn);
        conn.close(1u32.into(), b"sync error");
        Err(e)
      }
    }
  }

  /// Pre-removal tip sweep (§1.5) against a reachable peer.
  pub async fn sweep_tips(
    &self,
    space: stitch_space::SpaceId,
    peer_addr: EndpointAddr,
    member: stitch_space::MemberId,
  ) -> Result<stitch_space::Pins> {
    let (conn, auth) = self.connect_space(space, peer_addr).await?;
    let pins = sweep_tips_from_peer(&conn, &self.manager, space, member).await;
    self.manager.unregister_connection(&auth, &conn);
    conn.close(0u32.into(), b"tips done");
    pins
  }

  /// Hands `statements` (this member's departure) to a peer: whether they
  /// ended this member's access there (`sync::tell_peer`).
  pub async fn tell(
    &self,
    space: stitch_space::SpaceId,
    peer_addr: EndpointAddr,
    statements: Vec<stitch_space::Signed>,
  ) -> Result<bool> {
    let (conn, auth) = self.connect_space(space, peer_addr).await?;
    let told = tell_peer(&conn, statements).await;
    self.manager.unregister_connection(&auth, &conn);
    conn.close(0u32.into(), b"told");
    told
  }

  pub async fn shutdown(self) {
    self.manager.close_all_connections();
    let _ = self.router.shutdown().await;
    self.endpoint.close().await;
  }
}

#[derive(Clone)]
struct SpaceProtocolHandler {
  manager: Arc<SpaceManager>,
  local_ep: EndpointId,
}

impl std::fmt::Debug for SpaceProtocolHandler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("SpaceProtocolHandler")
      .field("local_ep", &self.local_ep)
      .finish()
  }
}

impl ProtocolHandler for SpaceProtocolHandler {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    // Cap concurrent unauthenticated connections and time-bound `accept_bi`
    // so a peer that opens no stream cannot park a task forever (Finding 3).
    let Some(unauth_permit) = self.manager.auth_guard.try_acquire_unauth_conn() else {
      conn.close(6u32.into(), b"busy");
      return Ok(());
    };
    let Ok(Ok((mut send, mut recv))) = timeout(HANDSHAKE_TIME, conn.accept_bi()).await else {
      conn.close(2u32.into(), b"handshake timeout");
      return Ok(());
    };
    let auth = match timeout(
      HANDSHAKE_TIME,
      auth_responder(&conn, self.local_ep, &self.manager, &mut send, &mut recv),
    )
    .await
    {
      Ok(Ok(a)) => a,
      _ => {
        conn.close(1u32.into(), b"refused");
        return Ok(());
      }
    };
    // Authenticated: release the unauthenticated connection slot immediately.
    drop(unauth_permit);
    self.manager.register_connection(&auth, conn.clone(), false);

    while let Ok((mut s, mut r)) = conn.accept_bi().await {
      if serve_sync_stream(&self.manager, &auth, &mut s, &mut r, true)
        .await
        .is_err()
      {
        conn.close(1u32.into(), b"sync ended");
        break;
      }
    }
    self.manager.unregister_connection(&auth, &conn);
    Ok(())
  }
}

#[derive(Clone)]
struct SpaceJoinProtocolHandler {
  manager: Arc<SpaceManager>,
  local_ep: EndpointId,
}

impl std::fmt::Debug for SpaceJoinProtocolHandler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("SpaceJoinProtocolHandler")
      .field("local_ep", &self.local_ep)
      .finish()
  }
}

impl ProtocolHandler for SpaceJoinProtocolHandler {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    let Some(_unauth_permit) = self.manager.auth_guard.try_acquire_unauth_conn() else {
      conn.close(6u32.into(), b"busy");
      return Ok(());
    };
    let _ = handle_join(conn, self.local_ep, self.manager.clone()).await;
    Ok(())
  }
}
