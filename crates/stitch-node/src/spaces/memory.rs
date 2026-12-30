//! Shared memory per space (docs/spaces/identity-protocol-memory.md §4;
//! docs/spaces.md): an isolated local memory cache per space at
//! `<data>/spaces/<space>/local/memory.postcard`, never synced between users
//! and never folded into personal `Memory`.
//!
//! - Observes standing visible (`Content::Shown`) records of kinds `THREAD` (3),
//!   `MESSAGE` (4), `POST` (1), and `ATTEMPT` (2).
//! - Tracks every item's author `MemberId` (contributor tagging) and exact
//!   `RecordHash` so `withdraw`, `erase`, and `MemberRemoval` pins synchronously
//!   drop removed items before the next `recall`.
//! - Dual-arm retrieval: semantic vector search sharing the node's read-only
//!   `Encoder` (when installed) fused with FTS5 + multi-word token search (which
//!   always works with zero models and on phones).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stitch_space::view::Content;
use stitch_space::{MemberId, RecordHash, SpaceId, Store, kind};

use super::{MIN_PREFIX, all, failed, member_line, post_of, record_of, resolve, root, standing};
use crate::node::Shared;
use crate::{Error, Result};

/// Maximum records scanned per space per reconcile pass.
const MAX_SCAN_PER_KIND: usize = 4_000;
/// Maximum unembedded records embedded per recall call (keeps queries snappy).
const EMBED_BATCH: usize = 48;
/// Maximum space hits returned per recall call.
const MAX_HITS: usize = 8;
/// Maximum snippet characters per hit.
const SNIPPET_MAX: usize = 360;
/// Current encoder tag stored alongside cached vectors (binds both model and
/// centering artifact so any change invalidates stale vectors).
fn encoder_tag() -> String {
  format!(
    "{}|{:016x}",
    stitch_memory::MODEL,
    stitch_memory::center().tag_u64
  )
}

const STOP_WORDS: &[&str] = &[
  "the", "and", "for", "that", "this", "with", "from", "have", "what", "when", "where", "which",
  "about", "into", "were", "was", "are", "how", "why", "who", "did", "does", "not", "but", "you",
  "your", "our", "their", "they", "them", "been", "being", "some", "more", "than", "then", "just",
  "like", "also", "there", "here", "can", "could", "should", "would", "will",
];

#[derive(Clone, Debug)]
pub(crate) struct SpaceHit {
  pub space_name: String,
  pub record: RecordHash,
  /// Conversation (`THREAD`) hash when this hit is a `THREAD` or `MESSAGE`.
  pub thread: Option<RecordHash>,
  pub thread_title: Option<String>,
  pub author_id: MemberId,
  pub author_name: String,
  pub model: Option<String>,
  pub claimed_at: Option<i64>,
  pub snippet: String,
  pub score: f32,
}

#[derive(Clone, Debug)]
struct VisibleItem {
  record: RecordHash,
  thread: Option<RecordHash>,
  author: MemberId,
  kind: u16,
  model: Option<String>,
  claimed_at: Option<i64>,
  text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CachedEntry {
  text_hash: [u8; 32],
  author: [u8; 16],
  thread: Option<[u8; 32]>,
  kind: u16,
  encoder_tag: Option<String>,
  vec: Option<Vec<f32>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MemoryCache {
  version: u16,
  entries: BTreeMap<[u8; 32], CachedEntry>,
}

fn cache_path(root: &Path, space: SpaceId) -> PathBuf {
  root.join(space.to_string()).join("local/memory.postcard")
}

fn load_cache(path: &Path) -> MemoryCache {
  let Ok(bytes) = fs::read(path) else {
    return MemoryCache {
      version: 1,
      entries: BTreeMap::new(),
    };
  };
  match postcard::from_bytes::<MemoryCache>(&bytes) {
    Ok(c) if c.version == 1 => c,
    _ => MemoryCache {
      version: 1,
      entries: BTreeMap::new(),
    },
  }
}

fn save_cache(path: &Path, cache: &MemoryCache) -> Result<()> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent).map_err(|e| Error::Config(format!("{}: {e}", parent.display())))?;
  }
  let bytes =
    postcard::to_stdvec(cache).map_err(|e| Error::Config(format!("space memory: {e}")))?;
  let tmp = path.with_extension("postcard.tmp");
  {
    let mut f = File::create(&tmp).map_err(|e| Error::Config(format!("{}: {e}", tmp.display())))?;
    f.write_all(&bytes)
      .map_err(|e| Error::Config(format!("{}: {e}", tmp.display())))?;
    f.sync_all()
      .map_err(|e| Error::Config(format!("{}: {e}", tmp.display())))?;
  }
  fs::rename(&tmp, path).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
  Ok(())
}

