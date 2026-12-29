//! A node on the network: an iroh endpoint that serves the protocol to the
//! user's other nodes and syncs with them.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointId, RelayMode, SecretKey};
use stitch_records::{NodeName, RepoId, kinds};
use stitch_store::{BlobStore, Index, RecordRoot, Role};

use crate::pair::{Invitation, PAIR_ALPN};
use crate::proto::{ALPN, TRANSFER_ALPN};
use crate::screen::{SCREEN_ALPN, ScreenHandler};
use crate::seen::SeenPeers;
use crate::trust::{KeyId, NodeId, Signed};
use crate::{Error, Peer, Peers, Result};

/// How a node finds others and is found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discovery {
  /// iroh's defaults: number 0's relays and DNS address lookup, which work
  /// across NATs and publish the node's ID and addresses to their servers.
  N0,
  /// Direct addresses only: no relays, nothing published.
  Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobPolicy {
  /// Pull every referenced blob this node lacks (always-on nodes).
  All,
  /// Fetch blobs on demand only (phones).
  Lazy,
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
  pub blobs: BlobPolicy,
}

/// How long the trusted peers are kept before they are read again.
const TRUSTED_FOR: Duration = Duration::from_secs(5);

/// The trusted peers kept: when read, `peers.toml`'s time then, the peers.
type Trusted = (Instant, Option<std::time::SystemTime>, Vec<Peer>);

/// A repository's last refresh for sync: when it began, whether it sealed.
type LastRefresh = Option<(Instant, bool)>;

/// Tests: a pause point (reached, then go).
#[cfg(test)]
pub(crate) type Gate = (
  std::sync::Arc<tokio::sync::Barrier>,
  std::sync::Arc<tokio::sync::Barrier>,
);

/// What happened on the node, for whoever runs it.
pub enum Event {
  /// A session this node served, with the peer's name.
  Session {
    peer: String,
    result: Result<SessionReport>,
  },
  /// A node joined through an invitation.
  Paired(Peer),
  /// This node, the fleet's migration seed, committed a peer's
  /// `stitch/migrate/2` admission (design §2.6, *Zero-touch migration*):
  /// published, so it spreads, and the peer's `/1` is cut.
  Migrated {
    name: String,
    node: String,
    /// Its bundle's fingerprint.
    fingerprint: String,
    /// The frozen legacy peers still on `/1` here.
    remaining: Vec<String>,
  },
  /// Every peer of the seed's frozen legacy list is upgraded and has
  /// completed a verified `/2` sync with it.
  MigrationComplete { peers: Vec<String> },
}

type Observer = Box<dyn Fn(&Event) + Send + Sync>;

/// Why `Net::ask_within` has no answer, or `Net::sync_within` no report.
#[derive(Debug)]
pub enum AskError {
  /// The peer could not be reached: nothing was asked or exchanged.
  Unreachable(String),
  /// It was asked (the exchange began), and failed: it may have been
  /// answered, or records taken in part.
  Failed(Error),
}

/// Answers a peer's question (the peer's name, the question), both in the
/// host's own encoding.
pub type Answerer =
  Box<dyn Fn(String, Vec<u8>) -> Pin<Box<dyn Future<Output = Vec<u8>> + Send>> + Send + Sync>;

/// Default idle lifetime of a sender's registered direct-source transfer lease
/// before automatic eviction if the receiver disconnects without releasing it.
const DEFAULT_TRANSFER_LEASE_TTL: Duration = Duration::from_secs(30 * 60);

struct SourceLease {
  /// Each file with what it was when registered (`identity`): opened
  /// later, it is served only if it is still that file.
  files: std::collections::HashMap<[u8; 32], TransferSource>,
  last_used: Instant,
}

/// A registered source: its path, and its device and inode then.
pub type TransferSource = (PathBuf, Option<(u64, u64)>);

/// An open file's device and inode: which file a descriptor is, to
/// register as a transfer's source the file that was read
/// (`TransferSources::register_hashed`).
pub fn file_identity(file: &std::fs::File) -> Option<(u64, u64)> {
  file
    .metadata()
    .ok()
    .filter(|m| m.is_file())
    .and_then(|m| identity(&m))
}

/// A file's device and inode, the path itself (a link is not followed).
fn identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
  }
  #[cfg(not(unix))]
  {
    let _ = meta;
    None
  }
}

struct TransferSourcesInner {
  next_lease: u64,
  leases: BTreeMap<u64, SourceLease>,
  ttl: Duration,
}

impl Default for TransferSourcesInner {
  fn default() -> Self {
    Self {
      next_lease: 1,
      leases: BTreeMap::new(),
      ttl: DEFAULT_TRANSFER_LEASE_TTL,
    }
  }
}

/// Registered local source files served directly by hash over `GetBlob` /
/// `GetBlobAt` without copying them into `<data>/transfers`.
///
/// Each transfer gets an idempotent lease ID; leases are released explicitly on
/// completion or cancellation and also expire after an idle TTL so a dropped
/// connection never leaks entries indefinitely.
#[derive(Default)]
pub struct TransferSources {
  inner: Mutex<TransferSourcesInner>,
}

