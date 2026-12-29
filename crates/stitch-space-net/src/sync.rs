//! `stitch/space/1` bidirectional sync session and pre-removal `Tips` sweep
//! (docs/spaces/identity-protocol-memory.md §1.5, §3.3; review-net.md Findings 1, 4, 10, 13).
//!
//! Order on every pull pass:
//! 1. Trust statements first (XOR fingerprint fast-path, else paged hash diff
//!    and paged statement transfer ordered Authority/Batch -> Removal/Departure
//!    -> Admission -> Delegation -> Route/unknown; Finding 4).
//! 2. Paged log tips (checkpoints).
//! 3. Reverse headers from newest checkpoint back along `prev` (zero
//!    unauthenticated buffering).
//! 4. Payloads planned by `Store::plan(&allowance)` (backlog newest-first,
//!    new entries within daily per-member limits; withdrawn/erased skipped).
//! 5. Space-scoped resumable blobs (`GetSpaceBlobAt`, streamed via
//!    `Store::open_blob` without reading whole files into RAM; Finding 13).
//! 6. `SyncFrame::Flip` flips roles on the same stream so the responder pulls
//!    from the dialer too (two-way sync over one connection; Finding 1).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use stitch_sig::Hash;
use stitch_space::statement::Kind;
use stitch_space::{Allowance, Checkpoint, LogId, MemberId, Pins, RecordHash, Signed, SpaceId};

use crate::auth::{PeerAuth, authorized_device};
use crate::wire::{
  BLOB_CHUNK, MAX_CHECKPOINTS_PER_PAGE, MAX_HASHES_PER_PAGE, MAX_HEADERS_BATCH, MAX_PAYLOADS_BATCH,
  MAX_SYNC_FRAME, SyncFrame, paginate_statements, read_frame, statements_fingerprint, write_frame,
};
use crate::{Error, Result, SpaceManager};

/// Default daily unasked new-payload allowance per member (32 MiB/day,
/// store §1.3).
pub const DEFAULT_NEW_BYTES_PER_DAY: u64 = 32 << 20;
const MAX_ACCRUAL_DAYS: u64 = 60;
const MAX_SYNC_PAGES: usize = 2048;

/// Returns a standard daily `Allowance` (`32 MiB` new bytes per member).
pub fn default_allowance() -> Allowance {
  Allowance {
    new_bytes: DEFAULT_NEW_BYTES_PER_DAY,
    per_member: Default::default(),
  }
}

/// Stateful per-member daily new-payload allowance tracker (Finding 10).
/// Accrues `daily_bytes` per 24h while away (up to 60 days), and deducts
/// bytes as new (non-backlog) payloads arrive across sync sessions.
#[derive(Clone, Debug)]
pub struct DailyAllowance {
  daily_bytes: u64,
  per_member: BTreeMap<MemberId, (Instant, u64)>,
}

impl Default for DailyAllowance {
  fn default() -> Self {
    Self::new(DEFAULT_NEW_BYTES_PER_DAY)
  }
}

impl DailyAllowance {
  pub fn new(daily_bytes: u64) -> Self {
    Self {
      daily_bytes,
      per_member: BTreeMap::new(),
    }
  }

  fn accrued(&self, since: Instant, left: u64, now: Instant) -> u64 {
    let secs = now.saturating_duration_since(since).as_secs();
    let cap = self.daily_bytes.saturating_mul(MAX_ACCRUAL_DAYS);
    let added = ((secs as u128 * self.daily_bytes as u128) / 86_400) as u64;
    left.saturating_add(added).min(cap)
  }

  pub fn snapshot(&self) -> Allowance {
    let now = Instant::now();
    let per_member = self
      .per_member
      .iter()
      .map(|(m, (since, left))| (*m, self.accrued(*since, *left, now)))
      .collect();
    Allowance {
      new_bytes: self.daily_bytes,
      per_member,
    }
  }

