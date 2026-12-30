//! `stitch/space/1` bidirectional sync session and pre-removal `Tips` sweep
//! (docs/spaces/identity-protocol-memory.md §1.5, §3.3).
//!
//! Order on every pull pass:
//! 1. Trust statements first (XOR fingerprint fast-path, else paged hash diff
//!    and page-by-page statement ingest ordered Authority/Batch ->
//!    Removal/Departure -> Admission -> Delegation -> Route/unknown).
//! 2. Paged log tips (checkpoints) ingested page-by-page.
//! 3. Reverse headers from newest checkpoint back along `prev` (zero
//!    unauthenticated buffering).
//! 4. Payloads planned by `Store::plan(&allowance)` (backlog newest-first,
//!    new entries within daily per-member limits; non-backlog bytes deducted
//!    from `SpaceManager`'s persistent `DailyAllowance`).
//! 5. Space-scoped resumable blobs (`GetSpaceBlobAt`, streamed via
//!    `Store::open_blob` without reading whole files into RAM).
//! 6. `SyncFrame::Flip` flips roles on the same stream so the responder pulls
//!    from the dialer too (two-way sync over one connection).
//!
//! Error semantics:
//! - Hard local errors (`StoreError::Io`, `Index`, `Corrupt`) and unexpected
//!   stream drops abort and return `Err(...)` (never falsely reporting success).
//! - Expected per-member caps (`StoreError::Limit`) and invalid peer items
//!   (`StoreError::Refused`, `Overflow`) are counted in `SyncReport` and mark
//!   `report.complete = false` without halting sync of other members.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use stitch_sig::Hash;
use stitch_space::statement::Kind;
use stitch_space::store::Error as StoreError;
use stitch_space::{Allowance, Checkpoint, LogId, MemberId, Pins, RecordHash, Signed, SpaceId};

use crate::auth::{PeerAuth, authorized_device};
use crate::wire::{
  BLOB_CHUNK, MAX_CHECKPOINT_PAGES, MAX_CHECKPOINTS_PER_PAGE, MAX_HASH_PAGES, MAX_HASHES_PER_PAGE,
  MAX_HEADERS_BATCH, MAX_PAYLOADS_BATCH, MAX_STATEMENT_PAGES, MAX_SYNC_FRAME, MAX_TIPS_PAGES,
  SyncFrame, paginate_statements, read_frame, statements_fingerprint, write_frame,
};
use crate::{Error, REVOKED, Result, SpaceManager};

/// Default daily unasked new-payload allowance per member (32 MiB/day,
/// store §1.3).
pub const DEFAULT_NEW_BYTES_PER_DAY: u64 = 32 << 20;
/// Timeout per sync frame read/write (Finding 10: prevents stalling pulls).
pub const SYNC_FRAME_TIME: Duration = Duration::from_secs(30);
/// How long a kept connection has to give its first answer. One whose peer
/// slept or changed network says nothing at all, and a live message must
/// not wait `SYNC_FRAME_TIME` to find out: past this it is dialed anew.
pub const KEPT_ANSWER_TIME: Duration = Duration::from_secs(5);
/// Overall timeout for a pre-removal `Tips` sweep against one peer (Finding 12).
pub const TIPS_SWEEP_TIME: Duration = Duration::from_secs(10);
/// Max reverse-header fetch rounds during a single pre-removal `Tips` sweep.
const MAX_TIPS_HEADER_ROUNDS: usize = 32;
const MAX_ACCRUAL_DAYS: u64 = 60;

async fn read_sync_frame(recv: &mut RecvStream) -> Result<SyncFrame> {
  tokio::time::timeout(SYNC_FRAME_TIME, read_frame(recv, MAX_SYNC_FRAME))
    .await
    .map_err(|_| Error::Net("sync frame read timed out".into()))?
}

async fn write_sync_frame(send: &mut SendStream, frame: &SyncFrame) -> Result<()> {
  tokio::time::timeout(SYNC_FRAME_TIME, write_frame(send, frame, MAX_SYNC_FRAME))
    .await
    .map_err(|_| Error::Net("sync frame write timed out".into()))?
}