impl TransferSources {
  /// Registers `files` (`blake3_hash -> local source path`) under a new lease
  /// ID. Sweeps any previously expired leases first.
  ///
  /// Each file is taken to be what its path names now. A caller that read
  /// the files (hashed them, judged them) uses `register_hashed`, with
  /// what it read: a path may name another file by the time it is here.
  pub fn register(&self, files: std::collections::HashMap<[u8; 32], PathBuf>) -> u64 {
    let files = files
      .into_iter()
      .map(|(h, p)| {
        let id = std::fs::symlink_metadata(&p)
          .ok()
          .filter(|m| m.is_file())
          .and_then(|m| identity(&m));
        (h, (p, id))
      })
      .collect();
    self.register_hashed(files)
  }

  /// `register`, each file with the identity (`file_identity`) of the
  /// descriptor it was hashed from: served later only if its path still
  /// names that very file (on Unix, never without an identity).
  pub fn register_hashed(&self, files: std::collections::HashMap<[u8; 32], TransferSource>) -> u64 {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    Self::sweep_locked(&mut inner);
    let lease = inner.next_lease;
    inner.next_lease = inner.next_lease.wrapping_add(1).max(1);
    if !files.is_empty() {
      inner.leases.insert(
        lease,
        SourceLease {
          files,
          last_used: Instant::now(),
        },
      );
    }
    lease
  }

  /// Releases `lease` (idempotent). Also sweeps expired leases.
  pub fn release_lease(&self, lease: u64) {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    inner.leases.remove(&lease);
    Self::sweep_locked(&mut inner);
  }

  /// Backward-compatible release by hash list for older peers calling
  /// `TransferCleanup { hashes }` without a lease ID: removes each hash from
  /// the oldest lease that holds it and drops leases that become empty.
  pub fn release_hashes(&self, hashes: &[[u8; 32]]) {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    for h in hashes {
      let mut empty_lease = None;
      for (&id, lease) in inner.leases.iter_mut() {
        if lease.files.remove(h).is_some() {
          if lease.files.is_empty() {
            empty_lease = Some(id);
          }
          break;
        }
      }
      if let Some(id) = empty_lease {
        inner.leases.remove(&id);
      }
    }
    Self::sweep_locked(&mut inner);
  }

  /// Looks up a registered source file for `hash`, refreshing its lease
  /// timestamp, and opens it outside the mutex.
  pub(crate) fn open(&self, hash: &[u8; 32]) -> Option<(u64, std::fs::File)> {
    let candidates: Vec<(u64, TransferSource)> = {
      let mut inner = self.inner.lock().expect("transfer_sources lock");
      Self::sweep_locked(&mut inner);
      let mut found = Vec::new();
      let now = Instant::now();
      for (&id, lease) in inner.leases.iter_mut() {
        if let Some(path) = lease.files.get(hash) {
          lease.last_used = now;
          found.push((id, path.clone()));
        }
      }
      found
    };
    for (id, (path, was)) in candidates {
      // Still the file that was registered: a link, or another file, put
      // at its path since is not served in its place.
      if let Ok(file) = std::fs::File::open(&path)
        && file.metadata().ok().and_then(|m| identity(&m)) == was
        && (was.is_some() || cfg!(not(unix)))
      {
        return Some((id, file));
      }
    }
    None
  }

  /// Refreshes `last_used` for `lease` while a long stream is actively reading.
  pub(crate) fn touch_lease(&self, lease: u64) {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    if let Some(entry) = inner.leases.get_mut(&lease) {
      entry.last_used = Instant::now();
    }
  }

  /// Evicts leases idle longer than `ttl`. Returns how many were removed.
  pub fn sweep_expired(&self) -> usize {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    Self::sweep_locked(&mut inner)
  }

  /// Number of currently active non-expired leases.
  pub fn active_leases(&self) -> usize {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    Self::sweep_locked(&mut inner);
    inner.leases.len()
  }

  /// Overrides the idle lease TTL (intended for tests).
  #[doc(hidden)]
  pub fn set_ttl(&self, ttl: Duration) {
    let mut inner = self.inner.lock().expect("transfer_sources lock");
    inner.ttl = ttl;
  }

  fn sweep_locked(inner: &mut TransferSourcesInner) -> usize {
    let ttl = inner.ttl;
    let before = inner.leases.len();
    inner.leases.retain(|_, l| l.last_used.elapsed() < ttl);
    before - inner.leases.len()
  }
}