  pub fn spend(&mut self, member: MemberId, bytes: u64) {
    let now = Instant::now();
    let cur = match self.per_member.get(&member) {
      Some((since, left)) => self.accrued(*since, *left, now),
      None => self.daily_bytes,
    };
    self
      .per_member
      .insert(member, (now, cur.saturating_sub(bytes)));
  }

  /// Advance the internal clock for testing accrual.
  pub fn rewind_for_test(&mut self, member: MemberId, delta: Duration) {
    if let Some((since, _)) = self.per_member.get_mut(&member)
      && let Some(earlier) = since.checked_sub(delta)
    {
      *since = earlier;
    }
  }
}

/// Summary of what a single sync pass transferred.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
  pub statements_in: usize,
  pub checkpoints_in: usize,
  pub headers_in: usize,
  pub payloads_in: usize,
  pub blobs_in: usize,
  pub missing_payloads: Vec<RecordHash>,
}

/// Priority ordering for trust statements (Finding 4): roster entries and
/// removals always ship before delegations and routes so removals converge
/// even under flood.
fn statement_priority(s: &Signed) -> u8 {
  match s.kind() {
    Some(Kind::Authority | Kind::Batch) => 0,
    Some(Kind::Removal | Kind::Departure) => 1,
    Some(Kind::Admission) => 2,
    Some(Kind::Delegation | Kind::DeviceRevocation) => 3,
    Some(Kind::Route) => 4,
    None => 5,
  }
}

fn sort_statements_by_priority(stmts: &mut [Signed]) {
  stmts.sort_by_key(|s| (statement_priority(s), s.hash()));
}

async fn send_hashes_paged(send: &mut SendStream, hashes: Vec<Hash>, want: bool) -> Result<()> {
  if hashes.is_empty() {
    let frame = if want {
      SyncFrame::TrustWantPage {
        hashes: Vec::new(),
        more: false,
      }
    } else {
      SyncFrame::TrustHashesPage {
        hashes: Vec::new(),
        more: false,
      }
    };
    return write_frame(send, &frame, MAX_SYNC_FRAME).await;
  }
  let chunks: Vec<&[Hash]> = hashes.chunks(MAX_HASHES_PER_PAGE).collect();
  let last = chunks.len().saturating_sub(1);
  for (i, c) in chunks.into_iter().enumerate() {
    let frame = if want {
      SyncFrame::TrustWantPage {
        hashes: c.to_vec(),
        more: i < last,
      }
    } else {
      SyncFrame::TrustHashesPage {
        hashes: c.to_vec(),
        more: i < last,
      }
    };
    write_frame(send, &frame, MAX_SYNC_FRAME).await?;
  }
  Ok(())
}

async fn read_hashes_paged(recv: &mut RecvStream, expect_want: bool) -> Result<Vec<Hash>> {
  let mut out = Vec::new();
  for _ in 0..MAX_SYNC_PAGES {
    let frame: SyncFrame = read_frame(recv, MAX_SYNC_FRAME).await?;
    match (expect_want, frame) {
      (false, SyncFrame::TrustHashesPage { hashes, more })
      | (true, SyncFrame::TrustWantPage { hashes, more }) => {
        out.extend(hashes);
        if !more {
          return Ok(out);
        }
      }
      _ => return Err(Error::Protocol("unexpected trust hash page frame".into())),
    }
  }
  Err(Error::Protocol("too many trust hash pages".into()))
}

async fn send_statements_paged(send: &mut SendStream, mut stmts: Vec<Signed>) -> Result<()> {
  sort_statements_by_priority(&mut stmts);
  let pages = paginate_statements(stmts);
  let last = pages.len().saturating_sub(1);
  for (i, page) in pages.into_iter().enumerate() {
    write_frame(
      send,
      &SyncFrame::TrustStatementsPage {
        statements: page,
        more: i < last,
      },
      MAX_SYNC_FRAME,
    )
    .await?;
  }
  Ok(())
}