/// Returns a standard daily `Allowance` (`32 MiB` new bytes per member).
pub fn default_allowance() -> Allowance {
  Allowance {
    new_bytes: DEFAULT_NEW_BYTES_PER_DAY,
    per_member: Default::default(),
  }
}

/// Stateful per-member daily new-payload allowance tracker.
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
  /// Items deferred because a per-member or space quota was reached.
  pub limit_hits: usize,
  /// Invalid/refused items skipped from the peer (never fatal local I/O errors).
  pub refused_items: usize,
  /// True only when no items were missing, capped, or refused on this pass.
  pub complete: bool,
}

/// Classifies a `stitch_space::store::Error`: hard local failures propagate
/// immediately as `Err(Error::Store(...))`; expected limits and peer refusals
/// are recorded on `report` so other members keep syncing.
fn classify_store_error(err: StoreError, report: &mut SyncReport) -> Result<()> {
  match err {
    StoreError::Limit(_) => {
      report.limit_hits += 1;
      Ok(())
    }
    StoreError::Refused(_) | StoreError::Overflow(_) => {
      report.refused_items += 1;
      Ok(())
    }
    StoreError::Io { .. } | StoreError::Index(_) | StoreError::Corrupt(_) => {
      Err(Error::Store(err.to_string()))
    }
  }
}

/// Priority ordering for trust statements: roster entries and removals always
/// ship before delegations and routes so removals converge even under flood.
fn statement_priority(s: &Signed) -> u8 {
  match s.kind() {
    // A batch after the entry that names it: one that comes before is not
    // taken, and whom it re-issues would lapse until the next sync.
    Some(Kind::Authority) => 0,
    Some(Kind::Batch) => 1,
    Some(Kind::Removal | Kind::Departure) => 2,
    Some(Kind::Admission) => 3,
    Some(Kind::Delegation | Kind::DeviceRevocation) => 4,
    Some(Kind::Route) => 5,
    None => 6,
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
    return write_sync_frame(send, &frame).await;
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
    write_sync_frame(send, &frame).await?;
  }
  Ok(())
}

