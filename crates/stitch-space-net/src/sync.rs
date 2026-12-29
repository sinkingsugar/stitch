//! `stitch/space/1` sync session and pre-removal `Tips` sweep
//! (docs/spaces/identity-protocol-memory.md §1.5, §3.3).
//!
//! Order on every sync stream:
//! 1. Trust statements first (XOR fingerprint fast-path, else hash diff).
//! 2. Log tips (checkpoints).
//! 3. Reverse headers from newest checkpoint back along `prev` (zero
//!    unauthenticated buffering; every header is checked against expected hash).
//! 4. Payloads planned by `Store::plan(&allowance)` (backlog newest-first,
//!    new entries within daily per-member limits; withdrawn/erased skipped).
//! 5. Space-scoped resumable blobs (`GetSpaceBlobAt`, strictly from this
//!    space's own blob store).

use std::collections::{BTreeSet, HashMap, HashSet};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use stitch_sig::Hash;
use stitch_space::{Allowance, LogId, MemberId, Pins, RecordHash, Signed, SpaceId};

use crate::auth::{PeerAuth, authorized_device};
use crate::wire::{
  BLOB_CHUNK, MAX_HEADERS_BATCH, MAX_PAYLOADS_BATCH, MAX_SYNC_FRAME, SyncFrame, read_frame,
  statements_fingerprint, write_frame,
};
use crate::{Error, Result, SpaceManager};

/// Default daily unasked new-payload allowance per member (32 MiB/day,
/// store §1.3).
pub const DEFAULT_NEW_BYTES_PER_DAY: u64 = 32 << 20;

/// Returns a standard daily `Allowance` (`32 MiB` new bytes per member).
pub fn default_allowance() -> stitch_space::Allowance {
  stitch_space::Allowance {
    new_bytes: DEFAULT_NEW_BYTES_PER_DAY,
    per_member: Default::default(),
  }
}

/// Summary of what a single `sync_with_peer` pass transferred.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
  pub statements_in: usize,
  pub checkpoints_in: usize,
  pub headers_in: usize,
  pub payloads_in: usize,
  pub blobs_in: usize,
  pub missing_payloads: Vec<RecordHash>,
}