/// What the protocol works on. The index is behind a mutex and only touched
/// from blocking tasks.
pub struct NodeState {
  pub node: NodeName,
  /// The repositories held here; one can be added while the node runs.
  roots: RwLock<BTreeMap<RepoId, RecordRoot>>,
  /// Where the record stores of projects live (`hold_projects`).
  projects_dir: Option<PathBuf>,
  pub index: Mutex<Index>,
  /// Each repository's refresh for sync (`refresh_root`): one at a time,
  /// and when the last began and whether it sealed.
  refreshes: Mutex<BTreeMap<RepoId, Arc<Mutex<LastRefresh>>>>,
  /// Tests: called by `refresh_root` just before it walks the root.
  #[cfg(test)]
  pub(crate) scan_hook: Mutex<Option<fn(&NodeState)>>,
  pub blobs: BlobStore,
  /// Optional transient blob store for direct node-to-node transfers
  /// (`<data>/transfers`, owner-only `0600`), isolated from durable blobs.
  pub(crate) transfer_blobs: OnceLock<BlobStore>,
  /// Direct source-file registry for zero-copy streaming sends (no staging
  /// copy into `<data>/transfers`).
  pub(crate) transfer_sources: TransferSources,
  /// The local allowlist, and where it is saved.
  pub peers: Mutex<Peers>,
  pub peers_path: Option<PathBuf>,
  pub policy: Policy,
  pub observer: Option<Observer>,
  /// Set once the host can answer; until then questions are refused.
  pub(crate) answerer: OnceLock<Answerer>,
  /// Set once the host can serve live screen streams (`stitch/screen/1`).
  pub(crate) screen_handler: OnceLock<ScreenHandler>,
  /// App service tunnels (`stitch/svc/1` and `/2`): who serves them here,
  /// the connections dialed and accepted for them.
  pub(crate) svc: crate::svc::SvcState,
  pub(crate) invitation: Mutex<Option<Invitation>>,
  /// The open `stitch/pair/2` invitation.
  pub(crate) invitation2: Mutex<Option<crate::pair2::Invitation2>>,
  /// Tests: where `stitch/pair/2` waits once every check passed, just
  /// before it takes the invitation (reached, then go).
  #[cfg(test)]
  pub(crate) pair2_gate: Mutex<Option<Gate>>,
  /// When each peer was last reached, and how (`peers-seen.toml`).
  seen: Mutex<SeenPeers>,
  seen_saved: Mutex<Option<Instant>>,
  /// `known_peers`, kept a few seconds: every incoming connection asks.
  trusted: Mutex<Option<Trusted>>,
  /// The connections kept with peers (link.rs).
  pub(crate) pool: Mutex<crate::link::Pool>,
  /// The newest protocol version this node speaks: below the current one
  /// only to test how a node of an older version is met.
  #[doc(hidden)]
  pub speaks: u32,
  /// Whether `stitch/node/2` and `stitch/screen/2` are served: false only
  /// to test how a node of a build before them is met.
  #[doc(hidden)]
  pub serves_v2: bool,
  /// Peer identity v2, once a fleet is pinned (`with_identity`); `None`:
  /// the node is exactly as before (design §2.6, "no pin, no change").
  pub(crate) v2_cell: OnceLock<crate::auth::V2>,
  /// `<data>/identity` (`with_identity`): where a fleet pinned live is
  /// read from (`activate_identity`).
  pub(crate) identity_dir: Option<PathBuf>,
  /// `stitch/migrate/2` (design §2.6, *Zero-touch migration*).
  pub(crate) migration: crate::migrate::Migration,
}

impl NodeState {
  pub fn new(
    node: NodeName,
    roots: BTreeMap<RepoId, RecordRoot>,
    index: Index,
    blobs: BlobStore,
    peers: Peers,
    peers_path: Option<PathBuf>,
    policy: Policy,
  ) -> Self {
    NodeState {
      node,
      roots: RwLock::new(roots),
      projects_dir: None,
      index: Mutex::new(index),
      refreshes: Mutex::default(),
      #[cfg(test)]
      scan_hook: Mutex::new(None),
      blobs,
      transfer_blobs: OnceLock::new(),
      transfer_sources: TransferSources::default(),
      peers: Mutex::new(peers),
      peers_path,
      policy,
      observer: None,
      answerer: OnceLock::new(),
      screen_handler: OnceLock::new(),
      svc: Default::default(),
      invitation: Mutex::new(None),
      invitation2: Mutex::new(None),
      #[cfg(test)]
      pair2_gate: Mutex::new(None),
      seen: Mutex::new(SeenPeers::default()),
      seen_saved: Mutex::new(None),
      trusted: Mutex::new(None),
      pool: Mutex::new(crate::link::Pool::default()),
      speaks: crate::proto::VERSION,
      serves_v2: true,
      v2_cell: OnceLock::new(),
      identity_dir: None,
      migration: crate::migrate::Migration::default(),
    }
  }

  /// Where `peers-seen.toml` is: beside `peers.toml`.
  pub fn seen_path(&self) -> Option<PathBuf> {
    self
      .peers_path
      .as_ref()
      .map(|p| p.with_file_name("peers-seen.toml"))
  }

  /// What this node knows of each peer's reachability.
  pub fn seen(&self) -> SeenPeers {
    self.seen.lock().expect("seen lock").clone()
  }

  /// A connection with `id` works: when, on which path, and its direct
  /// addresses, kept in the local list for the next dial.
  ///
  /// Called from async code: the peer's name comes from the trusted peers
  /// kept (`known_peers`), never read afresh here.
  pub fn note_reached(&self, id: &EndpointId, conn: &Connection) {
    let Some(name) = self.cached_name(id) else {
      return;
    };
    let direct = self.sample_path(&name, conn, true);
    if !direct.is_empty() {
      self.refresh_addrs(id, direct);
    }
  }

  /// A kept connection with `id` is used again: its path is sampled afresh
  /// (the handshake's sample is usually the relay, before iroh punches a
  /// direct path). Only the path, round trip and address change; a held
  /// connection is not a reach.
  pub fn note_path(&self, id: &EndpointId, conn: &Connection) {
    let Some(name) = self.cached_name(id) else {
      return;
    };
    self.sample_path(&name, conn, false);
  }

  /// Test only: overwrites what is seen of `name`'s path.
  #[doc(hidden)]
  pub fn set_seen_path(&self, name: &str, kind: Option<crate::seen::PathKind>) {
    let mut seen = self.seen.lock().expect("seen lock");
    seen.peer.entry(name.to_owned()).or_default().path = kind;
  }

  /// Registers the isolated transient blob store for direct file transfers.
  pub fn set_transfer_blobs(&self, blobs: BlobStore) {
    let _ = self.transfer_blobs.set(blobs);
  }