async fn read_statements_paged(recv: &mut RecvStream) -> Result<Vec<Signed>> {
  let mut out = Vec::new();
  for _ in 0..MAX_SYNC_PAGES {
    let SyncFrame::TrustStatementsPage { statements, more } =
      read_frame(recv, MAX_SYNC_FRAME).await?
    else {
      return Err(Error::Protocol("expected TrustStatementsPage".into()));
    };
    out.extend(statements);
    if !more {
      return Ok(out);
    }
  }
  Err(Error::Protocol("too many trust statement pages".into()))
}

async fn send_checkpoints_paged(send: &mut SendStream, checkpoints: Vec<Checkpoint>) -> Result<()> {
  if checkpoints.is_empty() {
    return write_frame(
      send,
      &SyncFrame::LogSummaryPage {
        checkpoints: Vec::new(),
        more: false,
      },
      MAX_SYNC_FRAME,
    )
    .await;
  }
  let chunks: Vec<&[Checkpoint]> = checkpoints.chunks(MAX_CHECKPOINTS_PER_PAGE).collect();
  let last = chunks.len().saturating_sub(1);
  for (i, c) in chunks.into_iter().enumerate() {
    write_frame(
      send,
      &SyncFrame::LogSummaryPage {
        checkpoints: c.to_vec(),
        more: i < last,
      },
      MAX_SYNC_FRAME,
    )
    .await?;
  }
  Ok(())
}

async fn read_checkpoints_paged(recv: &mut RecvStream) -> Result<Vec<Checkpoint>> {
  let mut out = Vec::new();
  for _ in 0..MAX_SYNC_PAGES {
    let SyncFrame::LogSummaryPage { checkpoints, more } = read_frame(recv, MAX_SYNC_FRAME).await?
    else {
      return Err(Error::Protocol("expected LogSummaryPage".into()));
    };
    out.extend(checkpoints);
    if !more {
      return Ok(out);
    }
  }
  Err(Error::Protocol("too many checkpoint pages".into()))
}