fn cosine(a: &[f32], b: &[f32]) -> Option<f32> {
  if a.len() != b.len() || a.is_empty() {
    return None;
  }
  let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
  for (&x, &y) in a.iter().zip(b.iter()) {
    dot += x * y;
    na += x * x;
    nb += y * y;
  }
  let denom = na.sqrt() * nb.sqrt();
  if denom <= 1e-12 {
    None
  } else {
    Some(dot / denom)
  }
}

/// Centered cosine distance (`1 - cos(query - query_center, doc - doc_center)`),
/// matching `stitch_memory::Fold::query_centered_distance`.
fn centered_distance(
  query: &[f32],
  query_center: &[f32],
  doc: &[f32],
  doc_center: &[f32],
) -> Option<f32> {
  if query.len() != query_center.len()
    || doc.len() != doc_center.len()
    || query.len() != doc.len()
    || query.is_empty()
  {
    return None;
  }
  let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
  for ((&q, &qc), (&d, &dc)) in query
    .iter()
    .zip(query_center)
    .zip(doc.iter().zip(doc_center))
  {
    let (x, y) = (q - qc, d - dc);
    dot += x * y;
    na += x * x;
    nb += y * y;
  }
  let denom = (na * nb).sqrt().max(1e-9);
  Some(1.0 - dot / denom)
}

/// Semantic match score for deliberate `query` -> `doc` recall using Stitch's
/// calibrated EmbeddingGemma 2 search gates (`DELIBERATE_FLOOR_DISTANCE` = 0.340
/// raw AND `SEARCH_CENTERED_DISTANCE` = 0.60 after centering).
/// Rejects anisotropic cone chaff whose raw cosine is ~0.71 but whose centered
/// distance is ~0.83–1.0.
pub(crate) fn semantic_score(query: &[f32], doc: &[f32]) -> Option<f32> {
  let c = stitch_memory::center();
  if query.len() != c.query_center.len() || doc.len() != c.doc_center.len() {
    return None;
  }
  let raw_cos = cosine(query, doc)?;
  if 1.0 - raw_cos > stitch_memory::DELIBERATE_FLOOR_DISTANCE {
    return None;
  }
  let cdist = centered_distance(query, &c.query_center, doc, &c.doc_center)?;
  if cdist > stitch_memory::SEARCH_CENTERED_DISTANCE {
    return None;
  }
  Some((1.0 - cdist).clamp(0.0, 1.0))
}

fn tokenize(text: &str) -> Vec<String> {
  let mut out = Vec::new();
  for word in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
    let w = word
      .trim_matches(|c: char| c == '-' || c == '_')
      .to_ascii_lowercase();
    if w.len() >= 3 && !STOP_WORDS.contains(&w.as_str()) {
      out.push(w);
    }
  }
  out.sort();
  out.dedup();
  out
}

fn snippet_of(text: &str) -> String {
  let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
  if flat.len() <= SNIPPET_MAX {
    return flat;
  }
  let mut cut = SNIPPET_MAX;
  while !flat.is_char_boundary(cut) {
    cut -= 1;
  }
  let mut s = flat[..cut].to_owned();
  s.push('…');
  s
}