  /// The isolated transient transfer blob store, when configured.
  pub fn transfer_blobs(&self) -> Option<&BlobStore> {
    self.transfer_blobs.get()
  }

  /// Direct source-file registry for zero-copy transfer streaming.
  pub fn transfer_sources(&self) -> &TransferSources {
    &self.transfer_sources
  }

  /// Records `conn`'s path for `name`; with `reached`, also the reach.
  /// Returns its direct addresses.
  fn sample_path(&self, name: &str, conn: &Connection, reached: bool) -> Vec<std::net::SocketAddr> {
    let (kind, rtt, direct) = crate::seen::paths(conn);
    let changed = {
      let mut seen = self.seen.lock().expect("seen lock");
      let entry = seen.peer.entry(name.to_owned()).or_default();
      let before = (entry.path, entry.failed.is_some());
      if reached {
        entry.reached = Some(crate::seen::now_secs());
        entry.failed = None;
        entry.error = None;
      }
      if kind.is_some() {
        entry.path = kind;
      }
      entry.rtt_ms = rtt.map(|r| r.as_millis() as u64).or(entry.rtt_ms);
      if let Some(a) = direct.first() {
        entry.addr = Some(a.to_string());
      }
      before != (entry.path, !reached && before.1)
    };
    self.save_seen(changed);
    direct
  }

  /// A peer could not be reached (or its session failed).
  pub fn note_failed(&self, name: &str, why: &str) {
    {
      let mut seen = self.seen.lock().expect("seen lock");
      let entry = seen.peer.entry(name.to_owned()).or_default();
      entry.failed = Some(crate::seen::now_secs());
      entry.error = Some(why.to_owned());
    }
    self.save_seen(true);
  }

  /// A sync with a peer took `took`: it was reached, whether on a new
  /// connection (`note_reached` said so then) or on one kept since.
  pub fn note_synced(&self, name: &str, took: Duration) {
    let changed = {
      let mut seen = self.seen.lock().expect("seen lock");
      let entry = seen.peer.entry(name.to_owned()).or_default();
      entry.sync_ms = Some(took.as_millis() as u64);
      entry.reached = Some(crate::seen::now_secs());
      entry.error = None;
      entry.failed.take().is_some()
    };
    self.save_seen(changed);
  }