/// Responder loop for one sync stream on an authenticated `stitch/space/1`
/// connection. Re-checks peer authorization before serving each frame.
/// If the initiator sends `SyncFrame::Flip` (and `allow_flip` is true), the
/// responder flips roles and pulls from the initiator on the same stream
/// (Finding 1).
pub async fn serve_sync_stream(
  manager: &SpaceManager,
  peer: &PeerAuth,
  send: &mut SendStream,
  recv: &mut RecvStream,
  allow_flip: bool,
) -> Result<()> {
  let space = peer.space;
  loop {
    let req: SyncFrame = match read_frame(recv, MAX_SYNC_FRAME).await {
      Ok(f) => f,
      Err(_) => return Ok(()),
    };

    // Re-check authorization on every request so a freshly ingested removal
    // or device revocation stops serving immediately.
    let entry = manager.space_entry(&space)?;
    {
      let g = entry.lock().expect("lock");
      if authorized_device(g.store.roster(), &peer.member, &peer.log, &peer.device_key).is_none() {
        return Err(Error::Refused("peer no longer authorized".into()));
      }
    }

    match req {
      SyncFrame::TrustSummary { fp, count } => {
        let matched = {
          let g = entry.lock().expect("lock");
          let hashes: Vec<Hash> = g.store.statements().iter().map(|s| s.hash()).collect();
          statements_fingerprint(&hashes) == fp && hashes.len() as u32 == count
        };
        if matched {
          write_frame(send, &SyncFrame::TrustMatch, MAX_SYNC_FRAME).await?;
        } else {
          let local_hashes: Vec<Hash> = {
            let g = entry.lock().expect("lock");
            g.store.statements().iter().map(|s| s.hash()).collect()
          };
          send_hashes_paged(send, local_hashes, false).await?;
        }
      }
      SyncFrame::TrustHashesPage { hashes, more } => {
        let mut peer_hashes = hashes;
        if more {
          peer_hashes.extend(read_hashes_paged(recv, false).await?);
        }
        let (want, to_send) = {
          let g = entry.lock().expect("lock");
          let peer_set: BTreeSet<Hash> = peer_hashes.into_iter().collect();
          let mut local_by_hash: HashMap<Hash, Vec<Signed>> = HashMap::new();
          for s in g.store.statements() {
            local_by_hash.entry(s.hash()).or_default().push(s);
          }
          let mut to_send = Vec::new();
          for (h, list) in &local_by_hash {
            if !peer_set.contains(h) {
              to_send.extend(list.iter().cloned());
            }
          }
          let want: Vec<Hash> = peer_set
            .into_iter()
            .filter(|h| !local_by_hash.contains_key(h))
            .collect();
          (want, to_send)
        };
        send_hashes_paged(send, want, true).await?;
        send_statements_paged(send, to_send).await?;
      }
      SyncFrame::TrustStatementsPage { statements, more } => {
        let mut all = statements;
        if more {
          all.extend(read_statements_paged(recv).await?);
        }
        if !all.is_empty() {
          let mut g = entry.lock().expect("lock");
          let _ = g.store.ingest_statements(&all);
        }
        manager.enforce_cutoffs(&space);
        write_frame(send, &SyncFrame::TrustMatch, MAX_SYNC_FRAME).await?;
      }
      SyncFrame::LogSummaryPage { checkpoints, more } => {
        let mut peer_cps = checkpoints;
        if more {
          peer_cps.extend(read_checkpoints_paged(recv).await?);
        }
        let local_checkpoints = {
          let mut g = entry.lock().expect("lock");
          for c in &peer_cps {
            let _ = g.store.ingest_checkpoint(c);
          }
          g.store.checkpoints()
        };
        send_checkpoints_paged(send, local_checkpoints).await?;
      }
      SyncFrame::GetHeaders {
        member,
        log,
        from,
        limit,
      } => {
        let headers = {
          let g = entry.lock().expect("lock");
          g.store
            .headers_from(member, log, from, limit.min(MAX_HEADERS_BATCH) as usize)
        };
        write_frame(send, &SyncFrame::Headers(headers), MAX_SYNC_FRAME).await?;
      }
      SyncFrame::GetPayloads(hashes) => {
        let payloads = {
          let g = entry.lock().expect("lock");
          hashes
            .into_iter()
            .take(MAX_PAYLOADS_BATCH)
            .map(|h| {
              let p = g.store.payload_for_peer(&h).ok().flatten();
              (h, p)
            })
            .collect()
        };
        write_frame(send, &SyncFrame::Payloads(payloads), MAX_SYNC_FRAME).await?;
      }
      SyncFrame::GetSpaceBlobAt { hash, offset } => {
        // Streaming read via `Store::open_blob` (Finding 13): strictly serves
        // from `<data>/spaces/<space>/blobs/` without reading whole files per chunk.
        let resp = {
          let g = entry.lock().expect("lock");
          match g.store.open_blob(&hash).ok().flatten() {
            Some((mut file, total)) => {
              let start = offset.min(total);
              let mut chunk = Vec::new();
              if file.seek(SeekFrom::Start(start)).is_ok() {
                let _ = file.take(BLOB_CHUNK as u64).read_to_end(&mut chunk);
              }
              SyncFrame::SpaceBlob {
                hash,
                total: Some(total),
                chunk,
              }
            }
            None => SyncFrame::SpaceBlob {
              hash,
              total: None,
              chunk: Vec::new(),
            },
          }
        };
        write_frame(send, &resp, MAX_SYNC_FRAME).await?;
      }
      SyncFrame::Tips { member } => {
        let tips = {
          let g = entry.lock().expect("lock");
          g.store
            .checkpoints()
            .into_iter()
            .filter(|c| c.member == member)
            .collect()
        };
        write_frame(send, &SyncFrame::MemberTips(tips), MAX_SYNC_FRAME).await?;
      }
      SyncFrame::Flip if allow_flip => {
        // Finding 1: now responder pulls from the dialer over this same stream.
        let allowance = manager.responder_allowance(&space);
        let _ = pull_from_peer(send, recv, manager, space, &allowance).await?;
        write_frame(send, &SyncFrame::Done, MAX_SYNC_FRAME).await?;
        let _ = send.finish();
        return Ok(());
      }
      SyncFrame::Done => {
        let _ = send.finish();
        return Ok(());
      }
      _ => {
        return Err(Error::Protocol("unexpected sync request frame".into()));
      }
    }
  }
}