/// Collects all currently standing, visible (`Content::Shown`) items from
/// `store` for kinds `THREAD`, `MESSAGE`, `POST`, and `ATTEMPT`, plus a map of
/// `THREAD` hash -> display title (following renames).
fn collect_visible(store: &Store) -> Result<(Vec<VisibleItem>, HashMap<RecordHash, String>)> {
  let mut items = Vec::new();
  let mut titles: HashMap<RecordHash, String> = HashMap::new();
  let mut seen: HashSet<RecordHash> = HashSet::new();

  // First pass: THREAD records so we have conversation titles ready.
  for r in store
    .by_kind(kind::THREAD, MAX_SCAN_PER_KIND)
    .map_err(failed)?
  {
    let Ok((h, marks)) = standing(store, &r) else {
      continue;
    };
    if marks.content != Content::Shown {
      continue;
    }
    let Ok((_, Some(post))) = post_of(store, &r) else {
      continue;
    };
    let title = post
      .title
      .clone()
      .filter(|t| !t.trim().is_empty())
      .unwrap_or_else(|| post.text.clone());
    let root_thread = post.replies_to.unwrap_or(r);
    if !title.trim().is_empty() {
      titles.insert(root_thread, title.clone());
    }
    if post.replies_to.is_none() && seen.insert(r) && !title.trim().is_empty() {
      items.push(VisibleItem {
        record: r,
        thread: Some(r),
        author: h.member,
        kind: kind::THREAD,
        model: None,
        claimed_at: post.claimed_at,
        text: title,
      });
    }
  }

  // Second pass: MESSAGE, POST, ATTEMPT records.
  for k in [kind::MESSAGE, kind::POST, kind::ATTEMPT] {
    for r in store.by_kind(k, MAX_SCAN_PER_KIND).map_err(failed)? {
      if !seen.insert(r) {
        continue;
      }
      let Ok((h, marks)) = standing(store, &r) else {
        continue;
      };
      if marks.content != Content::Shown {
        continue;
      }
      let Ok((_, Some(post))) = post_of(store, &r) else {
        continue;
      };
      let mut text = String::new();
      if let Some(ref title) = post.title
        && !title.trim().is_empty()
      {
        text.push_str(title.trim());
        if !post.text.trim().is_empty() {
          text.push_str(": ");
        }
      }
      text.push_str(post.text.trim());
      if text.trim().is_empty() {
        continue;
      }
      let thread = if k == kind::MESSAGE {
        post.replies_to
      } else {
        None
      };
      let model = if k == kind::MESSAGE {
        post.used.first().cloned()
      } else {
        None
      };
      items.push(VisibleItem {
        record: r,
        thread,
        author: h.member,
        kind: k,
        model,
        claimed_at: post.claimed_at,
        text,
      });
    }
  }

  Ok((items, titles))
}

/// Synchronously reconciles `<data>/spaces/<space>/local/memory.postcard`
/// against `visible`: drops withdrawn/erased/removed records BEFORE returning,
/// upserts metadata, and returns up to `EMBED_BATCH` items needing embeddings.
fn reconcile_cache(
  cache: &mut MemoryCache,
  visible: &[VisibleItem],
  need_vecs: bool,
  tag: &str,
) -> (bool, Vec<(RecordHash, String)>) {
  let visible_set: HashSet<[u8; 32]> = visible.iter().map(|i| i.record.0).collect();
  let before = cache.entries.len();
  cache.entries.retain(|k, _| visible_set.contains(k));
  let mut dirty = cache.entries.len() != before;

  let mut to_embed = Vec::new();
  for item in visible {
    let text_hash = *blake3::hash(item.text.as_bytes()).as_bytes();
    let cur = cache.entries.get(&item.record.0);
    let unchanged = cur.is_some_and(|e| e.text_hash == text_hash);
    if !unchanged {
      cache.entries.insert(
        item.record.0,
        CachedEntry {
          text_hash,
          author: item.author.0,
          thread: item.thread.map(|t| t.0),
          kind: item.kind,
          encoder_tag: None,
          vec: None,
        },
      );
      dirty = true;
      if need_vecs && to_embed.len() < EMBED_BATCH {
        to_embed.push((item.record, item.text.clone()));
      }
    } else if need_vecs
      && cur.is_none_or(|e| e.encoder_tag.as_deref() != Some(tag) || e.vec.is_none())
      && to_embed.len() < EMBED_BATCH
    {
      to_embed.push((item.record, item.text.clone()));
    }
  }
  (dirty, to_embed)
}