  /// Writes `peers-seen.toml`: at once when something changed that a
  /// reader would act on, else at most every 30 seconds.
  fn save_seen(&self, now: bool) {
    let Some(path) = self.seen_path() else {
      return;
    };
    {
      let mut saved = self.seen_saved.lock().expect("seen lock");
      if !now && saved.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
        return;
      }
      *saved = Some(Instant::now());
    }
    let seen = self.seen();
    if let Err(e) = seen.save(&path) {
      eprintln!("{}: {e}", path.display());
    }
  }

  /// A peer of the local list reached on other addresses than those it
  /// lists: the list takes the ones that work (addresses from an older
  /// network only slow the next dial).
  fn refresh_addrs(&self, id: &EndpointId, mut direct: Vec<std::net::SocketAddr>) {
    let Some(path) = &self.peers_path else {
      return;
    };
    let id = id.to_string();
    let mut peers = self.peers.lock().expect("peers lock");
    if let Ok(p) = Peers::load(path) {
      *peers = p;
    }
    let Some(peer) = peers.peers.iter_mut().find(|p| p.id == id) else {
      return;
    };
    direct.sort();
    direct.dedup();
    let mut had = peer.addrs.clone();
    had.sort();
    if had == direct {
      return;
    }
    peer.addrs = direct;
    if let Err(e) = peers.save(path) {
      eprintln!("{}: {e}", path.display());
    }
    *self.trusted.lock().expect("trusted lock") = None;
  }

  /// The home workspace's root, if this node holds it.
  pub fn home(&self) -> Option<RecordRoot> {
    self
      .roots
      .read()
      .expect("roots lock")
      .values()
      .find(|r| r.config().role == Role::Home)
      .cloned()
  }

  /// A repository held here.
  pub fn root(&self, repo: &RepoId) -> Option<RecordRoot> {
    self.roots.read().expect("roots lock").get(repo).cloned()
  }

  /// Brings the index up to date with `root` for a sync, its open turns
  /// sealed first when `seal`; files that came from `origin`, when given.
  ///
  /// The walk of the root's directories is done without the index's lock,
  /// which is taken only to seal (the turns sealed are indexed before it is
  /// let go, so a reader of a thread never sees neither its open segment
  /// nor the sealed one) and to apply what the walk found. Sealing comes
  /// before the walk, so the walk finds every step written before the call.
  ///
  /// Refreshes of one repository run one at a time, and one asked while
  /// another ran is not done again when one that began after it was asked
  /// (and sealed, if this one seals) has finished meanwhile: what that one
  /// found is all this one would. One with an `origin` always runs, for the
  /// change feed to hear where the files came from.
  pub fn refresh_root(
    &self,
    root: &RecordRoot,
    seal: bool,
    origin: Option<&str>,
  ) -> Result<stitch_store::RefreshReport> {
    let asked = Instant::now();
    let gate = self
      .refreshes
      .lock()
      .expect("refreshes lock")
      .entry(root.repo().clone())
      .or_default()
      .clone();
    let mut last = gate.lock().expect("refresh lock");
    if origin.is_none()
      && let Some((began, sealed)) = *last
      && began > asked
      && (sealed || !seal)
    {
      return Ok(Default::default());
    }
    let began = Instant::now();
    if seal {
      self.index.lock().expect("index lock").seal_open(root)?;
    }
    #[cfg(test)]
    {
      let hook = *self.scan_hook.lock().expect("hook lock");
      if let Some(hook) = hook {
        hook(self);
      }
    }
    let scanned = Index::scan(root)?;
    let report = self
      .index
      .lock()
      .expect("index lock")
      .refresh_scanned(root, &scanned, origin)?;
    *last = Some((began, seal));
    Ok(report)
  }

  /// Every repository held here.
  pub fn roots(&self) -> Vec<RecordRoot> {
    self
      .roots
      .read()
      .expect("roots lock")
      .values()
      .cloned()
      .collect()
  }

  /// Keeps the record stores of projects in `dir`.
  pub fn with_projects(mut self, dir: PathBuf) -> Self {
    self.projects_dir = Some(dir);
    self
  }

  /// Holds a record store for every project the home workspace lists
  /// (`project` records), creating the missing ones empty; how many are new.
  pub fn hold_projects(&self) -> Result<usize> {
    let Some(dir) = &self.projects_dir else {
      return Ok(0);
    };
    let mut index = self.index.lock().expect("index lock");
    if let Some(home) = self.home() {
      index.refresh(&home)?;
    }
    let repos: Vec<RepoId> = index
      .records(Some(kinds::PROJECT))?
      .into_iter()
      .filter_map(|r| r.fields.get("repo")?.as_str()?.parse().ok())
      .collect();
    let mut new = 0;
    for repo in repos {
      if self.root(&repo).is_some() {
        continue;
      }
      let d = dir.join(repo.as_str());
      let root = match RecordRoot::open(&d) {
        Ok(r) => r,
        Err(_) => RecordRoot::init(&d, repo, Role::Project)?,
      };
      index.refresh(&root)?;
      if self.add_root(root) {
        new += 1;
      }
    }
    Ok(new)
  }

  /// Holds one more repository from now on; false if it already was.
  pub fn add_root(&self, root: RecordRoot) -> bool {
    let mut roots = self.roots.write().expect("roots lock");
    if roots.contains_key(root.repo()) {
      return false;
    }
    roots.insert(root.repo().clone(), root);
    true
  }

  /// Every other node this one trusts, for dialing and naming: unpinned,
  /// the local list, then `peer` records in the home workspace that are
  /// not revoked; pinned (Peer identity v2), the frozen legacy peers still
  /// on `/1` and the nodes with access in the roster (by their route's
  /// endpoint, else their legacy one), addresses from the local list.
  ///
  /// Read afresh at most `TRUSTED_FOR` apart (every incoming connection
  /// asks), so a change another process made (a peer added to the file, a
  /// `revoke` written into the home workspace) counts within seconds.
  pub fn known_peers(&self) -> Result<Vec<Peer>> {
    let stamp = self.peers_stamp();
    if let Some((at, kept_stamp, peers)) = &*self.trusted.lock().expect("trusted lock")
      && at.elapsed() < TRUSTED_FOR
      && *kept_stamp == stamp
    {
      return Ok(peers.clone());
    }
    let v1 = self.v1_peers()?;
    let out = match self.v2() {
      None => v1,
      Some(v2) => {
        let trust = self.trust();
        let legacy = v2.legacy();
        let addrs = |id: &str| {
          v1.iter()
            .find(|p| p.id == id)
            .map(|p| p.addrs.clone())
            .unwrap_or_default()
        };
        let mut out: Vec<Peer> = legacy
          .active()
          .map(|l| Peer {
            name: l.name.clone(),
            id: l.endpoint.clone(),
            addrs: addrs(&l.endpoint),
          })
          .collect();
        if let Some(roster) = trust.as_ref().and_then(|t| t.roster.as_ref().ok()) {
          for (n, m) in &roster.access {
            if *n == v2.id.node {
              continue;
            }
            let endpoint = roster
              .routes
              .get(n)
              .map(|r| r.endpoint)
              .or(m.legacy_endpoint)
              .and_then(|e| iroh::PublicKey::from_bytes(&e).ok());
            let Some(endpoint) = endpoint else { continue };
            let id = endpoint.to_string();
            out.retain(|p| p.id != id);
            out.push(Peer {
              name: m.name.clone(),
              addrs: addrs(&id),
              id,
            });
          }
        }
        out
      }
    };
    *self.trusted.lock().expect("trusted lock") = Some((Instant::now(), stamp, out.clone()));
    Ok(out)
  }

  /// The v1 peers trusted: the local list, then `peer` records in the home
  /// workspace that are not revoked (with an endpoint: v1's). On a pinned
  /// node only the frozen legacy list counts for access; this is what it
  /// was frozen from, and what may shrink it.
  pub fn v1_peers(&self) -> Result<Vec<Peer>> {
    self.v1_peers_with(true)
  }

  /// The local list alone (`peers.toml`, read afresh), never records.
  pub fn local_peers(&self) -> Result<Vec<Peer>> {
    let mut peers = self.peers.lock().expect("peers lock");
    if let Some(path) = &self.peers_path {
      *peers = Peers::load(path)?;
    }
    Ok(peers.peers.clone())
  }

  /// `v1_peers`; `refresh`: index the home workspace first (not when the
  /// caller just did).
  pub(crate) fn v1_peers_with(&self, refresh: bool) -> Result<Vec<Peer>> {
    let mut out = {
      let mut peers = self.peers.lock().expect("peers lock");
      if let Some(path) = &self.peers_path {
        *peers = Peers::load(path)?;
      }
      peers.peers.clone()
    };
    let Some(home) = self.home() else {
      return Ok(out);
    };
    let records = {
      let mut index = self.index.lock().expect("index lock");
      if refresh {
        index.refresh(&home)?;
      }
      index.v1_peer_endpoints(home.repo())?
    };
    for (name, id) in records {
      if name != self.node.as_str() && !out.iter().any(|p| p.id == id) {
        out.push(Peer {
          name,
          id,
          addrs: Vec::new(),
        });
      }
    }
    Ok(out)
  }

  /// When `peers.toml` last changed: a peer added by a command counts at
  /// once.
  fn peers_stamp(&self) -> Option<std::time::SystemTime> {
    let path = self.peers_path.as_ref()?;
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
  }

  /// The trusted peers are read afresh at the next connection.
  pub fn forget_trusted(&self) {
    *self.trusted.lock().expect("trusted lock") = None;
    if let Some(v2) = self.v2() {
      v2.forget();
    }
  }

  /// The trusted peers read afresh (home records came: a `revoke` among
  /// them), and the kept connections of a node no longer trusted closed.
  /// Blocking: it reads the index.
  pub fn recheck_trust(&self) {
    self.forget_trusted();
    // The `/1` connections kept of a node no longer trusted on `/1`: on a
    // pinned node, any not on the legacy list still (an upgraded peer).
    let ids: std::collections::HashSet<String> = match self.v2() {
      None => match self.known_peers() {
        Ok(peers) => peers.into_iter().map(|p| p.id).collect(),
        Err(_) => return,
      },
      Some(v2) => {
        let _ = self.trust();
        v2.legacy().active().map(|p| p.endpoint.clone()).collect()
      }
    };
    for conn in self.pool.lock().expect("pool lock").untrusted(&ids) {
      conn.close(1u32.into(), b"not one of this user's nodes");
    }
    // `/2`: a node no longer admitted with the bundle it authenticated
    // with loses its connections (all of them when the roster overflowed).
    // Judged on what each carried in its authentication, as then.
    if self.v2().is_some() {
      let held = self.pool.lock().expect("pool lock").authenticated();
      let gone = held
        .into_iter()
        .filter(|(_, node, key, carried)| !self.still_admitted(*node, *key, carried))
        .map(|(k, ..)| k)
        .collect();
      for conn in self.pool.lock().expect("pool lock").take(gone) {
        conn.close(1u32.into(), b"not admitted");
      }
      let transfer_held = self
        .pool
        .lock()
        .expect("pool lock")
        .authenticated_transfers();
      let gone_transfers: Vec<_> = transfer_held
        .into_iter()
        .filter(|(_, node, key, carried)| !self.still_admitted(*node, *key, carried))
        .map(|(id, ..)| id)
        .collect();
      for conn in self
        .pool
        .lock()
        .expect("pool lock")
        .take_transfers_by_id(&gone_transfers)
      {
        conn.close(1u32.into(), b"not admitted");
      }
    }
    // The service tunnels accepted (`svc`), likewise.
    crate::svc::close_unadmitted(self);
  }

  /// Whether `node` still has access with the bundle `key` it
  /// authenticated with, judged with what it carried then. Blocking.
  pub(crate) fn still_admitted(&self, node: NodeId, key: KeyId, carried: &[Signed]) -> bool {
    let Some(trust) = self.trust() else {
      return false;
    };
    let roster = match (&trust.roster, carried.is_empty()) {
      (Err(_), _) => return false,
      (Ok(r), true) => Some(r.clone()),
      (Ok(_), false) => self.handshake_roster(&trust, carried).ok().map(|(r, _)| r),
    };
    roster
      .and_then(|r| r.access.get(&node).map(|m| m.key == key))
      .unwrap_or(false)
  }

  /// The name of a trusted node, from what is kept only.
  pub(crate) fn cached_name(&self, id: &EndpointId) -> Option<String> {
    let id = id.to_string();
    if let Some((_, _, peers)) = &*self.trusted.lock().expect("trusted lock")
      && let Some(p) = peers.iter().find(|p| p.id == id)
    {
      return Some(p.name.clone());
    }
    let peers = self.peers.lock().expect("peers lock");
    peers
      .peers
      .iter()
      .find(|p| p.id == id)
      .map(|p| p.name.clone())
  }

  /// The name of a node `/1` (`stitch/node/1`, `stitch/screen/1`) may
  /// serve, if `id` is one. Unpinned: a trusted node. Pinned: only a peer
  /// of the frozen legacy list not upgraded (design §7): an upgraded
  /// node's endpoints, its legacy one and its routes', are refused for
  /// good, across restarts.
  ///
  /// One not among the peers kept is looked for afresh: a node admitted a
  /// moment ago (its `peer` record just synced) is let in at once.
  pub fn allows(&self, id: &EndpointId) -> Option<String> {
    if let Some(v2) = self.v2() {
      // The roster first: a node upgraded a moment ago is marked now.
      let _ = self.trust();
      return v2.legacy().allows_v1(&id.to_string()).map(str::to_owned);
    }
    let id = id.to_string();
    let find = |peers: Vec<Peer>| peers.into_iter().find(|p| p.id == id).map(|p| p.name);
    if let Some(name) = find(self.known_peers().ok()?) {
      return Some(name);
    }
    *self.trusted.lock().expect("trusted lock") = None;
    find(self.known_peers().ok()?)
  }

  /// A trusted node by name or endpoint ID.
  pub fn find_peer(&self, name_or_id: &str) -> Result<Option<Peer>> {
    Ok(
      self
        .known_peers()?
        .into_iter()
        .find(|p| p.name == name_or_id || p.id == name_or_id),
    )
  }

  /// Adds peers to the local list and saves it.
  pub fn remember(&self, new: impl IntoIterator<Item = Peer>) -> Result<()> {
    let mut peers = self.peers.lock().expect("peers lock");
    for p in new {
      peers.add(p)?;
    }
    *self.trusted.lock().expect("trusted lock") = None;
    if let Some(path) = &self.peers_path {
      peers.save(path)?;
    }
    Ok(())
  }

  /// Writes a `peer` record for a node into the home workspace, unless one
  /// for that endpoint exists; returns false without a home workspace.
  pub(crate) fn admit(&self, name: &str, id: &EndpointId) -> Result<bool> {
    let Some(home) = self.home() else {
      return Ok(false);
    };
    let mut index = self.index.lock().expect("index lock");
    index.refresh(&home)?;
    let id = id.to_string();
    let exists = index
      .peer_records()?
      .iter()
      .any(|r| r.fields.get("endpoint").and_then(|v| v.as_str()) == Some(id.as_str()));
    if !exists {
      let draft =
        stitch_records::Draft::new(kinds::PEER, stitch_records::Author::node(self.node.clone()))?
          .field("name", name)?
          .field("endpoint", id.as_str())?;
      home.publish(&self.node, draft)?;
      index.refresh(&home)?;
      *self.trusted.lock().expect("trusted lock") = None;
    }
    Ok(true)
  }

  /// Who answers peers' questions; only the first one set counts.
  pub fn set_answerer(&self, answerer: Answerer) {
    let _ = self.answerer.set(answerer);
  }

  /// Who serves live screen streams (`stitch/screen/1`); only the first set counts.
  pub fn set_screen_handler(&self, handler: ScreenHandler) {
    let _ = self.screen_handler.set(handler);
  }

  /// Who serves app service tunnels (`stitch/svc/1`, `/2`); only the
  /// first set counts.
  pub fn set_svc_handler(&self, handler: crate::svc::SvcHandler) {
    let _ = self.svc.handler.set(handler);
  }

  pub(crate) fn emit(&self, event: Event) {
    if let Some(observe) = &self.observer {
      observe(&event);
    }
  }
}