/// One directional pull pass over `(send, recv)` from the remote peer into
/// our local `Store`.
async fn pull_from_peer(
  send: &mut SendStream,
  recv: &mut RecvStream,
  manager: &SpaceManager,
  space: SpaceId,
  allowance: &Allowance,
) -> Result<SyncReport> {
  let mut report = SyncReport::default();
  let entry = manager.space_entry(&space)?;

  // ---- 1. Trust plane (first, paged, removals/authorities first) ----------
  let (local_hashes, local_fp) = {
    let g = entry.lock().expect("lock");
    let hashes: Vec<Hash> = g.store.statements().iter().map(|s| s.hash()).collect();
    let fp = statements_fingerprint(&hashes);
    (hashes, fp)
  };
  write_frame(
    send,
    &SyncFrame::TrustSummary {
      fp: local_fp,
      count: local_hashes.len() as u32,
    },
    MAX_SYNC_FRAME,
  )
  .await?;

  match read_frame::<SyncFrame>(recv, MAX_SYNC_FRAME).await? {
    SyncFrame::TrustMatch => {}
    SyncFrame::TrustHashesPage { more, .. } => {
      if more {
        let _ = read_hashes_paged(recv, false).await?;
      }
      send_hashes_paged(send, local_hashes, false).await?;
      let want = read_hashes_paged(recv, true).await?;
      let incoming = read_statements_paged(recv).await?;
      if !incoming.is_empty() {
        let mut g = entry.lock().expect("lock");
        let ing = g
          .store
          .ingest_statements(&incoming)
          .map_err(|e| Error::Store(e.to_string()))?;
        report.statements_in += ing.kept;
      }
      manager.enforce_cutoffs(&space);
      if !want.is_empty() {
        let to_send: Vec<Signed> = {
          let g = entry.lock().expect("lock");
          let want_set: BTreeSet<Hash> = want.into_iter().collect();
          g.store
            .statements()
            .into_iter()
            .filter(|s| want_set.contains(&s.hash()))
            .collect()
        };
        send_statements_paged(send, to_send).await?;
        let _ack: SyncFrame = read_frame(recv, MAX_SYNC_FRAME).await?;
      }
    }
    _ => {
      return Err(Error::Protocol(
        "expected TrustMatch or TrustHashesPage".into(),
      ));
    }
  }

  // ---- 2. Log tips (paged checkpoints) ------------------------------------
  let local_checkpoints = {
    let g = entry.lock().expect("lock");
    g.store.checkpoints()
  };
  send_checkpoints_paged(send, local_checkpoints).await?;
  let peer_checkpoints = read_checkpoints_paged(recv).await?;
  {
    let mut g = entry.lock().expect("lock");
    for c in &peer_checkpoints {
      if g.store.ingest_checkpoint(c).unwrap_or(false) {
        report.checkpoints_in += 1;
      }
    }
  }

  // ---- 3. Reverse headers (newest-to-oldest, zero unauthenticated buffer) -
  let mut tried_headers: HashSet<(MemberId, LogId, RecordHash)> = HashSet::new();
  loop {
    let wanted: Vec<(MemberId, LogId, RecordHash)> = {
      let g = entry.lock().expect("lock");
      g.store
        .wanted_headers()
        .into_iter()
        .filter(|w| !tried_headers.contains(w))
        .collect()
    };
    if wanted.is_empty() {
      break;
    }
    let mut progressed = false;
    for (member, log, from) in wanted {
      tried_headers.insert((member, log, from));
      write_frame(
        send,
        &SyncFrame::GetHeaders {
          member,
          log,
          from,
          limit: MAX_HEADERS_BATCH,
        },
        MAX_SYNC_FRAME,
      )
      .await?;
      let SyncFrame::Headers(batch) = read_frame(recv, MAX_SYNC_FRAME).await? else {
        return Err(Error::Protocol("expected Headers".into()));
      };
      if batch.is_empty() {
        continue;
      }
      let mut g = entry.lock().expect("lock");
      match g.store.ingest_headers(member, log, &batch) {
        Ok(n) if n > 0 => {
          report.headers_in += n;
          progressed = true;
        }
        Ok(_) | Err(_) => {}
      }
    }
    if !progressed {
      break;
    }
  }

  // ---- 4. Payloads (planned by Store::plan: backlog first, then new) ------
  let plan = {
    let g = entry.lock().expect("lock");
    g.store.plan(allowance)
  };
  // What is new counts against its author's day; the backlog does not.
  let news: HashMap<RecordHash, (MemberId, u64)> = plan
    .payloads
    .iter()
    .filter(|f| !f.backlog)
    .map(|f| (f.record, (f.member, f.len as u64)))
    .collect();
  for chunk in plan.payloads.chunks(MAX_PAYLOADS_BATCH) {
    let ids: Vec<RecordHash> = chunk.iter().map(|f| f.record).collect();
    write_frame(send, &SyncFrame::GetPayloads(ids), MAX_SYNC_FRAME).await?;
    let SyncFrame::Payloads(items) = read_frame(recv, MAX_SYNC_FRAME).await? else {
      return Err(Error::Protocol("expected Payloads".into()));
    };
    let mut g = entry.lock().expect("lock");
    for (record, payload) in items {
      match payload {
        Some(p) => {
          if g.store.ingest_payload(record, &p).unwrap_or(false) {
            report.payloads_in += 1;
            if let Some((author, len)) = news.get(&record) {
              manager.spend(&space, *author, *len);
            }
          }
        }
        None => {
          report.missing_payloads.push(record);
        }
      }
    }
  }

  // ---- 5. Space-scoped blobs (resumable chunks, unasked cap enforced) -----
  let wanted_blobs = {
    let g = entry.lock().expect("lock");
    g.store.wanted_blobs(false).unwrap_or_default()
  };
  for (hash, expected_len) in wanted_blobs {
    if let Some(bytes) = fetch_space_blob(send, recv, hash, expected_len).await? {
      let mut g = entry.lock().expect("lock");
      if g.store.ingest_blob(&bytes, false).unwrap_or(false) {
        report.blobs_in += 1;
      }
    }
  }

  Ok(report)
}