/// Recall relevant items from a single space (optionally narrowed to one open
/// `thread_filter` conversation). Synchronously reconciles dropped records
/// before querying.
pub(crate) async fn recall_space(
  s: &Shared,
  space_id: SpaceId,
  space_name: &str,
  query: &str,
  thread_filter: Option<RecordHash>,
  limit: usize,
) -> Result<Vec<SpaceHit>> {
  let root = root(s);
  let path = cache_path(&root, space_id);
  let need_vecs = s.memory.available();

  // Snapshot visible items + FTS5 hits + author display names under the store lock.
  let (visible, titles, fts_hits, authors) = {
    let entry = s.spaces.entry(&root, space_id)?;
    let g = entry.lock().expect("space lock");
    let store = &g.store;
    let (visible, titles) = collect_visible(store)?;
    let fts_hits: BTreeSet<RecordHash> = store
      .search(query, limit * 4)
      .unwrap_or_default()
      .into_iter()
      .collect();
    let mut authors: HashMap<MemberId, String> = HashMap::new();
    for item in &visible {
      authors
        .entry(item.author)
        .or_insert_with(|| member_line(store, item.author).name);
    }
    (visible, titles, fts_hits, authors)
  };

  // Reconcile local cache synchronously (invalidating withdrawn/erased/removed).
  let tag = encoder_tag();
  let mut cache = load_cache(&path);
  let (mut dirty, to_embed) = reconcile_cache(&mut cache, &visible, need_vecs, &tag);

  // Embed any unembedded items outside the space lock using the shared Encoder.
  if !to_embed.is_empty() {
    for (rec, text) in to_embed {
      if let Some(v) = s.memory.embed(&text, false).await {
        if let Some(entry) = cache.entries.get_mut(&rec.0) {
          entry.encoder_tag = Some(tag.clone());
          entry.vec = Some(v);
          dirty = true;
        }
      } else {
        break;
      }
    }
  }
  if dirty {
    let _ = save_cache(&path, &cache);
  }

  let query_vec = if need_vecs {
    s.memory.embed(query, true).await
  } else {
    None
  };
  let query_tokens = tokenize(query);
  let query_lower = query.trim().to_ascii_lowercase();

  let mut scored: Vec<SpaceHit> = Vec::new();
  for item in &visible {
    if let Some(tf) = thread_filter
      && item.thread != Some(tf)
      && item.record != tf
    {
      continue;
    }

    // Arm 1: centered + raw-gated semantic similarity (if encoder available).
    let mut sem_score = 0.0f32;
    if let Some(qv) = &query_vec
      && let Some(ce) = cache.entries.get(&item.record.0)
      && ce.encoder_tag.as_deref() == Some(tag.as_str())
      && let Some(dv) = &ce.vec
      && let Some(score) = semantic_score(qv, dv)
    {
      sem_score = score;
    }

    // Arm 2: FTS5 + multi-word token match (works with zero models).
    let mut kw_score = 0.0f32;
    let text_lower = item.text.to_ascii_lowercase();
    let title_lower = item
      .thread
      .and_then(|t| titles.get(&t))
      .map(|t| t.to_ascii_lowercase())
      .unwrap_or_default();
    if fts_hits.contains(&item.record) {
      kw_score += 0.65;
    }
    if !query_lower.is_empty()
      && query_lower.len() >= 3
      && (text_lower.contains(&query_lower) || title_lower.contains(&query_lower))
    {
      kw_score += 0.5;
    }
    if !query_tokens.is_empty() {
      let matched = query_tokens
        .iter()
        .filter(|tok| text_lower.contains(tok.as_str()) || title_lower.contains(tok.as_str()))
        .count();
      let ratio = matched as f32 / query_tokens.len() as f32;
      if matched >= 2 || (query_tokens.len() <= 2 && matched >= 1) || ratio >= 0.5 {
        kw_score += 0.4 * ratio + 0.08 * (matched.min(5) as f32);
      }
    }

    let score = sem_score.max(kw_score) + 0.15 * sem_score.min(kw_score);
    if score <= 0.0 {
      continue;
    }

    let thread_title = item.thread.and_then(|t| titles.get(&t).cloned());
    let author_name = authors
      .get(&item.author)
      .cloned()
      .unwrap_or_else(|| item.author.to_string());

    scored.push(SpaceHit {
      space_name: space_name.to_owned(),
      record: item.record,
      thread: item.thread,
      thread_title,
      author_id: item.author,
      author_name,
      model: item.model.clone(),
      claimed_at: item.claimed_at,
      snippet: snippet_of(&item.text),
      score,
    });
  }

  scored.sort_by(|a, b| {
    b.score
      .partial_cmp(&a.score)
      .unwrap_or(std::cmp::Ordering::Equal)
      .then_with(|| b.claimed_at.cmp(&a.claimed_at))
  });
  scored.truncate(limit);
  Ok(scored)
}