/// Responder loop for one sync stream on an authenticated `stitch/space/1`
/// connection. Re-checks peer authorization before serving each frame.
pub async fn serve_sync_stream(
  manager: &SpaceManager,
  peer: &PeerAuth,
  send: &mut SendStream,
  recv: &mut RecvStream,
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
      if authorized_device(
        &g.store.view().roster,
        &peer.member,
        &peer.log,
        &peer.device_key,
      )
      .is_none()
      {
        return Err(Error::Refused("peer no longer authorized".into()));
      }
    }

    match req {
      SyncFrame::TrustSummary { fp, count } => {
        let resp = {
          let g = entry.lock().expect("lock");
          let hashes: Vec<Hash> = g.store.statements().iter().map(|s| s.hash()).collect();
          let local_fp = statements_fingerprint(&hashes);
          if local_fp == fp && hashes.len() as u32 == count {
            SyncFrame::TrustMatch
          } else {
            SyncFrame::TrustHashes(hashes)
          }
        };
        write_frame(send, &resp, MAX_SYNC_FRAME).await?;
      }
      SyncFrame::TrustHashes(peer_hashes) => {
        let resp = {
          let g = entry.lock().expect("lock");
          let peer_set: BTreeSet<Hash> = peer_hashes.into_iter().collect();
          let local_stmts = g.store.statements();
          let mut local_by_hash: HashMap<Hash, Vec<Signed>> = HashMap::new();
          for s in local_stmts {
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
          SyncFrame::TrustDelta {
            want,
            send: to_send,
          }
        };
        write_frame(send, &resp, MAX_SYNC_FRAME).await?;
      }
      SyncFrame::TrustStatements(stmts) => {
        if !stmts.is_empty() {
          let mut g = entry.lock().expect("lock");
          let _ = g.store.ingest_statements(&stmts);
        }
        manager.enforce_cutoffs(&space);
        write_frame(send, &SyncFrame::TrustMatch, MAX_SYNC_FRAME).await?;
      }
      SyncFrame::LogSummary(peer_checkpoints) => {
        let local_checkpoints = {
          let mut g = entry.lock().expect("lock");
          for c in &peer_checkpoints {
            let _ = g.store.ingest_checkpoint(c);
          }
          g.store.checkpoints()
        };
        write_frame(
          send,
          &SyncFrame::LogSummary(local_checkpoints),
          MAX_SYNC_FRAME,
        )
        .await?;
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
        // Strictly serves from `<data>/spaces/<space>/blobs/` alone
        // (envelope §7.8); never consults any personal store.
        let resp = {
          let g = entry.lock().expect("lock");
          match g.store.blob_for_peer(&hash).ok().flatten() {
            Some(bytes) => {
              let total = bytes.len() as u64;
              let start = (offset as usize).min(bytes.len());
              let end = (start + BLOB_CHUNK).min(bytes.len());
              SyncFrame::SpaceBlob {
                hash,
                total: Some(total),
                chunk: bytes[start..end].to_vec(),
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

/// Initiator side: runs one full sync pass with an authenticated peer over
/// `conn`, pulling missing trust statements, checkpoints, headers, payloads,
/// and unasked blobs within `allowance`.
pub async fn sync_with_peer(
  conn: &Connection,
  manager: &SpaceManager,
  space: SpaceId,
  allowance: &Allowance,
) -> Result<SyncReport> {
  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open sync stream: {e}")))?;

  let mut report = SyncReport::default();
  let entry = manager.space_entry(&space)?;

  // ---- 1. Trust plane (first, so removals converge before content) --------
  let (local_hashes, local_fp) = {
    let g = entry.lock().expect("lock");
    let hashes: Vec<Hash> = g.store.statements().iter().map(|s| s.hash()).collect();
    let fp = statements_fingerprint(&hashes);
    (hashes, fp)
  };
  write_frame(
    &mut send,
    &SyncFrame::TrustSummary {
      fp: local_fp,
      count: local_hashes.len() as u32,
    },
    MAX_SYNC_FRAME,
  )
  .await?;

  match read_frame::<SyncFrame>(&mut recv, MAX_SYNC_FRAME).await? {
    SyncFrame::TrustMatch => {}
    SyncFrame::TrustHashes(_peer_hashes) => {
      write_frame(
        &mut send,
        &SyncFrame::TrustHashes(local_hashes),
        MAX_SYNC_FRAME,
      )
      .await?;
      let SyncFrame::TrustDelta {
        want,
        send: incoming,
      } = read_frame(&mut recv, MAX_SYNC_FRAME).await?
      else {
        return Err(Error::Protocol("expected TrustDelta".into()));
      };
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
        write_frame(
          &mut send,
          &SyncFrame::TrustStatements(to_send),
          MAX_SYNC_FRAME,
        )
        .await?;
        let _ack: SyncFrame = read_frame(&mut recv, MAX_SYNC_FRAME).await?;
      }
    }
    _ => return Err(Error::Protocol("expected TrustMatch or TrustHashes".into())),
  }

  // ---- 2. Log tips (checkpoints) -----------------------------------------
  let local_checkpoints = {
    let g = entry.lock().expect("lock");
    g.store.checkpoints()
  };
  write_frame(
    &mut send,
    &SyncFrame::LogSummary(local_checkpoints),
    MAX_SYNC_FRAME,
  )
  .await?;
  let SyncFrame::LogSummary(peer_checkpoints) = read_frame(&mut recv, MAX_SYNC_FRAME).await? else {
    return Err(Error::Protocol("expected LogSummary".into()));
  };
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
      match g.store.ingest_headers(member, log, &batch) {
        Ok(n) if n > 0 => {
          report.headers_in += n;
          progressed = true;
        }
        // Limit hit or invalid tail: stop this log cleanly, keep syncing others.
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
  for chunk in plan.payloads.chunks(MAX_PAYLOADS_BATCH) {
    let ids: Vec<RecordHash> = chunk.iter().map(|f| f.record).collect();
    write_frame(&mut send, &SyncFrame::GetPayloads(ids), MAX_SYNC_FRAME).await?;
    let SyncFrame::Payloads(items) = read_frame(&mut recv, MAX_SYNC_FRAME).await? else {
      return Err(Error::Protocol("expected Payloads".into()));
    };
    let mut g = entry.lock().expect("lock");
    for (record, payload) in items {
      match payload {
        Some(p) => {
          if g.store.ingest_payload(record, &p).unwrap_or(false) {
            report.payloads_in += 1;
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
    if let Some(bytes) = fetch_space_blob(&mut send, &mut recv, hash, expected_len).await? {
      let mut g = entry.lock().expect("lock");
      if g.store.ingest_blob(&bytes, false).unwrap_or(false) {
        report.blobs_in += 1;
      }
    }
  }

  write_frame(&mut send, &SyncFrame::Done, MAX_SYNC_FRAME).await?;
  let _ = send.finish();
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
  Ok(g.store.view().pins(&member))
}