/// Initiator side: runs a **two-way** sync pass with an authenticated peer
/// over `conn` (Finding 1). First pulls missing data from the responder, then
/// flips roles on the same stream so the responder pulls anything the dialer
/// wrote (critical for phones, NAT-bound laptops, and always-on replicas).
pub async fn sync_with_peer(
  conn: &Connection,
  peer: &PeerAuth,
  manager: &SpaceManager,
  space: SpaceId,
  allowance: &Allowance,
) -> Result<SyncReport> {
  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open sync stream: {e}")))?;

  let report = pull_from_peer(&mut send, &mut recv, manager, space, allowance).await?;
  write_frame(&mut send, &SyncFrame::Flip, MAX_SYNC_FRAME).await?;
  // Now serve the responder's pull pass on the exact same stream until `Done`.
  serve_sync_stream(manager, peer, &mut send, &mut recv, false).await?;
  Ok(report)
}

/// Fetches a single space blob via resumable `GetSpaceBlobAt` chunks. Returns
/// `Ok(None)` if the peer does not hold the blob in this space's blob store.
pub async fn fetch_space_blob(
  send: &mut SendStream,
  recv: &mut RecvStream,
  hash: [u8; 32],
  max_bytes: u64,
) -> Result<Option<Vec<u8>>> {
  let mut buf = Vec::new();
  let mut offset = 0u64;
  loop {
    write_frame(
      send,
      &SyncFrame::GetSpaceBlobAt { hash, offset },
      MAX_SYNC_FRAME,
    )
    .await?;
    let SyncFrame::SpaceBlob {
      hash: got_hash,
      total,
      chunk,
    } = read_frame(recv, MAX_SYNC_FRAME).await?
    else {
      return Err(Error::Protocol("expected SpaceBlob".into()));
    };
    if got_hash != hash {
      return Err(Error::Protocol("SpaceBlob hash mismatch".into()));
    }
    let Some(total_len) = total else {
      return Ok(None);
    };
    if total_len > max_bytes {
      return Err(Error::Refused("blob exceeds expected size".into()));
    }
    if chunk.is_empty() {
      if offset == total_len {
        break;
      }
      return Err(Error::Protocol("truncated SpaceBlob".into()));
    }
    if offset + chunk.len() as u64 > total_len {
      return Err(Error::Protocol("SpaceBlob overflow".into()));
    }
    buf.extend_from_slice(&chunk);
    offset += chunk.len() as u64;
    if offset >= total_len {
      break;
    }
  }
  Ok(Some(buf))
}