/// Recall across ALL spaces joined on this node.
pub(crate) async fn recall_all(s: &Shared, query: &str, limit: usize) -> Result<Vec<SpaceHit>> {
  let root = root(s);
  let spaces = all(&root)?;
  let mut out = Vec::new();
  for (id, name) in spaces {
    if let Ok(hits) = recall_space(s, id, &name, query, None, limit).await {
      out.extend(hits);
    }
  }
  out.sort_by(|a, b| {
    b.score
      .partial_cmp(&a.score)
      .unwrap_or(std::cmp::Ordering::Equal)
      .then_with(|| b.claimed_at.cmp(&a.claimed_at))
  });
  out.truncate(limit);
  Ok(out)
}

/// Parses a `space:<space>` or `space:<space>/<thread_prefix>` recall scope.
pub(crate) async fn recall_by_scope(
  s: &Shared,
  targets: &[String],
  query: &str,
) -> Result<Vec<SpaceHit>> {
  let root = root(s);
  let mut out = Vec::new();
  let mut seen: BTreeSet<RecordHash> = BTreeSet::new();
  for target in targets {
    let what = target
      .trim()
      .strip_prefix("space:")
      .unwrap_or(target.trim());
    let (space_spec, thread_spec) = match what.rsplit_once('/') {
      Some((sp, th)) if th.len() >= MIN_PREFIX && th.bytes().all(|b| b.is_ascii_hexdigit()) => {
        (sp, Some(th))
      }
      _ => (what, None),
    };
    let (space_id, space_name) = resolve(&root, space_spec)?;
    let thread_filter = if let Some(th) = thread_spec {
      let entry = s.spaces.entry(&root, space_id)?;
      let g = entry.lock().expect("space lock");
      Some(record_of(&g.store, th)?)
    } else {
      None
    };
    for hit in recall_space(s, space_id, &space_name, query, thread_filter, MAX_HITS).await? {
      if seen.insert(hit.record) {
        out.push(hit);
      }
    }
  }
  out.sort_by(|a, b| {
    b.score
      .partial_cmp(&a.score)
      .unwrap_or(std::cmp::Ordering::Equal)
      .then_with(|| b.claimed_at.cmp(&a.claimed_at))
  });
  out.truncate(MAX_HITS);
  Ok(out)
}