#[derive(Clone, Debug, Default)]
pub struct SessionReport {
  pub repo: String,
  /// The protocol version the session spoke.
  pub version: u32,
  pub rounds: usize,
  /// Paths written here.
  pub received: Vec<String>,
  /// Files sent to the peer.
  pub sent: usize,
  /// Paths held on both sides with different content.
  pub conflicts: Vec<String>,
  /// Files from the peer that failed verification, with why.
  pub rejected: Vec<(String, String)>,
  pub blobs_received: usize,
  pub blobs_sent: usize,
  /// Blobs this node wanted that the peer did not hold either.
  pub blobs_unavailable: usize,
  /// From the connection (or the first frame, served) to the end.
  pub elapsed: Duration,
}

/// Binds the node's endpoint, with the hybrid post-quantum key exchange
/// offered first (`pq::crypto_provider`, design §2.6).
pub async fn bind(key: SecretKey, discovery: Discovery, port: Option<u16>) -> Result<Endpoint> {
  bind_with(key, discovery, port, crate::pq::shared_crypto_provider()).await
}

/// [`bind`] with a given crypto provider (tests use it to watch which
/// group is negotiated).
pub(crate) async fn bind_with(
  key: SecretKey,
  discovery: Discovery,
  port: Option<u16>,
  crypto: std::sync::Arc<rustls::crypto::CryptoProvider>,
) -> Result<Endpoint> {
  let mut builder = match discovery {
    Discovery::N0 => Endpoint::builder(presets::N0),
    Discovery::Local => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
  };
  // After the preset, which sets rustls' plain ring provider.
  builder = builder.crypto_provider(crypto).secret_key(key).alpns(vec![
    ALPN.to_vec(),
    TRANSFER_ALPN.to_vec(),
    PAIR_ALPN.to_vec(),
    SCREEN_ALPN.to_vec(),
    crate::auth::NODE_ALPN_2.to_vec(),
    crate::auth::TRANSFER_ALPN_2.to_vec(),
    crate::auth::SCREEN_ALPN_2.to_vec(),
    crate::pair2::PAIR_ALPN_2.to_vec(),
    crate::migrate::MIGRATE_ALPN.to_vec(),
    crate::svc::SVC_ALPN.to_vec(),
    crate::svc::SVC_ALPN_2.to_vec(),
  ]);
  if let Some(port) = port {
    builder = builder
      .bind_addr(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
      .map_err(Error::net)?;
  }
  builder.bind().await.map_err(Error::net)
}

#[cfg(test)]
mod refresh_tests {
  use super::*;
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
  use stitch_records::{Author, Draft};

  fn state(dir: &std::path::Path) -> (NodeState, RecordRoot) {
    let root = RecordRoot::init(&dir.join("home"), "home".parse().unwrap(), Role::Home).unwrap();
    let state = NodeState::new(
      "beast".parse().unwrap(),
      BTreeMap::from([(root.repo().clone(), root.clone())]),
      Index::open_in_memory().unwrap(),
      BlobStore::open(&dir.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    );
    (state, root)
  }

  fn publish(root: &RecordRoot, text: &str) {
    let node: NodeName = "beast".parse().unwrap();
    root
      .publish(
        &node,
        Draft::new("note", Author::user(node.clone()))
          .unwrap()
          .body(text),
      )
      .unwrap();
  }

  static SCANS: AtomicUsize = AtomicUsize::new(0);
  static LOCK_FREE: AtomicBool = AtomicBool::new(true);
  static HOLD: Mutex<()> = Mutex::new(());

  /// The root is walked without the index's lock; refreshes asked while
  /// one runs are done once more, not once each; turns are sealed first.
  #[test]
  fn refreshes_walk_without_the_index_lock_and_coalesce() {
    let dir = tempfile::tempdir().unwrap();
    let (state, root) = state(dir.path());
    let state = Arc::new(state);
    publish(&root, "a");
    *state.scan_hook.lock().unwrap() = Some(|s: &NodeState| {
      SCANS.fetch_add(1, Ordering::SeqCst);
      if s.index.try_lock().is_err() {
        LOCK_FREE.store(false, Ordering::SeqCst);
      }
      drop(HOLD.lock().unwrap());
    });
    let held = HOLD.lock().unwrap();
    let first = {
      let (st, r) = (state.clone(), root.clone());
      std::thread::spawn(move || st.refresh_root(&r, false, None).unwrap())
    };
    while SCANS.load(Ordering::SeqCst) == 0 {
      std::thread::sleep(Duration::from_millis(5));
    }
    // The walk is paused: the index answers meanwhile.
    assert!(state.index.try_lock().is_ok());
    publish(&root, "b");
    let more: Vec<_> = (0..3)
      .map(|_| {
        let (st, r) = (state.clone(), root.clone());
        std::thread::spawn(move || st.refresh_root(&r, false, None).unwrap())
      })
      .collect();
    std::thread::sleep(Duration::from_millis(200));
    drop(held);
    first.join().unwrap();
    for t in more {
      t.join().unwrap();
    }
    assert!(LOCK_FREE.load(Ordering::SeqCst));
    // The first, then one for the three asked while it ran.
    assert_eq!(SCANS.load(Ordering::SeqCst), 2);
    assert_eq!(
      state
        .index
        .lock()
        .unwrap()
        .items(root.repo())
        .unwrap()
        .len(),
      2
    );
    *state.scan_hook.lock().unwrap() = None;

    // An open turn is sealed and indexed before the walk.
    let node: NodeName = "beast".parse().unwrap();
    let thread = stitch_records::RecordId::random(jiff::Timestamp::now(), &node);
    root.append_step(&node, &thread, None, Vec::new()).unwrap();
    state.refresh_root(&root, true, None).unwrap();
    assert!(root.open_segment(&thread).unwrap().is_none());
    let index = state.index.lock().unwrap();
    assert_eq!(index.thread_segments(&thread).unwrap().len(), 1);
    assert_eq!(index.items(root.repo()).unwrap().len(), 3);
  }

  /// A registered source is served only while it is the file that was
  /// registered: a link, or another file, put at its path since is not.
  #[cfg(unix)]
  #[test]
  fn a_source_replaced_since_it_was_registered_is_not_served() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let (file, key) = (dir.path().join("a.bin"), dir.path().join("node.key"));
    std::fs::write(&file, "payload").unwrap();
    std::fs::write(&key, "KEY-SECRET").unwrap();
    let sources = TransferSources::default();
    let hash = [7u8; 32];
    sources.register(std::collections::HashMap::from([(hash, file.clone())]));
    let mut text = String::new();
    let (_, mut f) = sources.open(&hash).expect("served as registered");
    f.read_to_string(&mut text).unwrap();
    assert_eq!(text, "payload");
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&key, &file).unwrap();
    assert!(sources.open(&hash).is_none(), "a link in its place");
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, "another file").unwrap();
    assert!(sources.open(&hash).is_none(), "another file in its place");
  }

  /// A source replaced between its hashing and its registration is not
  /// served either: it is registered as the file that was hashed (the
  /// open descriptor's), not as what its path names by then.
  #[cfg(unix)]
  #[test]
  fn a_source_replaced_before_it_was_registered_is_not_served() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let (file, key) = (dir.path().join("a.bin"), dir.path().join("node.key"));
    std::fs::write(&file, "payload").unwrap();
    std::fs::write(&key, "KEY-SECRET").unwrap();
    let hash = [7u8; 32];
    // Hashed: the descriptor says which file it was.
    let hashed = std::fs::File::open(&file).unwrap();
    let was = file_identity(&hashed);
    assert!(was.is_some());
    // Replaced by another name of the key (a hard link is a regular file).
    std::fs::remove_file(&file).unwrap();
    std::fs::hard_link(&key, &file).unwrap();
    let sources = TransferSources::default();
    sources.register_hashed(std::collections::HashMap::from([(
      hash,
      (file.clone(), was),
    )]));
    assert!(sources.open(&hash).is_none(), "the key in its place");
    // By its path alone it would have been taken for the source.
    let by_path = TransferSources::default();
    by_path.register(std::collections::HashMap::from([(hash, file.clone())]));
    let mut text = String::new();
    let (_, mut f) = by_path.open(&hash).expect("what the path names");
    f.read_to_string(&mut text).unwrap();
    assert_eq!(text, "KEY-SECRET");
    drop(hashed);
  }
}