/// Pre-removal tip sweep (§1.5): asks a reachable peer for verified checkpoints
/// of `member`, ingests valid ones and pulls their missing headers (within
/// limits), and returns the resulting standing pins for `member`.
pub async fn sweep_tips_from_peer(
  conn: &Connection,
  manager: &SpaceManager,
  space: SpaceId,
  member: MemberId,
) -> Result<Pins> {
  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open tips stream: {e}")))?;

  write_frame(&mut send, &SyncFrame::Tips { member }, MAX_SYNC_FRAME).await?;
  let SyncFrame::MemberTips(tips) = read_frame(&mut recv, MAX_SYNC_FRAME).await? else {
    return Err(Error::Protocol("expected MemberTips".into()));
  };

  let entry = manager.space_entry(&space)?;
  {
    let mut g = entry.lock().expect("lock");
    for c in &tips {
      if c.member == member {
        let _ = g.store.ingest_checkpoint(c);
      }
    }
  }

  let mut tried: HashSet<(LogId, RecordHash)> = HashSet::new();
  loop {
    let wanted: Vec<(LogId, RecordHash)> = {
      let g = entry.lock().expect("lock");
      g.store
        .wanted_headers()
        .into_iter()
        .filter(|(m, l, h)| *m == member && !tried.contains(&(*l, *h)))
        .map(|(_, l, h)| (l, h))
        .collect()
    };
    if wanted.is_empty() {
      break;
    }
    let mut progressed = false;
    for (log, from) in wanted {
      tried.insert((log, from));
      write_frame(
        &mut send,
        &SyncFrame::GetHeaders {
          member,
          log,
          from,
          limit: MAX_HEADERS_BATCH,
        },
        MAX_SYNC_FRAME,
      )
      .await?;
      let SyncFrame::Headers(batch) = read_frame(&mut recv, MAX_SYNC_FRAME).await? else {
        return Err(Error::Protocol("expected Headers".into()));
      };
      if batch.is_empty() {
        continue;
      }
      let mut g = entry.lock().expect("lock");
      if let Ok(n) = g.store.ingest_headers(member, log, &batch)
        && n > 0
      {
        progressed = true;
      }
    }
    if !progressed {
      break;
    }
  }

  write_frame(&mut send, &SyncFrame::Done, MAX_SYNC_FRAME).await?;
  let _ = send.finish();

  let g = entry.lock().expect("lock");
  g.store
    .pins(&member, false)
    .map_err(|e| Error::Store(e.to_string()))
}