async fn read_hashes_paged(recv: &mut RecvStream, expect_want: bool) -> Result<Vec<Hash>> {
  let mut out = Vec::new();
  for _ in 0..MAX_HASH_PAGES {
    let frame = read_sync_frame(recv).await?;
    match (expect_want, frame) {
      (false, SyncFrame::TrustHashesPage { hashes, more })
      | (true, SyncFrame::TrustWantPage { hashes, more }) => {
        if hashes.len() > MAX_HASHES_PER_PAGE {
          return Err(Error::Protocol("trust hash page over limit".into()));
        }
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
    write_sync_frame(
      send,
      &SyncFrame::TrustStatementsPage {
        statements: page,
        more: i < last,
      },
    )
    .await?;
  }
  Ok(())
}

/// Streams incoming `TrustStatementsPage` frames and ingests each page into
/// `store` incrementally (never accumulating all pages in RAM at once).
async fn recv_and_ingest_statements_paged(
  recv: &mut RecvStream,
  entry: &std::sync::Mutex<crate::SpaceEntry>,
  first: Option<(Vec<Signed>, bool)>,
  report: &mut SyncReport,
) -> Result<()> {
  let mut pages_seen = 0usize;
  let mut next_first = first;
  loop {
    pages_seen += 1;
    if pages_seen > MAX_STATEMENT_PAGES {
      return Err(Error::Protocol("too many trust statement pages".into()));
    }
    let (statements, more) = match next_first.take() {
      Some(pair) => pair,
      None => match read_sync_frame(recv).await? {
        SyncFrame::TrustStatementsPage { statements, more } => (statements, more),
        _ => return Err(Error::Protocol("expected TrustStatementsPage".into())),
      },
    };
    if !statements.is_empty() {
      let mut g = entry.lock().expect("lock");
      match g.store.ingest_statements(&statements) {
        Ok(ing) => {
          report.statements_in += ing.kept;
          report.refused_items += ing.rejected.len();
        }
        Err(e) => classify_store_error(e, report)?,
      }
    }
    if !more {
      return Ok(());
    }
  }
}

async fn send_checkpoints_paged(send: &mut SendStream, checkpoints: Vec<Checkpoint>) -> Result<()> {
  if checkpoints.is_empty() {
    return write_sync_frame(
      send,
      &SyncFrame::LogSummaryPage {
        checkpoints: Vec::new(),
        more: false,
      },
    )
    .await;
  }
  let chunks: Vec<&[Checkpoint]> = checkpoints.chunks(MAX_CHECKPOINTS_PER_PAGE).collect();
  let last = chunks.len().saturating_sub(1);
  for (i, c) in chunks.into_iter().enumerate() {
    write_sync_frame(
      send,
      &SyncFrame::LogSummaryPage {
        checkpoints: c.to_vec(),
        more: i < last,
      },
    )
    .await?;
  }
  Ok(())
}

/// Streams incoming `LogSummaryPage` frames and ingests each page's
/// checkpoints incrementally.
async fn recv_and_ingest_checkpoints_paged(
  recv: &mut RecvStream,
  entry: &std::sync::Mutex<crate::SpaceEntry>,
  first: Option<(Vec<Checkpoint>, bool)>,
  report: &mut SyncReport,
) -> Result<()> {
  let mut pages_seen = 0usize;
  let mut next_first = first;
  loop {
    pages_seen += 1;
    if pages_seen > MAX_CHECKPOINT_PAGES {
      return Err(Error::Protocol("too many checkpoint pages".into()));
    }
    let (checkpoints, more) = match next_first.take() {
      Some(pair) => pair,
      None => match read_sync_frame(recv).await? {
        SyncFrame::LogSummaryPage { checkpoints, more } => (checkpoints, more),
        _ => return Err(Error::Protocol("expected LogSummaryPage".into())),
      },
    };
    if checkpoints.len() > MAX_CHECKPOINTS_PER_PAGE {
      return Err(Error::Protocol("checkpoint page over limit".into()));
    }
    if !checkpoints.is_empty() {
      let mut g = entry.lock().expect("lock");
      for c in &checkpoints {
        match g.store.ingest_checkpoint(c) {
          Ok(true) => report.checkpoints_in += 1,
          Ok(false) => {}
          Err(e) => classify_store_error(e, report)?,
        }
      }
    }
    if !more {
      return Ok(());
    }
  }
}

/// Responder loop for one sync stream on an authenticated `stitch/space/1`
/// connection. Re-checks peer authorization before serving each frame.
/// Only returns `Ok(())` on an explicit `SyncFrame::Done` or clean `Flip`
/// completion—never swallowing stream drops or local store errors.
pub async fn serve_sync_stream(
  manager: &SpaceManager,
  peer: &PeerAuth,
  send: &mut SendStream,
  recv: &mut RecvStream,
  allow_flip: bool,
) -> Result<()> {
  let space = peer.space;
  let mut sink_report = SyncReport::default();
  loop {
    let req = read_sync_frame(recv).await?;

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
          write_sync_frame(send, &SyncFrame::TrustMatch).await?;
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
        recv_and_ingest_statements_paged(recv, &entry, Some((statements, more)), &mut sink_report)
          .await?;
        manager.enforce_cutoffs(&space);
        write_sync_frame(send, &SyncFrame::TrustMatch).await?;
      }
      SyncFrame::LogSummaryPage { checkpoints, more } => {
        recv_and_ingest_checkpoints_paged(
          recv,
          &entry,
          Some((checkpoints, more)),
          &mut sink_report,
        )
        .await?;
        let local_checkpoints = {
          let g = entry.lock().expect("lock");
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
        write_sync_frame(send, &SyncFrame::Headers(headers)).await?;
      }
      SyncFrame::GetPayloads(hashes) => {
        let payloads = {
          let g = entry.lock().expect("lock");
          let mut out = Vec::with_capacity(hashes.len().min(MAX_PAYLOADS_BATCH));
          for h in hashes.into_iter().take(MAX_PAYLOADS_BATCH) {
            let p = g
              .store
              .payload_for_peer(&h)
              .map_err(|e| Error::Store(e.to_string()))?;
            out.push((h, p));
          }
          out
        };
        write_sync_frame(send, &SyncFrame::Payloads(payloads)).await?;
      }
      SyncFrame::GetSpaceBlobAt { hash, offset } => {
        // Streaming read via `Store::open_blob`: strictly serves from
        // `<data>/spaces/<space>/blobs/` without reading whole files per chunk.
        let resp = {
          let g = entry.lock().expect("lock");
          match g
            .store
            .open_blob(&hash)
            .map_err(|e| Error::Store(e.to_string()))?
          {
            Some((mut file, total)) => {
              let start = offset.min(total);
              let mut chunk = Vec::new();
              file
                .seek(SeekFrom::Start(start))
                .map_err(|e| Error::Io(e.to_string()))?;
              file
                .take(BLOB_CHUNK as u64)
                .read_to_end(&mut chunk)
                .map_err(|e| Error::Io(e.to_string()))?;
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
        write_sync_frame(send, &resp).await?;
      }
      SyncFrame::Tips { member } => {
        let tips: Vec<Checkpoint> = {
          let g = entry.lock().expect("lock");
          g.store
            .checkpoints()
            .into_iter()
            .filter(|c| c.member == member)
            .take(MAX_CHECKPOINTS_PER_PAGE * MAX_TIPS_PAGES)
            .collect()
        };
        if tips.is_empty() {
          write_sync_frame(
            send,
            &SyncFrame::MemberTipsPage {
              checkpoints: Vec::new(),
              more: false,
            },
          )
          .await?;
        } else {
          let chunks: Vec<&[Checkpoint]> = tips.chunks(MAX_CHECKPOINTS_PER_PAGE).collect();
          let last = chunks.len().saturating_sub(1);
          for (i, c) in chunks.into_iter().enumerate() {
            write_sync_frame(
              send,
              &SyncFrame::MemberTipsPage {
                checkpoints: c.to_vec(),
                more: i < last,
              },
            )
            .await?;
          }
        }
      }
      SyncFrame::Flip if allow_flip => {
        // Responder pulls from the dialer over this same stream, spending from
        // its persistent per-member daily allowance.
        let allowance = manager.allowance_snapshot(&space);
        pull_from_peer(send, recv, manager, space, &allowance, SYNC_FRAME_TIME).await?;
        write_sync_frame(send, &SyncFrame::Done).await?;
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
  first_answer: Duration,
) -> Result<SyncReport> {
  let mut report = SyncReport::default();
  let entry = manager.space_entry(&space)?;

  // ---- 1. Trust plane (first, paged, ingested page-by-page) ---------------
  let (local_hashes, local_fp) = {
    let g = entry.lock().expect("lock");
    let hashes: Vec<Hash> = g.store.statements().iter().map(|s| s.hash()).collect();
    let fp = statements_fingerprint(&hashes);
    (hashes, fp)
  };
  write_sync_frame(
    send,
    &SyncFrame::TrustSummary {
      fp: local_fp,
      count: local_hashes.len() as u32,
    },
  )
  .await?;

  let first = tokio::time::timeout(first_answer, read_sync_frame(recv))
    .await
    .map_err(|_| Error::Net("no first answer in time".into()))?;
  match first? {
    SyncFrame::TrustMatch => {}
    SyncFrame::TrustHashesPage { more, .. } => {
      if more {
        let _ = read_hashes_paged(recv, false).await?;
      }
      send_hashes_paged(send, local_hashes, false).await?;
      let want = read_hashes_paged(recv, true).await?;
      recv_and_ingest_statements_paged(recv, &entry, None, &mut report).await?;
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
        let ack = read_sync_frame(recv).await?;
        if !matches!(ack, SyncFrame::TrustMatch) {
          return Err(Error::Protocol("expected TrustMatch ack".into()));
        }
      }
    }
    _ => {
      return Err(Error::Protocol(
        "expected TrustMatch or TrustHashesPage".into(),
      ));
    }
  }

  // ---- 2. Log tips (paged checkpoints, ingested page-by-page) -------------
  let local_checkpoints = {
    let g = entry.lock().expect("lock");
    g.store.checkpoints()
  };
  send_checkpoints_paged(send, local_checkpoints).await?;
  recv_and_ingest_checkpoints_paged(recv, &entry, None, &mut report).await?;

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
      write_sync_frame(
        send,
        &SyncFrame::GetHeaders {
          member,
          log,
          from,
          limit: MAX_HEADERS_BATCH,
        },
      )
      .await?;
      let SyncFrame::Headers(batch) = read_sync_frame(recv).await? else {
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
        Ok(_) => {}
        Err(e) => classify_store_error(e, &mut report)?,
      }
    }
    if !progressed {
      break;
    }
  }

  // ---- 4. Payloads (planned by Store::plan; non-backlog bytes spent) ------
  let plan = {
    let g = entry.lock().expect("lock");
    g.store.plan(allowance)
  };
  if plan.full || !plan.over.is_empty() {
    report.limit_hits += plan.over.len() + usize::from(plan.full);
  }
  let fetch_meta: HashMap<RecordHash, (MemberId, u32, bool)> = plan
    .payloads
    .iter()
    .map(|f| (f.record, (f.member, f.len, f.backlog)))
    .collect();

  for chunk in plan.payloads.chunks(MAX_PAYLOADS_BATCH) {
    let ids: Vec<RecordHash> = chunk.iter().map(|f| f.record).collect();
    write_sync_frame(send, &SyncFrame::GetPayloads(ids)).await?;
    let SyncFrame::Payloads(items) = read_sync_frame(recv).await? else {
      return Err(Error::Protocol("expected Payloads".into()));
    };
    let mut spent: Vec<(MemberId, u64)> = Vec::new();
    {
      let mut g = entry.lock().expect("lock");
      for (record, payload) in items {
        match payload {
          Some(p) => match g.store.ingest_payload(record, &p) {
            Ok(true) => {
              report.payloads_in += 1;
              if let Some(&(member, len, backlog)) = fetch_meta.get(&record)
                && !backlog
              {
                spent.push((member, len as u64));
              }
            }
            Ok(false) => {}
            Err(e) => classify_store_error(e, &mut report)?,
          },
          None => {
            report.missing_payloads.push(record);
          }
        }
      }
    }
    for (member, bytes) in spent {
      manager.spend_allowance(&space, member, bytes);
    }
  }

  // ---- 5. Space-scoped blobs (resumable chunks, unasked cap enforced) -----
  let wanted_blobs = {
    let g = entry.lock().expect("lock");
    g.store
      .wanted_blobs(false)
      .map_err(|e| Error::Store(e.to_string()))?
  };
  for (hash, expected_len) in wanted_blobs {
    if let Some(bytes) = fetch_space_blob(send, recv, hash, expected_len).await? {
      let mut g = entry.lock().expect("lock");
      match g.store.ingest_blob(&bytes, false) {
        Ok(true) => report.blobs_in += 1,
        Ok(false) => {}
        Err(e) => classify_store_error(e, &mut report)?,
      }
    }
  }

  report.complete =
    report.missing_payloads.is_empty() && report.limit_hits == 0 && report.refused_items == 0;
  Ok(report)
}

/// Initiator side: runs a **two-way** sync pass with an authenticated peer
/// over `conn`. First pulls missing data from the responder, then flips roles
/// on the same stream so the responder pulls anything the dialer wrote.
pub async fn sync_with_peer(
  conn: &Connection,
  peer: &PeerAuth,
  manager: &SpaceManager,
  space: SpaceId,
  allowance: &Allowance,
) -> Result<SyncReport> {
  sync_answered_in(conn, peer, manager, space, allowance, SYNC_FRAME_TIME).await
}

/// `sync_with_peer`, given up when the first answer takes longer than
/// `first_answer`.
pub(crate) async fn sync_answered_in(
  conn: &Connection,
  peer: &PeerAuth,
  manager: &SpaceManager,
  space: SpaceId,
  allowance: &Allowance,
  first_answer: Duration,
) -> Result<SyncReport> {
  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open sync stream: {e}")))?;

  let report = pull_from_peer(
    &mut send,
    &mut recv,
    manager,
    space,
    allowance,
    first_answer,
  )
  .await?;
  write_sync_frame(&mut send, &SyncFrame::Flip).await?;
  // Serve the responder's pull pass on the exact same stream until `Done`.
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
    write_sync_frame(send, &SyncFrame::GetSpaceBlobAt { hash, offset }).await?;
    let SyncFrame::SpaceBlob {
      hash: got_hash,
      total,
      chunk,
    } = read_sync_frame(recv).await?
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

/// Hands `statements` (a departure) to an authenticated peer: whether they
/// took them and so ended this member's access, which is how it is known.
/// The peer closes the connection as soon as the member is out
/// (`SpaceManager::enforce_cutoffs`); one that only answers did not find
/// the statement to count.
pub async fn tell_peer(conn: &Connection, statements: Vec<Signed>) -> Result<bool> {
  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open tell stream: {e}")))?;
  send_statements_paged(&mut send, statements).await?;
  match read_sync_frame(&mut recv).await {
    Ok(_) => Ok(false),
    Err(e) => match tokio::time::timeout(Duration::from_secs(5), conn.closed()).await {
      Ok(iroh::endpoint::ConnectionError::ApplicationClosed(c))
        if c.error_code == REVOKED.into() =>
      {
        Ok(true)
      }
      _ => Err(e),
    },
  }
}

/// Pre-removal tip sweep (§1.5, Finding 12): bounded by `TIPS_SWEEP_TIME` and
/// paginated `MemberTipsPage` so a member who signs many checkpoints cannot
/// break their own removal sweep.
pub async fn sweep_tips_from_peer(
  conn: &Connection,
  manager: &SpaceManager,
  space: SpaceId,
  member: MemberId,
) -> Result<Pins> {
  tokio::time::timeout(
    TIPS_SWEEP_TIME,
    sweep_tips_inner(conn, manager, space, member),
  )
  .await
  .map_err(|_| Error::Net("pre-removal tip sweep timed out".into()))?
}

async fn sweep_tips_inner(
  conn: &Connection,
  manager: &SpaceManager,
  space: SpaceId,
  member: MemberId,
) -> Result<Pins> {
  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open tips stream: {e}")))?;

  write_sync_frame(&mut send, &SyncFrame::Tips { member }).await?;

  let mut sink = SyncReport::default();
  let entry = manager.space_entry(&space)?;
  for _ in 0..MAX_TIPS_PAGES {
    let SyncFrame::MemberTipsPage { checkpoints, more } = read_sync_frame(&mut recv).await? else {
      return Err(Error::Protocol("expected MemberTipsPage".into()));
    };
    if checkpoints.len() > MAX_CHECKPOINTS_PER_PAGE {
      return Err(Error::Protocol("MemberTipsPage over limit".into()));
    }
    if !checkpoints.is_empty() {
      let mut g = entry.lock().expect("lock");
      for c in &checkpoints {
        if c.member == member
          && let Err(e) = g.store.ingest_checkpoint(c)
        {
          classify_store_error(e, &mut sink)?;
        }
      }
    }
    if !more {
      break;
    }
  }

  let mut tried: HashSet<(LogId, RecordHash)> = HashSet::new();
  for _ in 0..MAX_TIPS_HEADER_ROUNDS {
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
      write_sync_frame(
        &mut send,
        &SyncFrame::GetHeaders {
          member,
          log,
          from,
          limit: MAX_HEADERS_BATCH,
        },
      )
      .await?;
      let SyncFrame::Headers(batch) = read_sync_frame(&mut recv).await? else {
        return Err(Error::Protocol("expected Headers".into()));
      };
      if batch.is_empty() {
        continue;
      }
      let mut g = entry.lock().expect("lock");
      match g.store.ingest_headers(member, log, &batch) {
        Ok(n) if n > 0 => progressed = true,
        Ok(_) => {}
        Err(e) => classify_store_error(e, &mut sink)?,
      }
    }
    if !progressed {
      break;
    }
  }

  write_sync_frame(&mut send, &SyncFrame::Done).await?;
  let _ = send.finish();

  let g = entry.lock().expect("lock");
  g.store
    .pins(&member, false)
    .map_err(|e| Error::Store(e.to_string()))
}