/// Formats space recall hits for an agent, linking every hit back to its
/// `space:<space>/<thread>` conversation and tagging the contributor.
pub(crate) fn format_hits(hits: &[SpaceHit], header: &str) -> String {
  if hits.is_empty() {
    return String::new();
  }
  let mut out = String::new();
  if !header.is_empty() {
    out.push_str(header);
    out.push('\n');
  }
  for h in hits {
    let when = h
      .claimed_at
      .and_then(|t| Timestamp::from_second(t).ok())
      .map(|t| format!(" ({t})"))
      .unwrap_or_default();
    let who = match &h.model {
      Some(m) => format!("{} · {m}", h.author_name),
      None => h.author_name.clone(),
    };
    let short_author = &h.author_id.to_string()[..12];
    if let Some(thread) = h.thread {
      let t_short = &thread.to_string()[..12];
      let title = h
        .thread_title
        .as_deref()
        .map(|t| format!(" \"{t}\""))
        .unwrap_or_default();
      out.push_str(&format!(
        "- [space:{}/{t_short}]{title} — {who} ({short_author}){when}: {}\n",
        h.space_name, h.snippet
      ));
    } else {
      let r_short = &h.record.to_string()[..12];
      out.push_str(&format!(
        "- [space:{} record {r_short}] — {who} ({short_author}){when}: {}\n",
        h.space_name, h.snippet
      ));
    }
  }
  out.push_str(
    "Use `read_thread` with `space:<space>/<id>` to read a teammate's full conversation.\n",
  );
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn normalize(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 1e-12 {
      for x in &mut v {
        *x /= n;
      }
    }
    v
  }

  /// Finds a unit vector orthogonal to both `a` and `b` in high-dimensional space.
  fn ortho_unit(a: &[f32], b: &[f32], seed_idx: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; a.len()];
    v[seed_idx % a.len()] = 1.0;
    for basis in [a, b] {
      let bn = basis.iter().map(|x| x * x).sum::<f32>();
      if bn > 1e-12 {
        let proj = v.iter().zip(basis).map(|(x, y)| x * y).sum::<f32>() / bn;
        for (x, y) in v.iter_mut().zip(basis) {
          *x -= proj * y;
        }
      }
    }
    normalize(v)
  }

  #[test]
  fn anisotropic_cone_chaff_is_rejected_by_centered_gate() {
    let c = stitch_memory::center();
    let u1 = ortho_unit(&c.query_center, &c.doc_center, 0);
    let u2 = ortho_unit(&c.query_center, &u1, 1);

    // Unrelated query and doc sitting close to EmbeddingGemma 2's cone centers
    // with orthogonal centered components: high raw cosine (passes raw gate),
    // yet centered distance ~ 1.0 -> MUST be rejected!
    let q_chaff: Vec<f32> = c
      .query_center
      .iter()
      .zip(&u1)
      .map(|(cm, d)| cm + 0.15 * d)
      .collect();
    let d_chaff: Vec<f32> = c
      .doc_center
      .iter()
      .zip(&u2)
      .map(|(cm, d)| cm + 0.15 * d)
      .collect();
    let raw_cos = cosine(&q_chaff, &d_chaff).unwrap();
    assert!(
      1.0 - raw_cos <= stitch_memory::DELIBERATE_FLOOR_DISTANCE,
      "test setup must pass raw floor (got raw_cos={raw_cos})"
    );
    assert!(
      semantic_score(&q_chaff, &d_chaff).is_none(),
      "anisotropic chaff with high raw cosine must be rejected after centering"
    );

    // Correlated centered offset along the same direction -> MUST match!
    let d_match: Vec<f32> = c
      .doc_center
      .iter()
      .zip(&u1)
      .map(|(cm, d)| cm + 0.15 * d)
      .collect();
    let score = semantic_score(&q_chaff, &d_match).expect("aligned centered vector must match");
    assert!(
      score > 0.85,
      "expected high centered similarity, got {score}"
    );
  }

  #[test]
  fn real_encoder_matches_paraphrase_and_rejects_chaff() {
    let model_path = std::env::var_os("STITCH_EMBED_MODEL")
      .map(PathBuf::from)
      .or_else(|| {
        std::env::var_os("HOME").map(|h| {
          PathBuf::from(h)
            .join(".stitch/models")
            .join(stitch_memory::ModelFiles::MODEL)
        })
      });
    let Some(model_path) = model_path.filter(|p| p.is_file()) else {
      eprintln!("skipping real_encoder_matches_paraphrase_and_rejects_chaff: model not installed");
      return;
    };
    let files = stitch_memory::ModelFiles {
      model: model_path,
      projector: None,
    };
    let enc = stitch_memory::Encoder::new(files, false, false, 2048);

    let doc_arch = enc
      .document("We stopped recycling enemy objects because live timers fired after restart.")
      .expect("embed doc_arch");
    let doc_pet = enc
      .document("We adopted a golden retriever puppy from the animal shelter.")
      .expect("embed doc_pet");
    let chaff_texts = [
      "Send pls",
      "ok sounds good thanks",
      "Let's order pepperoni pizza for dinner tonight",
      "Clear skies and sunny weather in Tokyo tomorrow",
    ];
    let chaff_vecs: Vec<(&str, Vec<f32>)> = chaff_texts
      .iter()
      .map(|&t| (t, enc.document(t).expect("embed chaff")))
      .collect();

    // Zero-word-overlap paraphrase queries must match the intended docs.
    let q_arch = enc
      .query("why did the game crash when resetting a level")
      .expect("embed q_arch");
    let q_pet = enc
      .query("rescuing a dog from a shelter")
      .expect("embed q_pet");

    let s_arch =
      semantic_score(&q_arch, &doc_arch).expect("paraphrase must match architecture decision");
    let s_pet = semantic_score(&q_pet, &doc_pet).expect("paraphrase must match pet doc");
    assert!(s_arch >= 0.40, "arch score {s_arch}");
    assert!(s_pet >= 0.40, "pet score {s_pet}");

    // Cross-topic and chaff docs must be strictly rejected (0 false positives).
    assert!(
      semantic_score(&q_arch, &doc_pet).is_none(),
      "unrelated pet doc must not match architecture query"
    );
    assert!(
      semantic_score(&q_pet, &doc_arch).is_none(),
      "unrelated arch doc must not match pet query"
    );
    for (text, vec) in &chaff_vecs {
      assert!(
        semantic_score(&q_arch, vec).is_none(),
        "chaff {text:?} falsely matched q_arch (raw_cos={:?})",
        cosine(&q_arch, vec)
      );
      assert!(
        semantic_score(&q_pet, vec).is_none(),
        "chaff {text:?} falsely matched q_pet (raw_cos={:?})",
        cosine(&q_pet, vec)
      );
    }
  }
}
