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
/// Current encoder tag stored alongside cached vectors.
const ENCODER_TAG: &str = "embeddinggemma-2";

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
      && cur.is_none_or(|e| e.encoder_tag.as_deref() != Some(ENCODER_TAG) || e.vec.is_none())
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
  let mut cache = load_cache(&path);
  let (mut dirty, to_embed) = reconcile_cache(&mut cache, &visible, need_vecs);

  // Embed any unembedded items outside the space lock using the shared Encoder.
  if !to_embed.is_empty() {
    for (rec, text) in to_embed {
      if let Some(v) = s.memory.embed(&text, false).await {
        if let Some(entry) = cache.entries.get_mut(&rec.0) {
          entry.encoder_tag = Some(ENCODER_TAG.to_owned());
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

    // Arm 1: semantic similarity (if encoder available).
    let mut sem_score = 0.0f32;
    if let Some(qv) = &query_vec
      && let Some(ce) = cache.entries.get(&item.record.0)
      && ce.encoder_tag.as_deref() == Some(ENCODER_TAG)
      && let Some(dv) = &ce.vec
      && let Some(cos) = cosine(qv, dv)
    {
      let dist = 1.0 - cos;
      if dist <= stitch_memory::SEARCH_CENTERED_DISTANCE {
        sem_score = cos;
      }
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
