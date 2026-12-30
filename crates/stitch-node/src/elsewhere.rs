//! A thread the user had run on another node (design §2.7, "Continue on
//! another node"): a chat typed into it here is passed on to that node as
//! an assignment (`chat = true`, `interject = true`: woven into the loop
//! running there, else a turn of its own), and this node follows that
//! turn live (`Question::Follow`, a long poll on its `live::Live`),
//! streaming it to the client as a chat here would stream, until it ends;
//! then the thread is synced from there, so the transcript has it. The
//! phone becomes a remote for a thread that runs on the Linux box. A room's
//! round run by another node (design §2.27) is followed the same way, its
//! messages passed on in a form of their own (`weave::forward_round`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use stitch_records::RecordId;
use tokio::sync::{Notify, mpsc, watch};

use crate::api::Reply;
use crate::chat::{self, ChatContext};
use crate::live::{Followed, LiveEvent};
use crate::node::{Question, Shared};
use crate::{Error, Result};

/// How long the node that runs it holds a follower's question when
/// nothing comes.
const HOLD: Duration = Duration::from_secs(20);
/// How long reaching it may take.
const CONNECT: Duration = Duration::from_secs(8);
/// How long a message may wait to be taken there before the chat ends
/// saying so (it is taken all the same, once that node has it).
const UNTAKEN: Duration = Duration::from_secs(60);
/// Asks in a row that may fail before the chat ends (the turn goes on
/// there).
const TRIES: usize = 3;

/// Why a question was not answered.
enum Unasked {
  /// Not reached (offline, asleep, no address).
  Unreachable,
  /// A node from before the question.
  Unknown,
  Failed(String),
}

/// Asks peer `node` a question, reaching it within `CONNECT`.
async fn ask(s: &Arc<Shared>, node: &str, q: &Question) -> std::result::Result<Reply, Unasked> {
  ask_how(s, node, q, None).await
}

/// Asks peer `node` a question (`ask`), its failure said as text.
pub(crate) async fn ask_peer(
  s: &Arc<Shared>,
  node: &str,
  q: &Question,
) -> std::result::Result<Reply, String> {
  ask(s, node, q).await.map_err(|e| match e {
    Unasked::Unreachable => format!("{node} could not be reached"),
    Unasked::Unknown => format!("{node} runs a build from before this question"),
    Unasked::Failed(e) => format!("{node}: {e}"),
  })
}

/// How long a question that may be asked twice waits for its answer on a
/// kept connection before it is asked again on a fresh one.
const QUICK_REPLY: Duration = Duration::from_secs(6);

/// Asks peer `node` a question, reaching it within `CONNECT`; `again`: one
/// that may be asked twice and is answered at once, its answer waited for
/// that long on a kept connection before a fresh one is dialed.
async fn ask_how(
  s: &Arc<Shared>,
  node: &str,
  q: &Question,
  again: Option<Duration>,
) -> std::result::Result<Reply, Unasked> {
  let state = s.state().clone();
  let name = node.to_owned();
  let peer = tokio::task::spawn_blocking(move || state.find_peer(&name))
    .await
    .ok()
    .and_then(|r| r.ok())
    .flatten()
    .ok_or(Unasked::Unreachable)?;
  let addr = peer.addr().map_err(|_| Unasked::Unreachable)?;
  let net = s.net().ok_or(Unasked::Unreachable)?;
  let question = postcard::to_stdvec(q).map_err(|e| Unasked::Failed(e.to_string()))?;
  let asked = match again {
    None => net.ask_within(addr, question, CONNECT).await,
    Some(reply) => net.ask_again_within(addr, question, CONNECT, reply).await,
  }
  .map_err(|e| match e {
    stitch_net::AskError::Unreachable(_) => Unasked::Unreachable,
    stitch_net::AskError::Failed(e) => Unasked::Failed(e.to_string()),
  })?;
  match postcard::from_bytes::<Reply>(&asked) {
    Ok(Reply::Error(e)) if e.starts_with("a question this node does not know") => {
      Err(Unasked::Unknown)
    }
    Ok(r) => Ok(r),
    Err(e) => Err(Unasked::Failed(format!("{UNREADABLE}: {e}"))),
  }
}

/// Why a peer's answer was not read: it does not decode as a `Reply`.
const UNREADABLE: &str = "an answer this build cannot read (another build?)";

async fn follow(
  s: &Arc<Shared>,
  node: &str,
  thread: &RecordId,
  after: Option<u64>,
  assignment: Option<&RecordId>,
) -> std::result::Result<Followed, Unasked> {
  let q = Question::Follow {
    thread: thread.to_string(),
    after,
    assignment: assignment.map(|a| a.to_string()),
  };
  match ask(s, node, &q).await? {
    Reply::Lines(lines) => lines
      .first()
      .and_then(|l| serde_json::from_str(l).ok())
      .ok_or_else(|| Unasked::Failed("an answer it could not read".into())),
    Reply::Error(e) => Err(Unasked::Failed(e)),
    other => Err(Unasked::Failed(format!("unexpected answer: {other:?}"))),
  }
}

/// A follower's question, answered (`Question::Follow`): what came since
/// `after`, gathered for a moment once something came, so a streaming
/// turn is not asked for once per token.
pub(crate) async fn answer_follow(
  s: &Arc<Shared>,
  thread: &str,
  after: Option<u64>,
  assignment: Option<&str>,
) -> Reply {
  let f = follow_here(s, thread, after, assignment).await;
  Reply::Lines(vec![serde_json::to_string(&f).unwrap_or_default()])
}

/// `answer_follow` as the `Followed` itself (the web client's WebSocket
/// streams it, `apps::ws`).
pub(crate) async fn follow_here(
  s: &Arc<Shared>,
  thread: &str,
  after: Option<u64>,
  assignment: Option<&str>,
) -> Followed {
  if assignment.is_some_and(|a| crate::rooms::round_over(s, a)) {
    // A room's round this node took before it restarted: nothing comes.
    let mut f = s.live.follow(thread, after, None, Duration::ZERO).await;
    (f.taken, f.done) = (true, true);
    return f;
  }
  let mut f = s.live.follow(thread, after, assignment, HOLD).await;
  if after.is_some() && !f.events.is_empty() && !f.done {
    tokio::time::sleep(Duration::from_millis(200)).await;
    f = s
      .live
      .follow(thread, after, assignment, Duration::ZERO)
      .await;
  }
  f
}

/// The step `thread`'s loop runs the calls of here now
/// (`chat::step_in_flight`, this process's loops only).
fn in_flight_here(s: &Shared, thread: &RecordId) -> Option<chat::StepInFlight> {
  chat::step_in_flight(&s.state().index, thread, Some(std::process::id()))
}

fn in_flight_lines(step: Option<chat::StepInFlight>) -> Reply {
  Reply::Lines(
    step
      .and_then(|s| serde_json::to_string(&s).ok())
      .into_iter()
      .collect(),
  )
}

/// `Request::InFlight`: the step whose calls run now on `thread`, read
/// here, else asked of the node that runs the thread (`weave::runner`);
/// none when that node is not reached, or is from before the question.
pub(crate) async fn in_flight(s: &Arc<Shared>, thread: &str) -> Result<Reply> {
  // A thread compacted into another runs as that one.
  let t = crate::fork::current(s, &thread.parse()?);
  if let Some(step) = in_flight_here(s, &t) {
    return Ok(in_flight_lines(Some(step)));
  }
  let started_on = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .record(&t)
    .ok()
    .flatten()
    .map(|r| r.node.to_string());
  let Some(started_on) = started_on else {
    return Ok(in_flight_lines(None));
  };
  let runner = crate::weave::runner(s, &t, &started_on);
  if runner == s.state().node.as_str() {
    return Ok(in_flight_lines(None));
  }
  // Clients ask every few seconds while a thread is open: its node is
  // asked again soon only while a call runs there.
  let now = std::time::Instant::now();
  if IN_FLIGHT_ASKED
    .lock()
    .expect("in-flight lock")
    .get(thread)
    .is_some_and(|until| now < *until)
  {
    return Ok(in_flight_lines(None));
  }
  let (reply, quiet) = match ask(s, &runner, &Question::InFlight(t.to_string())).await {
    Ok(Reply::Lines(lines)) if !lines.is_empty() => (Reply::Lines(lines), Duration::ZERO),
    Ok(_) => (in_flight_lines(None), IN_FLIGHT_NONE),
    Err(_) => (in_flight_lines(None), IN_FLIGHT_UNREACHED),
  };
  let mut asked = IN_FLIGHT_ASKED.lock().expect("in-flight lock");
  asked.retain(|_, until| now < *until);
  if !quiet.is_zero() {
    asked.insert(thread.to_owned(), now + quiet);
  }
  Ok(reply)
}

/// When each thread's node may be asked again for its call in flight,
/// after it had none or was not reached.
static IN_FLIGHT_ASKED: std::sync::LazyLock<
  std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(Default::default);
/// How long a thread whose node said no call runs is not asked again.
const IN_FLIGHT_NONE: Duration = Duration::from_secs(8);
/// How long one whose node was not reached is not asked again.
const IN_FLIGHT_UNREACHED: Duration = Duration::from_secs(60);

/// A peer's `Question::InFlight`, answered from this node's loops.
pub(crate) fn answer_in_flight(s: &Shared, thread: &str) -> Reply {
  in_flight_lines(
    thread
      .parse::<RecordId>()
      .ok()
      .and_then(|t| in_flight_here(s, &t)),
  )
}

/// How often peers are asked what is active there while live views watch.
const PEER_POLL_EVERY: Duration = Duration::from_secs(3);
/// A peer sample older than this is treated as gone so an offline or crashed
/// node never leaves a permanent ghost.
const PEER_STALE: Duration = Duration::from_secs(20);
/// Longest wait for one peer's `Question::Working` answer.
const PEER_ASK_TIMEOUT: Duration = Duration::from_secs(2);
/// Backoff for a peer whose build predates `Question::Working`.
const PEER_UNKNOWN_BACKOFF: Duration = Duration::from_secs(300);
/// Initial backoff after an unreachable peer, doubling up to `PEER_MISS_MAX`.
const PEER_MISS_BASE: Duration = Duration::from_secs(5);
const PEER_MISS_MAX: Duration = Duration::from_secs(30);
/// Short cache for this node's own `Question::Working` answer so concurrent
/// peer polls share one snapshot without re-reading SQLite.
const LOCAL_SNAPSHOT_TTL: Duration = Duration::from_millis(500);
/// Upper bounds for tool call strings sent over `Question::Working`.
const CALL_HEADLINE_MAX: usize = 160;
const CALL_SUMMARY_MAX: usize = 240;

fn default_true() -> bool {
  true
}

fn is_true(v: &bool) -> bool {
  *v
}

fn is_zero(v: &usize) -> bool {
  *v == 0
}

fn clip_wire(text: &str, max_chars: usize) -> String {
  match text.char_indices().nth(max_chars) {
    Some((i, _)) => format!("{}…", &text[..i]),
    None => text.to_owned(),
  }
}

/// Running tool call on a peer (`Question::Working`), matching
/// `apps::live::running_call`'s fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkingCall {
  pub id: String,
  pub name: String,
  pub headline: String,
  pub summary: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub since: Option<String>,
}

/// One thread, room or queued turn currently active in memory on a peer
/// (`Question::Working`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkingEntry {
  pub thread: String,
  #[serde(default = "default_true", skip_serializing_if = "is_true")]
  pub running: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub starting: bool,
  #[serde(default, skip_serializing_if = "is_zero")]
  pub queued: usize,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub room: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub room_turn: bool,
  /// True when this peer itself executes the thread's loop (or hosts the room's
  /// feed), as opposed to merely tracking a participant speaking on a third node.
  #[serde(default = "default_true", skip_serializing_if = "is_true")]
  pub loop_here: bool,
  /// Sequence number of the active turn's `Started` event in this peer's `Live`
  /// feed, so a remote follower attaching mid-turn can replay from its start.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub turn_start: Option<u64>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub in_flight: Option<WorkingCall>,
}

/// Compact per-thread remote liveness signature used by `apps::live::marks` and
/// `apps::feed` so flag or tool-call changes dirty rows even while membership
/// stays the same.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct WorkingSig {
  pub running: bool,
  pub starting: bool,
  pub queued: usize,
  pub room: bool,
  pub room_turn: bool,
  pub in_flight_id: Option<String>,
}

/// A peer's `Question::Working`, answered from this node's in-memory active
/// loops, rooms and queued turns. Never fans out.
pub(crate) async fn answer_working(s: &Arc<Shared>) -> Reply {
  fn entry_for(map: &mut BTreeMap<String, WorkingEntry>, id: String) -> &mut WorkingEntry {
    map.entry(id.clone()).or_insert_with(|| WorkingEntry {
      thread: id,
      running: false,
      starting: false,
      queued: 0,
      room: false,
      room_turn: false,
      loop_here: false,
      turn_start: None,
      in_flight: None,
    })
  }
  let mut by_id: BTreeMap<String, WorkingEntry> = BTreeMap::new();
  for id in s
    .detached
    .steers
    .lock()
    .expect("steers lock")
    .keys()
    .cloned()
    .collect::<Vec<_>>()
  {
    let e = entry_for(&mut by_id, id);
    e.running = true;
    e.loop_here = true;
  }
  for id in s
    .detached
    .starting
    .lock()
    .expect("starting lock")
    .keys()
    .cloned()
    .collect::<Vec<_>>()
  {
    let e = entry_for(&mut by_id, id);
    e.starting = true;
    e.loop_here = true;
  }
  let (rooms, speaking) = s.rooms.active();
  for id in rooms {
    let e = entry_for(&mut by_id, id);
    e.room = true;
    e.running = true;
    e.loop_here = true;
  }
  for id in speaking {
    let e = entry_for(&mut by_id, id);
    e.room_turn = true;
    e.running = true;
  }
  for (id, st, turn_start) in s.live.active() {
    let e = entry_for(&mut by_id, id);
    if st.running {
      e.running = true;
    }
    if st.queued > e.queued {
      e.queued = st.queued;
    }
    e.loop_here = true;
    if e.turn_start.is_none() {
      e.turn_start = turn_start;
    }
  }
  // Cache key covers the exact in-memory active state (so a turn starting or
  // ending is reflected immediately while concurrent pollers share SQLite
  // tool-call lookups for up to `LOCAL_SNAPSHOT_TTL`).
  let state_key: Vec<WorkingEntry> = by_id.values().cloned().collect();
  {
    let cache = s
      .remote_working
      .local_snapshot
      .lock()
      .expect("local_snapshot lock");
    if let Some((at, prev_key, json)) = cache.as_ref()
      && at.elapsed() < LOCAL_SNAPSHOT_TTL
      && *prev_key == state_key
    {
      return Reply::Lines(vec![json.clone()]);
    }
  }
  let call_ids: Vec<String> = by_id
    .iter()
    .filter(|(_, e)| e.loop_here)
    .map(|(id, _)| id.clone())
    .collect();
  if !call_ids.is_empty() {
    let s_bg = s.clone();
    let calls: Vec<(String, WorkingCall)> = tokio::task::spawn_blocking(move || {
      call_ids
        .into_iter()
        .filter_map(|id| {
          let c = crate::apps::live::running_call_local(&s_bg, &id)?;
          Some((
            id,
            WorkingCall {
              id: c.id.clone(),
              name: c.name.clone(),
              headline: clip_wire(&c.headline(), CALL_HEADLINE_MAX),
              summary: clip_wire(&c.summary, CALL_SUMMARY_MAX),
              since: c.since.map(|t| t.to_string()),
            },
          ))
        })
        .collect()
    })
    .await
    .unwrap_or_default();
    for (id, call) in calls {
      if let Some(e) = by_id.get_mut(&id) {
        e.in_flight = Some(call);
      }
    }
  }
  let list: Vec<WorkingEntry> = by_id.into_values().collect();
  let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
  *s.remote_working
    .local_snapshot
    .lock()
    .expect("local_snapshot lock") = Some((Instant::now(), state_key, json.clone()));
  Reply::Lines(vec![json])
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PollMode {
  /// Respect both backoff (`skip_until`) and the 3 s freshness window.
  IfStale,
  /// Respect backoff (`skip_until`), bypass the 3 s freshness window.
  ForceReachable,
  /// Bypass unreachable backoff and freshness; still respect `unknown` backoff.
  #[cfg(not(mobile))]
  ForceAll,
}

#[derive(Default)]
struct PeerState {
  sampled: Option<(Instant, Vec<WorkingEntry>)>,
  /// True when the last notification saw non-empty entries for this peer, so
  /// crossing `PEER_STALE` triggers a single idle notification.
  had_active: bool,
  skip_until: Option<Instant>,
  unknown: bool,
  misses: u32,
  /// Active single-flight poll for this peer (at most one RPC at a time).
  in_flight: Option<Arc<watch::Sender<bool>>>,
  /// Strongest forced refresh mode requested while `in_flight` was running.
  again: Option<PollMode>,
}

impl PeerState {
  fn fresh_entries(&self, now: Instant) -> Option<&[WorkingEntry]> {
    let (at, entries) = self.sampled.as_ref()?;
    (now.saturating_duration_since(*at) < PEER_STALE).then_some(entries.as_slice())
  }

  fn needs_poll(&self, now: Instant, mode: PollMode) -> bool {
    if let Some(until) = self.skip_until
      && now < until
    {
      #[cfg(not(mobile))]
      if matches!(mode, PollMode::ForceAll) && !self.unknown {
        return true;
      }
      return false;
    }
    match mode {
      PollMode::IfStale => self
        .sampled
        .as_ref()
        .is_none_or(|(at, _)| now.saturating_duration_since(*at) >= PEER_POLL_EVERY),
      PollMode::ForceReachable => true,
      #[cfg(not(mobile))]
      PollMode::ForceAll => true,
    }
  }
}

/// Merges entries for one thread across multiple fresh peers (e.g. a room host
/// advertising `room_turn` and a third node executing the participant's loop)
/// and deterministically selects the executor peer.
fn merge_peer_entries(mut matches: Vec<(&str, &WorkingEntry)>) -> Option<(String, WorkingEntry)> {
  if matches.is_empty() {
    return None;
  }
  matches.sort_by_key(|(peer, _)| *peer);
  let (chosen_peer, chosen_entry) = matches
    .iter()
    .copied()
    .find(|(_, e)| e.loop_here && e.in_flight.is_some())
    .or_else(|| matches.iter().copied().find(|(_, e)| e.loop_here))
    .or_else(|| matches.iter().copied().find(|(_, e)| e.room))
    .unwrap_or(matches[0]);
  let mut merged = WorkingEntry {
    thread: chosen_entry.thread.clone(),
    running: false,
    starting: false,
    queued: 0,
    room: false,
    room_turn: false,
    loop_here: false,
    turn_start: chosen_entry
      .loop_here
      .then_some(chosen_entry.turn_start)
      .flatten(),
    in_flight: chosen_entry.in_flight.clone(),
  };
  for (_, e) in &matches {
    merged.running |= e.running;
    merged.starting |= e.starting;
    merged.queued = merged.queued.max(e.queued);
    merged.room |= e.room;
    merged.room_turn |= e.room_turn;
    merged.loop_here |= e.loop_here;
    if merged.in_flight.is_none() && e.in_flight.is_some() {
      merged.in_flight = e.in_flight.clone();
    }
  }
  Some((chosen_peer.to_owned(), merged))
}

/// Whether `entry` from a peer still makes `thread` effectively working here:
/// rooms and room turns always apply; an ordinary non-room entry must not
/// override a detached thread that has already closed or reported.
pub(crate) fn is_effective_with_index(
  index: &stitch_store::Index,
  thread: &str,
  entry: &WorkingEntry,
) -> bool {
  if entry.room || entry.room_turn {
    return true;
  }
  let Ok(id) = thread.parse::<RecordId>() else {
    return true;
  };
  let Some(rec) = index.record(&id).ok().flatten() else {
    return true;
  };
  matches!(
    crate::chat::detached_state(index, &rec)
      .ok()
      .flatten()
      .as_deref(),
    None | Some("running")
  )
}

/// Centralized remote-working lookup that filters out stale non-room entries
/// for already-reported/ended detached threads.
pub(crate) fn effective_remote_working(s: &Shared, thread: &str) -> Option<(String, WorkingEntry)> {
  let (peer, entry) = s.remote_working.get(thread)?;
  if entry.room || entry.room_turn {
    return Some((peer, entry));
  }
  let index = s.state().index.lock().expect("index lock");
  is_effective_with_index(&index, thread, &entry).then_some((peer, entry))
}

/// Cached in-memory active turns and rooms on peer nodes (`Question::Working`),
/// so remote rooms, room participants and 1:1 chats read as working in lists,
/// headers, dashboards and room info without writing permanent sync records.
#[derive(Default)]
pub(crate) struct PeerWorking {
  by_peer: Mutex<HashMap<String, PeerState>>,
  local_snapshot: Mutex<Option<(Instant, Vec<WorkingEntry>, String)>>,
  changed: Notify,
}

impl PeerWorking {
  /// The deterministically chosen executor peer and merged entry for `thread`
  /// across all fresh peer samples.
  pub(crate) fn get(&self, thread: &str) -> Option<(String, WorkingEntry)> {
    let now = Instant::now();
    let by_peer = self.by_peer.lock().expect("remote_working lock");
    let matches: Vec<(&str, &WorkingEntry)> = by_peer
      .iter()
      .filter_map(|(peer, st)| {
        let entries = st.fresh_entries(now)?;
        let e = entries.iter().find(|e| e.thread == thread)?;
        Some((peer.as_str(), e))
      })
      .collect();
    merge_peer_entries(matches)
  }

  #[cfg(test)]
  pub(crate) fn is_running(&self, thread: &str) -> bool {
    let now = Instant::now();
    let by_peer = self.by_peer.lock().expect("remote_working lock");
    by_peer.values().any(|st| {
      st.fresh_entries(now)
        .is_some_and(|entries| entries.iter().any(|e| e.thread == thread))
    })
  }

  pub(crate) fn is_room_running(&self, room: &str) -> bool {
    let now = Instant::now();
    let by_peer = self.by_peer.lock().expect("remote_working lock");
    by_peer.values().any(|st| {
      st.fresh_entries(now).is_some_and(|entries| {
        entries
          .iter()
          .any(|e| e.thread == room && (e.room || e.running))
      })
    })
  }

  #[cfg(test)]
  pub(crate) fn in_flight(&self, thread: &str) -> Option<WorkingCall> {
    self.get(thread).and_then(|(_, e)| e.in_flight)
  }

  /// Merged entries across all fresh peers, keyed by thread ID.
  pub(crate) fn all_merged(&self) -> BTreeMap<String, (String, WorkingEntry)> {
    let now = Instant::now();
    let by_peer = self.by_peer.lock().expect("remote_working lock");
    let mut grouped: BTreeMap<&str, Vec<(&str, &WorkingEntry)>> = BTreeMap::new();
    for (peer, st) in by_peer.iter() {
      if let Some(entries) = st.fresh_entries(now) {
        for e in entries {
          grouped
            .entry(e.thread.as_str())
            .or_default()
            .push((peer.as_str(), e));
        }
      }
    }
    grouped
      .into_iter()
      .filter_map(|(id, matches)| merge_peer_entries(matches).map(|v| (id.to_owned(), v)))
      .collect()
  }

  #[cfg(test)]
  pub(crate) fn active_ids(&self) -> Vec<String> {
    self.all_merged().into_keys().collect()
  }

  /// Per-thread effective liveness signatures for `apps::feed` and `apps::live::marks`.
  pub(crate) fn signatures(&self) -> BTreeMap<String, WorkingSig> {
    self
      .all_merged()
      .into_iter()
      .map(|(id, (_, e))| {
        (
          id,
          WorkingSig {
            running: e.running,
            starting: e.starting,
            queued: e.queued,
            room: e.room,
            room_turn: e.room_turn,
            in_flight_id: e.in_flight.map(|c| c.id),
          },
        )
      })
      .collect()
  }

  /// Hashable summary of remote active threads, flags and tool call IDs for
  /// `apps::live::marks`.
  pub(crate) fn mark_key(&self) -> Vec<(String, WorkingSig)> {
    self.signatures().into_iter().collect()
  }

  pub(crate) fn has_any(&self) -> bool {
    let now = Instant::now();
    let by_peer = self.by_peer.lock().expect("remote_working lock");
    by_peer
      .values()
      .any(|st| st.fresh_entries(now).is_some_and(|e| !e.is_empty()))
  }

  #[cfg(not(mobile))]
  pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
    self.changed.notified()
  }

  /// Drops any peer snapshots that aged past `PEER_STALE` and notifies
  /// listeners once so dashboards and open sockets flip back to idle.
  pub(crate) fn evict_stale(&self, s: &Shared) {
    let now = Instant::now();
    let evicted = {
      let mut by_peer = self.by_peer.lock().expect("remote_working lock");
      let mut any = false;
      for st in by_peer.values_mut() {
        if st.had_active && st.fresh_entries(now).is_none() {
          st.sampled = None;
          st.had_active = false;
          any = true;
        }
      }
      any
    };
    if evicted {
      self.changed.notify_waiters();
      s.apps.live.bump(&["threads"]);
    }
  }

  /// Clears unreachable backoff for one peer that just synced successfully.
  pub(crate) fn peer_reached(&self, peer: &str) {
    let mut by_peer = self.by_peer.lock().expect("remote_working lock");
    if let Some(st) = by_peer.get_mut(peer)
      && !st.unknown
    {
      st.skip_until = None;
      st.misses = 0;
    }
  }

  fn record_ok(&self, s: &Shared, peer: &str, entries: Vec<WorkingEntry>) {
    let now = Instant::now();
    let moved = {
      let mut by_peer = self.by_peer.lock().expect("remote_working lock");
      let st = by_peer.entry(peer.to_owned()).or_default();
      let prev = st.fresh_entries(now).unwrap_or(&[]);
      let moved = prev != entries.as_slice() || (st.had_active && entries.is_empty());
      st.had_active = !entries.is_empty();
      st.sampled = Some((now, entries));
      st.skip_until = None;
      st.unknown = false;
      st.misses = 0;
      moved
    };
    if moved {
      self.changed.notify_waiters();
      s.apps.live.bump(&["threads"]);
    }
  }

  fn record_unknown(&self, s: &Shared, peer: &str) {
    let now = Instant::now();
    let moved = {
      let mut by_peer = self.by_peer.lock().expect("remote_working lock");
      let st = by_peer.entry(peer.to_owned()).or_default();
      let moved = st.had_active || st.fresh_entries(now).is_some_and(|e| !e.is_empty());
      st.sampled = None;
      st.had_active = false;
      st.unknown = true;
      st.skip_until = Some(now + PEER_UNKNOWN_BACKOFF);
      moved
    };
    if moved {
      self.changed.notify_waiters();
      s.apps.live.bump(&["threads"]);
    }
  }

  fn record_miss(&self, s: &Shared, peer: &str) {
    let now = Instant::now();
    let expired = {
      let mut by_peer = self.by_peer.lock().expect("remote_working lock");
      let st = by_peer.entry(peer.to_owned()).or_default();
      st.misses = st.misses.saturating_add(1);
      let shift = st.misses.saturating_sub(1).min(4);
      let backoff = (PEER_MISS_BASE * (1u32 << shift)).min(PEER_MISS_MAX);
      st.skip_until = Some(now + backoff);
      // Drop expired sample so listeners notice if it aged out.
      if st.had_active && st.fresh_entries(now).is_none() {
        st.sampled = None;
        st.had_active = false;
        true
      } else {
        false
      }
    };
    if expired {
      self.changed.notify_waiters();
      s.apps.live.bump(&["threads"]);
    }
  }

  /// Ensures at most one poll runs at a time for `peer`. Returns a receiver
  /// that flips to `true` when the active poll completes (or `None` if `peer`
  /// is already fresh or backed off).
  fn ensure_peer_poll(
    &self,
    s: &Arc<Shared>,
    peer: &str,
    mode: PollMode,
  ) -> Option<watch::Receiver<bool>> {
    if s.net().is_none() || peer == s.state().node.as_str() {
      return None;
    }
    let now = Instant::now();
    let (tx, spawn) = {
      let mut by_peer = self.by_peer.lock().expect("remote_working lock");
      let st = by_peer.entry(peer.to_owned()).or_default();
      if let Some(tx) = &st.in_flight {
        if mode != PollMode::IfStale {
          st.again = Some(st.again.map_or(mode, |prev| prev.max(mode)));
        }
        (tx.clone(), false)
      } else if !st.needs_poll(now, mode) {
        return None;
      } else {
        let (tx, _) = watch::channel(false);
        let tx = Arc::new(tx);
        st.in_flight = Some(tx.clone());
        st.again = None;
        (tx, true)
      }
    };
    let rx = tx.subscribe();
    if spawn {
      let s = s.clone();
      let peer = peer.to_owned();
      tokio::spawn(async move {
        struct Guard {
          s: Arc<Shared>,
          peer: String,
          tx: Arc<watch::Sender<bool>>,
        }
        impl Drop for Guard {
          fn drop(&mut self) {
            let mut by_peer = self
              .s
              .remote_working
              .by_peer
              .lock()
              .expect("remote_working lock");
            if let Some(st) = by_peer.get_mut(&self.peer)
              && st
                .in_flight
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.tx))
            {
              st.in_flight = None;
              st.again = None;
            }
            let _ = self.tx.send(true);
          }
        }
        let guard = Guard {
          s: s.clone(),
          peer: peer.clone(),
          tx: tx.clone(),
        };
        loop {
          poll_one_peer(&s, &peer).await;
          let repeat = {
            let mut by_peer = s
              .remote_working
              .by_peer
              .lock()
              .expect("remote_working lock");
            let st = by_peer.entry(peer.clone()).or_default();
            if let Some(next_mode) = st.again.take()
              && st.needs_poll(Instant::now(), next_mode)
            {
              true
            } else {
              // Atomically clear `in_flight` under the same lock so no
              // concurrent `again` request can be lost before `Guard::drop`.
              if st
                .in_flight
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &tx))
              {
                st.in_flight = None;
              }
              let _ = tx.send(true);
              false
            }
          };
          if !repeat {
            break;
          }
        }
        drop(guard);
      });
    }
    Some(rx)
  }

  /// Starts a non-blocking sweep of due peers (and evicts any expired samples).
  /// With `force = true`, bypasses the 3 s freshness window for reachable peers
  /// without disturbing unreachable or `unknown` backoff.
  pub(crate) fn poll_background(&self, s: &Arc<Shared>, force: bool) {
    self.evict_stale(s);
    if s.net().is_none() {
      return;
    }
    let s = s.clone();
    let mode = if force {
      PollMode::ForceReachable
    } else {
      PollMode::IfStale
    };
    tokio::spawn(async move {
      let peers = crate::node::known_peers(&s).await;
      for p in peers {
        let _ = s.remote_working.ensure_peer_poll(&s, &p.name, mode);
      }
    });
  }

  /// Refreshes remote working state if stale, waiting up to `wait` so fast
  /// peers are included immediately without cancelling polls or stalling on
  /// offline ones.
  pub(crate) async fn refresh_if_stale(&self, s: &Arc<Shared>, wait: Duration) {
    self.evict_stale(s);
    if s.net().is_none() {
      return;
    }
    let peers = crate::node::known_peers(s).await;
    let waiters: Vec<watch::Receiver<bool>> = peers
      .into_iter()
      .filter_map(|p| self.ensure_peer_poll(s, &p.name, PollMode::IfStale))
      .collect();
    if waiters.is_empty() {
      return;
    }
    let all = futures_util::future::join_all(waiters.into_iter().map(|mut rx| async move {
      let _ = rx.wait_for(|&done| done).await;
    }));
    let _ = tokio::time::timeout(wait, all).await;
  }

  /// Refreshes one peer if its sample is stale, waiting up to `wait` without
  /// cancelling the underlying poll.
  pub(crate) async fn refresh_peer_if_stale(&self, s: &Arc<Shared>, peer: &str, wait: Duration) {
    self.evict_stale(s);
    if let Some(mut rx) = self.ensure_peer_poll(s, peer, PollMode::IfStale) {
      let _ = tokio::time::timeout(wait, rx.wait_for(|&done| done)).await;
    }
  }

  /// Polls a single peer right now in the background (e.g. once a remote
  /// follow sees a turn end), coalescing with any in-flight poll for that peer.
  #[cfg(not(mobile))]
  pub(crate) fn poll_peer_now(&self, s: &Arc<Shared>, peer: &str) {
    let _ = self.ensure_peer_poll(s, peer, PollMode::ForceAll);
  }

  /// After a sync brings new records from peers, re-poll reachable peers if
  /// any client is listening or remote active turns were cached. Unreachable
  /// backoff is cleared only per synced peer (`peer_reached`).
  pub(crate) fn after_sync(&self, s: &Arc<Shared>) {
    self.evict_stale(s);
    if s.apps.live.has_listeners() || self.has_any() {
      self.poll_background(s, true);
    }
  }

  #[cfg(test)]
  pub(crate) fn test_set(&self, peer: &str, entries: Vec<WorkingEntry>) {
    let had_active = !entries.is_empty();
    let mut by_peer = self.by_peer.lock().expect("remote_working lock");
    by_peer.insert(
      peer.to_owned(),
      PeerState {
        sampled: Some((Instant::now(), entries)),
        had_active,
        skip_until: None,
        unknown: false,
        misses: 0,
        in_flight: None,
        again: None,
      },
    );
    self.changed.notify_waiters();
  }
}

fn parse_working_reply(reply: Reply) -> Option<Vec<WorkingEntry>> {
  let Reply::Lines(lines) = reply else {
    return None;
  };
  let line = lines.first()?;
  serde_json::from_str::<Vec<WorkingEntry>>(line).ok()
}

async fn poll_one_peer(s: &Arc<Shared>, peer: &str) {
  match tokio::time::timeout(PEER_ASK_TIMEOUT, ask(s, peer, &Question::Working)).await {
    Ok(Ok(reply)) => match parse_working_reply(reply) {
      Some(entries) => s.remote_working.record_ok(s, peer, entries),
      None => s.remote_working.record_miss(s, peer),
    },
    Ok(Err(Unasked::Unknown)) => s.remote_working.record_unknown(s, peer),
    _ => s.remote_working.record_miss(s, peer),
  }
}

/// Follows a thread's live feed on peer `node` (`Question::Follow`), used by
/// the web client's WebSocket while a remote turn runs.
#[cfg(not(mobile))]
pub(crate) async fn follow_peer(
  s: &Arc<Shared>,
  node: &str,
  thread: &RecordId,
  after: Option<u64>,
) -> Option<Followed> {
  tokio::time::timeout(
    CONNECT + HOLD + CONNECT,
    follow(s, node, thread, after, None),
  )
  .await
  .ok()?
  .ok()
}

/// An action button another node offered (design §2.30): pressed there,
/// where its call runs (`Question::Press`), the answer waited for however
/// long the call takes (its approvals included).
pub(crate) async fn press(
  s: &Arc<Shared>,
  node: &str,
  thread: &RecordId,
  set: &str,
  item: usize,
) -> Result<crate::actions::Pressed> {
  let q = Question::Press {
    thread: thread.to_string(),
    set: set.to_owned(),
    item: item as u32,
  };
  match ask(s, node, &q).await {
    Ok(Reply::Lines(l)) if !l.is_empty() => {
      serde_json::from_str(&l[0]).map_err(|e| Error::Config(format!("{node}: {e}")))
    }
    Ok(Reply::Error(e)) => Err(Error::Config(e)),
    Ok(_) => Err(Error::Config(format!(
      "{node} answered the press with nothing"
    ))),
    Err(Unasked::Unreachable) => Err(Error::Config(format!(
      "these buttons run on {node}, which is not reachable now"
    ))),
    Err(Unasked::Unknown) => Err(Error::Config(format!(
      "these buttons run on {node}, whose Stitch is too old to press them"
    ))),
    Err(Unasked::Failed(e)) => Err(Error::Config(format!("{node}: {e}"))),
  }
}

/// Tells peer `node` how a call it rang went (`Question::Ring`).
pub(crate) async fn ring_outcome(
  s: &Arc<Shared>,
  node: &str,
  call: &str,
  outcome: &str,
) -> Result<()> {
  let q = Question::Ring {
    call: call.to_owned(),
    outcome: outcome.to_owned(),
  };
  // Asked again on a fresh connection when the kept one is dead: a phone
  // woken by the call's push holds connections its peers dropped while it
  // was suspended, and the call's outcome cannot wait for them to time out.
  match ask_how(s, node, &q, Some(QUICK_REPLY)).await {
    Ok(Reply::Error(e)) => Err(Error::Config(e)),
    Ok(_) => Ok(()),
    Err(Unasked::Unreachable) => Err(Error::Config(format!("{node} is not reachable now"))),
    Err(Unasked::Unknown) => Err(Error::Config(format!(
      "{node}'s Stitch is too old to hear of calls"
    ))),
    Err(Unasked::Failed(e)) => Err(Error::Config(format!("{node}: {e}"))),
  }
}

/// A peer's `Question::Press`, run here.
pub(crate) async fn answer_press(s: &Arc<Shared>, thread: &str, set: &str, item: u32) -> Reply {
  let run = async {
    let t: RecordId = thread.parse()?;
    let p = crate::actions::press_here(s, &t, set, item as usize).await?;
    Ok::<_, Error>(serde_json::json!(p).to_string())
  };
  match run.await {
    Ok(line) => Reply::Lines(vec![line]),
    Err(e) => Reply::Error(e.to_string()),
  }
}

/// Why this node runs no programs (`Question::Runs`), so no thread can be
/// set to run on it; `None` when it does (shells start here).
pub(crate) fn no_programs(s: &Shared) -> Option<String> {
  if !stitch_shell::CAN_SPAWN {
    Some("no programs run there (no shells: a phone)".into())
  } else if s.approval() == "off" {
    Some("its shell is off ([shell] approval = \"off\")".into())
  } else {
    None
  }
}

/// What a peer says of running a room's round for this node
/// (`Question::RoomRounds`, design §2.27).
pub(crate) enum Takes {
  Yes,
  /// It would, but it runs no programs.
  NoPrograms,
  /// A build from before rounds were taken: it would leave the message.
  Older,
  Unreached,
}

/// Asks peer `node` whether it takes rooms' rounds.
pub(crate) async fn takes_rounds(s: &Arc<Shared>, node: &str) -> Takes {
  match ask_how(s, node, &Question::RoomRounds, Some(QUICK_REPLY)).await {
    Ok(Reply::Lines(l)) if l.first().is_some_and(|w| w == "yes") => Takes::Yes,
    Ok(Reply::Lines(_)) => Takes::NoPrograms,
    Ok(_) | Err(Unasked::Unknown) => Takes::Older,
    // Reached, its answer lost: as out of reach as one that is.
    Err(Unasked::Failed(e)) if !e.starts_with(UNREADABLE) => Takes::Unreached,
    Err(Unasked::Failed(_)) => Takes::Older,
    Err(Unasked::Unreachable) => Takes::Unreached,
  }
}

/// This node's answer to `Question::RoomRounds`.
pub(crate) fn answer_rounds(s: &Shared) -> Reply {
  Reply::Lines(match no_programs(s) {
    None => vec!["yes".into()],
    Some(why) => vec!["no".into(), why],
  })
}

/// Whether something runs on `thread` at peer `node` now, by its feed;
/// `None` when it could not be asked.
pub(crate) async fn feed_runs(s: &Arc<Shared>, node: &str, thread: &RecordId) -> Option<bool> {
  match follow(s, node, thread, None, None).await {
    Ok(f) => Some(f.running),
    Err(Unasked::Unknown) => Some(false),
    Err(_) => None,
  }
}

/// Whether peer `node` runs programs, as it says (`Question::Runs`):
/// `Ok(None)` when it cannot be asked (not reached, or a node from before
/// the question), `Err` with why when it does not.
pub(crate) async fn runs_programs(
  s: &Arc<Shared>,
  node: &str,
) -> std::result::Result<Option<()>, String> {
  if node == s.state().node.as_str() {
    return match no_programs(s) {
      None => Ok(Some(())),
      Some(why) => Err(why.replace("there", "here")),
    };
  }
  match reach(s, node).await {
    Reach::Reached {
      runs: Some(Ok(())), ..
    } => Ok(Some(())),
    Reach::Reached {
      runs: Some(Err(why)),
      ..
    } => Err(why),
    _ => Ok(None),
  }
}

/// This node's answer to `Question::Runs`: `yes`, or `no` and why; then
/// what it is (`platform: linux x86_64`) and its default model
/// (`default: <model>`, when it knows it within a moment). A node from
/// before 2026-11-09 answers the first lines alone.
pub(crate) async fn answer_runs(s: &Shared) -> Reply {
  let mut lines = match no_programs(s) {
    None => vec!["yes".to_owned()],
    Some(why) => vec!["no".to_owned(), why],
  };
  lines.push(format!("platform: {}", platform()));
  if let Ok(m) = tokio::time::timeout(
    Duration::from_secs(2),
    crate::modelset::default_model(s, None),
  )
  .await
  {
    lines.push(format!("default: {m}"));
  }
  Reply::Lines(lines)
}

/// What this node runs on: `linux x86_64`.
fn platform() -> String {
  format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Whether a peer was reached, and what it said of itself
/// (`Question::Runs`).
pub(crate) enum Reach {
  /// Not reached within `CONNECT` (offline, asleep, no address).
  Unreached,
  Reached {
    /// Whether it runs programs, or why not; `None`: it did not say (a
    /// node from before the question).
    runs: Option<std::result::Result<(), String>>,
    /// `linux x86_64`, from a node that says it.
    platform: Option<String>,
    /// Its default model, from a node that says it.
    default: Option<String>,
    /// Its answer could not be read as one: it runs a build whose
    /// protocol this one does not speak (or the other way round).
    other_build: bool,
  },
}

/// Asks peer `node` whether it runs programs, which also tells whether it
/// is reached now.
pub(crate) async fn reach(s: &Arc<Shared>, node: &str) -> Reach {
  reached(ask(s, node, &Question::Runs).await)
}

/// What a peer's answer to `Question::Runs` says (`reach`).
fn reached(asked: std::result::Result<Reply, Unasked>) -> Reach {
  let (lines, other_build) = match asked {
    Err(Unasked::Unreachable) => return Reach::Unreached,
    Ok(Reply::Lines(l)) => (l, false),
    Ok(Reply::Error(_)) | Err(Unasked::Unknown) => (Vec::new(), false),
    Err(Unasked::Failed(e)) => (Vec::new(), e.starts_with(UNREADABLE)),
    // An answer to this question is `Lines`: another variant is one this
    // build numbers differently.
    Ok(_) => (Vec::new(), true),
  };
  let said = |key: &str| {
    lines
      .iter()
      .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_owned()))
  };
  let runs = match lines.first().map(String::as_str) {
    Some("yes") => Some(Ok(())),
    Some("no") => Some(Err(
      lines
        .get(1)
        .filter(|l| !l.starts_with("platform:"))
        .cloned()
        .unwrap_or_else(|| "it runs no programs".into()),
    )),
    _ => None,
  };
  Reach::Reached {
    runs,
    platform: said("platform:"),
    default: said("default:"),
    other_build,
  }
}

/// How long the other nodes have, together, to say whether they could
/// run a spawn whose node was not reached: the spawn's result waits on it.
const ALTERNATIVES: Duration = Duration::from_secs(5);

/// What a spawn asks of the node that runs it, for `alternatives`.
pub(crate) struct Wanted<'a> {
  /// A thread with tools: only a node that runs programs takes it.
  pub tools: bool,
  /// The place asked for (`~/devel/otter`).
  pub place: Option<&'a str>,
  /// The model asked for, `provider/model` (an alias: none).
  pub model: Option<&'a str>,
}

/// The nodes other than `except` reached now that could run a spawn
/// (design §2.7, "A spawn to a node not reached"), asked all at once,
/// `ALTERNATIVES` at most: each as `name (what it is, whether it holds
/// the place, the model it runs)`, this node among them; those that hold
/// the place first. Nodes that run no programs are left out of a spawn
/// with tools, and so is a node that lists the model's provider without
/// the model.
pub(crate) async fn alternatives(s: &Arc<Shared>, except: &str, want: &Wanted<'_>) -> Vec<String> {
  let state = s.state().clone();
  let me = state.node.to_string();
  let peers = tokio::task::spawn_blocking(move || state.known_peers())
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default();
  let mut names: Vec<String> = peers
    .into_iter()
    .map(|p| p.name)
    .filter(|n| n != except && *n != me)
    .collect();
  if me != except {
    names.insert(0, me.clone());
  }
  let asks = names.into_iter().map(|name| async move {
    tokio::time::timeout(ALTERNATIVES, alternative(s, &name, want))
      .await
      .ok()
      .flatten()
  });
  let mut found: Vec<(bool, String)> = futures_util::future::join_all(asks)
    .await
    .into_iter()
    .flatten()
    .collect();
  // Stable: this node first among equals, then the order peers are known.
  found.sort_by_key(|(holds, _)| !holds);
  found.into_iter().map(|(_, said)| said).collect()
}

/// One node for `alternatives`: whether it holds the place (or there is
/// none to hold), and what is said of it; `None` when it is not reached
/// or could not run it.
async fn alternative(s: &Arc<Shared>, node: &str, want: &Wanted<'_>) -> Option<(bool, String)> {
  let here = node == s.state().node.as_str();
  let (runs, platform, default) = if here {
    let runs = match no_programs(s) {
      None => Some(Ok(())),
      Some(why) => Some(Err(why)),
    };
    let default = tokio::time::timeout(
      Duration::from_secs(2),
      crate::modelset::default_model(s, None),
    )
    .await
    .ok();
    (runs, Some(platform()), default)
  } else {
    match reach(s, node).await {
      Reach::Unreached => return None,
      Reach::Reached {
        runs,
        platform,
        default,
        ..
      } => (runs, platform, default),
    }
  };
  if want.tools && matches!(runs, Some(Err(_))) {
    return None;
  }
  let mut said = Vec::new();
  if here {
    said.push("this node".to_owned());
  }
  said.extend(platform);
  let holds = match want.place {
    None => true,
    Some(p) => {
      let found = if here {
        crate::weave::resolve_place(s, p).map(|r| Some(r.found().label))
      } else {
        match ask(s, node, &Question::Place(p.to_owned())).await {
          Ok(Reply::Lines(l)) => Ok(
            l.first()
              .and_then(|j| serde_json::from_str::<crate::weave::Found>(j).ok())
              .map(|f| f.label),
          ),
          Ok(Reply::Error(e)) => Err(Error::Config(e)),
          _ => Ok(None),
        }
      };
      match found {
        Ok(Some(label)) => {
          said.push(format!("holds {label}"));
          true
        }
        Ok(None) => {
          said.push(format!("{p} unchecked"));
          false
        }
        Err(_) => {
          said.push(format!("no {p} there"));
          false
        }
      }
    }
  };
  match want.model {
    Some(m) => match crate::node::lists_model(s, node, m).await {
      Some(true) => said.push(format!("runs {m}")),
      Some(false) => return None,
      None => said.push(format!("{m} unchecked")),
    },
    None => said.extend(default.map(|d| format!("runs {d}"))),
  }
  Some((holds, format!("{node} ({})", said.join(", "))))
}

/// How long each peer may take to say whether it runs programs, for
/// `runners`: the list waits for all of them, and a client's menu for the
/// list.
const RUNNERS_WITHIN: Duration = Duration::from_secs(3);

/// What `runners` says of a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Runs {
  Yes,
  No,
  /// Not reached to ask (offline), or a node from before the question.
  Unknown,
  /// Reached, but its answer could not be read: a build that speaks
  /// another protocol (`Reach::Reached::other_build`). Not offline: the
  /// fix is updating one of the two.
  OtherBuild,
}

impl Runs {
  /// As `Request::Runners` says it: `yes`, `no`, `unknown`, `other-build`.
  pub(crate) fn word(self) -> &'static str {
    match self {
      Runs::Yes => "yes",
      Runs::No => "no",
      Runs::Unknown => "unknown",
      Runs::OtherBuild => "other-build",
    }
  }

  fn of(reach: Reach) -> Runs {
    match reach {
      Reach::Reached {
        runs: Some(Ok(())), ..
      } => Runs::Yes,
      Reach::Reached {
        runs: Some(Err(_)), ..
      } => Runs::No,
      Reach::Reached {
        other_build: true, ..
      } => Runs::OtherBuild,
      _ => Runs::Unknown,
    }
  }
}

/// The user's other nodes, and whether each runs programs, asked of all at
/// once: where a thread can be set to run. Each is given `RUNNERS_WITHIN`:
/// one that has not answered by then (a kept connection gone dead, a node
/// asleep) is offered as offline instead of holding the whole list, so the
/// others are offered too.
pub(crate) async fn runners(s: &Arc<Shared>) -> Vec<(String, Runs)> {
  let state = s.state().clone();
  let peers = tokio::task::spawn_blocking(move || state.known_peers())
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default();
  let asks = peers.into_iter().map(|p| async move {
    let asked = async { Runs::of(reach(s, &p.name).await) };
    let runs = runs_within(asked, RUNNERS_WITHIN).await;
    (p.name, runs)
  });
  futures_util::future::join_all(asks).await
}

/// What a peer says, as `runners` lists it: `Unknown` when it did not
/// answer within `within`.
async fn runs_within(asked: impl std::future::Future<Output = Runs>, within: Duration) -> Runs {
  tokio::time::timeout(within, asked)
    .await
    .unwrap_or(Runs::Unknown)
}

/// What a new chat for another node starts with (`Request::Chat`'s
/// `node`): its first message, the client's tool and skill changes, and
/// the memory chosen before it.
pub(crate) struct NewThread<'a> {
  pub(crate) text: &'a str,
  pub(crate) folder: Option<&'a chat::FolderAt>,
  pub(crate) sets: &'a crate::toolset::Changes,
  pub(crate) memory: Option<bool>,
  pub(crate) ttl_secs: Option<u64>,
}

/// A new chat whose first turn runs on `node`, another of the user's nodes
/// that runs programs (design §2.7, "A new chat on another node"): the
/// thread is written here with no step (as a fork is), in `place`, set to
/// run on `node` (`runs-on`), so its first message goes there as any chat
/// into a thread continued there does (`chat`). Refused before anything
/// is written when `node` is not one of the user's nodes or says it runs
/// no programs; one not reached is taken at its word, as `RunOn` takes it.
pub(crate) async fn new_thread_on(
  s: &Arc<Shared>,
  node: &str,
  root: &stitch_store::RecordRoot,
  place: &crate::place::Place,
  new: NewThread<'_>,
) -> Result<RecordId> {
  crate::weave::known(s, node)?;
  if let Err(why) = runs_programs(s, node).await {
    return Err(Error::Config(format!(
      "a new thread cannot run on {node}: {why}. Pick a node with shells, or this device."
    )));
  }
  let state = s.state();
  let id = RecordId::random(jiff::Timestamp::now(), &state.node);
  crate::toolset::write_changes(root, &state.index, &state.node, &id, new.sets)?;
  match new.memory.filter(|_| s.memory.available()) {
    Some(on) => {
      s.memory.remember(state, root, &id, on)?;
    }
    None if new.ttl_secs.is_some_and(|n| n > 0) && s.memory.available() => {
      s.memory
        .switch(state, root, &id, false, !s.place_memory_off(place))?;
    }
    None => s.place_memory(place, root, &id)?,
  }
  // This node's prompt with no context of its own: the node that runs the
  // turns adds its instructions and skills with the first message (the
  // thread's context changed from what its prompt says), and says where
  // each turn runs (`where_note`), as for a thread continued there.
  let system = s.system_prompt(false, "");
  let mut draft = stitch_records::Draft::new(
    stitch_records::kinds::THREAD,
    stitch_records::Author::user(state.node.clone()),
  )?
  .body(format!("# {}\n", chat::title_of(new.text)));
  draft = chat::with_system(&state.blobs, draft, &system)?;
  if let Some(ttl) = new.ttl_secs.filter(|&n| n > 0) {
    draft = draft.field("ttl_secs", ttl as i64)?;
  }
  if let Some((n, path)) = new.folder {
    let mut f = toml::Table::new();
    f.insert("node".into(), n.as_str().into());
    f.insert("path".into(), path.as_str().into());
    draft = draft.field("folder", toml::Value::Table(f))?;
  }
  let record = draft.into_record(id.clone(), jiff::Timestamp::now());
  root.publish_record(&record)?;
  state.index.lock().expect("index lock").refresh(root)?;
  crate::meta::set(
    s,
    &id,
    crate::weave::RUNS_ON,
    toml::Value::String(node.to_owned()),
    stitch_records::Author::user(state.node.clone()),
  )?;
  Ok(id)
}

/// The effective chat model on peer `node` (`Question::EffectiveModel`),
/// falling back without this node's `config.toml` overrides when `node` is
/// offline or runs a build from before the question.
pub(crate) async fn effective_model(
  s: &Arc<Shared>,
  node: &str,
  thread: Option<&RecordId>,
  place: &crate::place::Place,
  model: Option<&str>,
) -> String {
  // An explicit concrete model needs no round trip.
  if let Some(m) = model
    && !crate::modelset::ALIASES.contains(&m)
  {
    return m.to_owned();
  }
  let q = Question::EffectiveModel {
    thread: thread.map(ToString::to_string),
    place: Some(place.key()),
    model: model.map(str::to_owned),
  };
  match ask_how(s, node, &q, Some(QUICK_REPLY)).await {
    Ok(Reply::Lines(lines)) => {
      if let Some(m) = lines.into_iter().next().filter(|m| !m.is_empty()) {
        return m;
      }
      crate::modelset::remote_fallback(s, thread, place, model, None)
    }
    Err(Unasked::Unknown) => {
      // An older build: `Question::Runs` still tells us its default.
      let peer_default = match reach(s, node).await {
        Reach::Reached { default, .. } => default,
        _ => None,
      };
      crate::modelset::remote_fallback(s, thread, place, model, peer_default.as_deref())
    }
    _ => crate::modelset::remote_fallback(s, thread, place, model, None),
  }
}

/// A role's pool on peer `node`, or its bag there moved on
/// (`Question::ModelRole`): what that node answers. A node from before
/// the question has no pools.
pub(crate) async fn model_role(
  s: &Arc<Shared>,
  node: &str,
  action: &str,
  role: &str,
  place: Option<&str>,
) -> Result<Vec<String>> {
  let q = Question::ModelRole {
    action: action.to_owned(),
    role: role.to_owned(),
    place: place.map(str::to_owned),
  };
  match ask_how(s, node, &q, Some(QUICK_REPLY)).await {
    Ok(Reply::Lines(lines)) => Ok(lines),
    Ok(Reply::Error(e)) => Err(Error::Config(e)),
    Ok(other) => Err(Error::Protocol(format!("unexpected reply: {other:?}"))),
    Err(Unasked::Unknown) => Err(Error::Config(format!(
      "{node} runs a build from before model pools"
    ))),
    Err(Unasked::Unreachable) => Err(Error::Config(format!("{node} is not reached"))),
    Err(Unasked::Failed(e)) => Err(Error::Config(e)),
  }
}

/// Answers a peer's `Question::ModelRole`: only `pool` and `reroll`, never
/// the settings a user's own node changes.
pub(crate) async fn answer_model_role(
  s: &Arc<Shared>,
  action: &str,
  role: &str,
  place: Option<&str>,
) -> Reply {
  if !matches!(action, "pool" | "reroll") {
    return Reply::Error(format!("no action `{action}` for a peer: pool or reroll"));
  }
  let input = serde_json::json!({"action": action, "role": role, "place": place});
  let asked = match serde_json::from_value(input) {
    Ok(i) => crate::modelset::request(s, i).await,
    Err(e) => Err(Error::Config(e.to_string())),
  };
  match asked {
    Ok(lines) => Reply::Lines(lines),
    Err(e) => Reply::Error(e.to_string()),
  }
}

/// Answers a peer's `Question::EffectiveModel`: resolves the effective chat
/// model on this node (its `config.toml`, provider auth, place settings, and
/// thread choice when the thread is synced here).
pub(crate) async fn answer_effective_model(
  s: &Arc<Shared>,
  thread: Option<&str>,
  place: Option<&str>,
  model: Option<&str>,
) -> Reply {
  let thread = thread
    .and_then(|t| t.parse::<RecordId>().ok())
    .map(|t| crate::fork::current(s, &t));
  let (thread, place) = if let Some(t) = thread
    && let Ok((_, p)) = s.thread_place(&t)
  {
    (Some(t), p)
  } else {
    let p = place
      .and_then(|p| s.place_named(p).ok().map(|(_, p, _)| p))
      .unwrap_or(crate::place::Place::Global);
    (None, p)
  };
  Reply::Lines(vec![
    crate::modelset::chat_model(s, thread.as_ref(), &place, model).await,
  ])
}

/// Stops the loop running on `thread` here (`Question::Interrupt`), or a
/// room's round, with every participant speaking in it wherever it runs.
pub(crate) fn answer_interrupt(s: &Arc<Shared>, thread: &str) -> Reply {
  // A room's message from another node: its own round, begun or not.
  if s.rooms.stop_message(thread) {
    return Reply::Ok;
  }
  if let Ok(t) = thread.parse::<RecordId>()
    && s.rooms.cancel(&crate::fork::current(s, &t))
  {
    return Reply::Ok;
  }
  let steer = s
    .detached
    .steers
    .lock()
    .expect("steers lock")
    .get(thread)
    .cloned();
  match steer {
    Some(st) => {
      st.interrupt();
      Reply::Ok
    }
    None => Reply::Error(format!("no turn runs on {thread} here")),
  }
}

/// Stops `assignment`, a message given to this node for `thread`
/// (`Question::Stop`): its loop or round; with `joins`, what runs there
/// when none has it yet. An error: not known here how it stands (taken by a
/// run of the node before this one), so nothing was stopped.
pub(crate) fn answer_stop(
  s: &Shared,
  thread: &str,
  assignment: &str,
  round: bool,
  joins: bool,
) -> Reply {
  let (Ok(t), Ok(a)) = (thread.parse::<RecordId>(), assignment.parse::<RecordId>()) else {
    return Reply::Error("no such thread, or message".into());
  };
  let now = crate::fork::current(s, &t);
  let claimed = crate::rooms::claimed(s, &a);
  if round {
    s.rooms.stop_message_in(&now, assignment, claimed);
    return Reply::Ok;
  }
  let running = || {
    joins
      .then(|| crate::detached::running_steer(s, &now))
      .flatten()
  };
  if s.detached.passed.stop(assignment, claimed, running) || s.live.is_done(thread, assignment) {
    return Reply::Ok;
  }
  Reply::Error(format!("the turn of {assignment} is not known here"))
}

/// How a user's stop goes to the node that runs what it stops (`stop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stopping {
  /// Asked for the first time.
  Asking,
  /// Not answered yet, asked again.
  Unheard,
  /// That node has it.
  Heard,
  /// Asked in vain for `STOP_WITHIN`.
  GivenUp,
}

/// How long a stop is asked for again while its node does not answer.
const STOP_WITHIN: Duration = Duration::from_secs(30);

/// A stop on its way.
struct Stop {
  how: tokio::sync::watch::Receiver<Stopping>,
}

impl Stop {
  fn how(&self) -> Stopping {
    *self.how.borrow()
  }

  /// The next time it stands otherwise.
  async fn changed(stop: &mut Option<Stop>) {
    if let Some(st) = stop
      && st.how.changed().await.is_ok()
    {
      return;
    }
    std::future::pending().await
  }
}

/// Has `node` stop `messages` of `thread`, given to it (the first is the one
/// followed), asked again every `AGAIN` until it answers: each is named, so
/// a stop heard twice ends nothing more, and one late no turn after theirs.
/// It goes on by itself when the chat it is of ends: its client left, or the
/// turn followed is over and not yet the others'.
fn stop(
  s: &Arc<Shared>,
  node: &str,
  thread: &RecordId,
  messages: Vec<RecordId>,
  round: bool,
  joins: bool,
) -> Stop {
  let (tx, how) = tokio::sync::watch::channel(Stopping::Asking);
  let (s, node, thread) = (s.clone(), node.to_owned(), thread.clone());
  tokio::spawn(async move {
    let asking = Asking {
      s: &s,
      node: &node,
      thread: &thread,
      round,
      joins,
      older: Default::default(),
    };
    let ask = |a: RecordId| ask_to_stop(&asking, a);
    let heard = until_heard(messages, STOP_WITHIN, ask, || {
      tx.send_replace(Stopping::Unheard);
    })
    .await;
    tx.send_replace(if heard {
      Stopping::Heard
    } else {
      Stopping::GivenUp
    });
  });
  Stop { how }
}

/// How a stop is asked (`ask_to_stop`).
struct Asking<'a> {
  s: &'a Arc<Shared>,
  node: &'a str,
  thread: &'a RecordId,
  round: bool,
  joins: bool,
  /// That node is of a build from before `Question::Stop`, as found out.
  older: std::sync::atomic::AtomicBool,
}

/// Asks once to stop the turn of `a`.
async fn ask_to_stop(asking: &Asking<'_>, a: RecordId) -> Heard {
  use std::sync::atomic::Ordering::SeqCst;
  let Asking {
    s,
    node,
    thread,
    round,
    joins,
    ..
  } = *asking;
  if !asking.older.load(SeqCst) {
    let q = Question::Stop {
      thread: thread.to_string(),
      assignment: a.to_string(),
      round,
      joins,
    };
    match asked_to_stop(s, node, &q).await {
      Err(Unasked::Unknown) => asking.older.store(true, SeqCst),
      Ok(Reply::Ok) => return Heard::Yes,
      _ => return Heard::No,
    }
  }
  // A room's message may be named to an older build all the same.
  if round {
    let q = Question::Interrupt(a.to_string());
    return match asked_to_stop(s, node, &q).await {
      Ok(Reply::Ok) => Heard::Yes,
      _ => Heard::No,
    };
  }
  // A thread's turn may not: whatever runs on the thread is stopped. So
  // only while that node says this message's turn runs, asked just before,
  // each time.
  let turn = follow(s, node, thread, None, Some(&a));
  match tokio::time::timeout(CONNECT + QUICK_REPLY, turn).await {
    Ok(Ok(f)) if f.done => return Heard::Yes,
    Ok(Ok(f)) if f.taken => {}
    _ => return Heard::No,
  }
  match asked_to_stop_once(s, node, &Question::Interrupt(thread.to_string())).await {
    Ok(Reply::Ok) => Heard::Yes,
    _ => Heard::No,
  }
}

/// `ask`, waited for as `asked_to_stop` is.
async fn asked_to_stop_once(
  s: &Arc<Shared>,
  node: &str,
  q: &Question,
) -> std::result::Result<Reply, Unasked> {
  tokio::time::timeout(CONNECT + QUICK_REPLY, ask(s, node, q))
    .await
    .unwrap_or(Err(Unasked::Unreachable))
}

/// `ask_how`, for a stop: it may be asked twice, and is answered at once.
async fn asked_to_stop(
  s: &Arc<Shared>,
  node: &str,
  q: &Question,
) -> std::result::Result<Reply, Unasked> {
  tokio::time::timeout(
    CONNECT + QUICK_REPLY,
    ask_how(s, node, q, Some(QUICK_REPLY)),
  )
  .await
  .unwrap_or(Err(Unasked::Unreachable))
}

/// Whether a stop was heard.
enum Heard {
  Yes,
  No,
}

/// Asks for `messages`, all at once, until each is heard (`true`), every
/// `AGAIN`, for `within` at most, whatever the asking takes; `unheard` is
/// told each time some were not.
async fn until_heard<F: Future<Output = Heard>>(
  mut messages: Vec<RecordId>,
  within: Duration,
  ask: impl Fn(RecordId) -> F,
  unheard: impl Fn(),
) -> bool {
  let asking = async {
    loop {
      let heard = futures_util::future::join_all(messages.iter().cloned().map(&ask)).await;
      let mut heard = heard.into_iter();
      messages.retain(|_| matches!(heard.next(), Some(Heard::No)));
      if messages.is_empty() {
        return;
      }
      unheard();
      tokio::time::sleep(AGAIN).await;
    }
  };
  tokio::time::timeout(within, asking).await.is_ok()
}

/// What the user typed: the message, its files (in the blob store here),
/// and the model the client picked (`None`: the thread's there).
#[derive(Clone, Copy)]
pub(crate) struct Typed<'a> {
  pub(crate) text: &'a str,
  pub(crate) attachments: &'a [stitch_records::Attachment],
  pub(crate) model: Option<&'a str>,
  /// Said in a voice call: the reply is read aloud here.
  pub(crate) spoken: bool,
  /// Threads and efforts attached (design §2.27): resolved there.
  pub(crate) scopes: &'a [crate::api::ScopeTarget],
  /// A room's messages relayed to a participant that runs there.
  pub(crate) room_turn: Option<&'a stitch_records::Part>,
  /// Not the user's own (an end user's chat, a process the node does not
  /// tell is the user): its turn there stays held by the thread's taint
  /// (`not_user` on the assignment, docs/events.md).
  pub(crate) not_user: bool,
  /// How long that node is waited for while it is out of touch (a room's
  /// turn); `None`: said to be out of reach at once.
  pub(crate) patience: Option<Patience<'a>>,
  /// Typed into a room, whose round that node runs.
  pub(crate) round: Option<ForRoom<'a>>,
}

/// A message for a room, its round run by another node (`rooms::typed`).
#[derive(Clone, Copy)]
pub(crate) struct ForRoom<'a> {
  /// Who it is from, when not the user (an end user).
  pub(crate) from: Option<&'a str>,
  /// That node was reached just now, and takes rounds.
  pub(crate) reached: bool,
  /// How the room stood when that node was chosen (`rooms::host`).
  pub(crate) stand: &'a crate::rooms::Stand,
}

/// Writes a message of the chat for `node` (its assignment): a room's in
/// its own form, unless the room does not stand as it did when that node
/// was chosen (`None`: not written).
fn pass_on(
  s: &Arc<Shared>,
  root: &stitch_store::RecordRoot,
  node: &str,
  thread: &RecordId,
  typed: &Typed<'_>,
) -> Result<Option<RecordId>> {
  if let Some(r) = typed.round {
    let round = crate::weave::ForRound {
      from: r.from,
      attachments: typed.attachments,
      scopes: typed.scopes,
      spoken: typed.spoken,
      not_user: typed.not_user,
    };
    return crate::rooms::give(s, thread, node, r.stand, || {
      crate::weave::forward_round(s, root, node, thread, typed.text, round)
    });
  }
  let assignment = crate::weave::forward(
    s,
    root,
    node,
    thread,
    typed.text,
    None,
    false,
    // A room's relay is a turn of its own there: woven into a running one
    // it would lose which relay it answers (design §2.27).
    typed.room_turn.is_none(),
    Some(crate::weave::AsChat {
      attachments: typed.attachments,
      model: typed.model,
      spoken: typed.spoken,
      room_turn: typed.room_turn,
      not_user: typed.not_user,
    }),
    None,
    typed.scopes,
    // A chat's already (`chat`).
    false,
  )?;
  Ok(Some(assignment))
}

/// How a chat waits for a node out of touch: a phone back from
/// suspension, or on a poor network, may take longer than `CONNECT` to
/// reach a node that is up, and its message may get there meanwhile
/// through another node.
#[derive(Clone, Copy)]
pub(crate) struct Patience<'a> {
  /// Out of touch for this long: given up.
  pub(crate) within: Duration,
  /// Asked about every second while out of touch: whether to wait no more
  /// (the turn's end came through another node, the user said something).
  pub(crate) enough: &'a (dyn Fn() -> bool + Send + Sync),
}

/// How often a node out of touch is asked again, and `enough` meanwhile.
const AGAIN: Duration = Duration::from_secs(1);

/// `asked`, a follower's question; waited for with patience, a node that
/// says nothing well past its `HOLD` (a connection dead at the other end,
/// not known here yet) is out of reach.
async fn answered(
  patience: Option<Patience<'_>>,
  asked: impl Future<Output = std::result::Result<Followed, Unasked>>,
) -> std::result::Result<Followed, Unasked> {
  if patience.is_none() {
    return asked.await;
  }
  tokio::time::timeout(CONNECT + HOLD + CONNECT, asked)
    .await
    .unwrap_or(Err(Unasked::Unreachable))
}

/// Checks every `AGAIN` until `enough`.
async fn until_enough(p: Option<Patience<'_>>) {
  let Some(p) = p else {
    return std::future::pending().await;
  };
  while !(p.enough)() {
    tokio::time::sleep(AGAIN).await;
  }
}

/// A chat on `thread`, which runs on `node` (another): passed on there
/// and followed until its turn ends (module docs). Its `Reply::ChatDone`
/// says `stop = "queued"` when the message waits for that node (not
/// reached, or not taken yet), `elsewhere` when this chat stopped
/// following a turn that goes on there.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn chat(
  s: &Arc<Shared>,
  thread: &RecordId,
  root: &stitch_store::RecordRoot,
  node: &str,
  typed: Typed<'_>,
  tx: &mpsc::UnboundedSender<Reply>,
  steer: &chat::Steer,
) -> Result<Reply> {
  let text = typed.text;
  if text.trim().is_empty() && typed.attachments.is_empty() && typed.scopes.is_empty() {
    return Err(Error::Config("message is empty".into()));
  }
  let round = typed.round.is_some();
  // The user writing in it takes it over, as a chat here would (§2.7). A
  // room keeps its budget, which is its own.
  if !round && let Err(e) = crate::weave::lift_budget(s, thread) {
    eprintln!("thread {thread}: its budget was not lifted: {e}");
  }
  let _ = tx.send(Reply::Thread(thread.to_string()));
  // Where its feed stands there, before the message goes.
  let start = if typed.round.is_some_and(|r| !r.reached) {
    // Just tried: the message is written now, for whoever carries it there.
    Err(Unasked::Unreachable)
  } else {
    answered(typed.patience, follow(s, node, thread, None, None)).await
  };
  let Some(mut assignment) = pass_on(s, root, node, thread, &typed)? else {
    return done(s, thread, node, crate::rooms::MOVED, false).await;
  };
  // A room's messages typed since, followed in their turn: one may have a
  // round of its own, begun as the one before it ended.
  let mut later: std::collections::VecDeque<RecordId> = Default::default();
  // A thread's, woven into the turn followed: stopped with it.
  let mut woven: Vec<RecordId> = Vec::new();
  // Named each: what runs there may be the one before theirs. A room's
  // relay joins no turn that runs there.
  let stop_all =
    |a: &RecordId, later: &std::collections::VecDeque<RecordId>, woven: &[RecordId]| {
      let messages = std::iter::once(a).chain(later).chain(woven).cloned();
      let joins = typed.room_turn.is_none();
      stop(s, node, thread, messages.collect(), round, joins)
    };
  // The user's, not the app going to sleep.
  let user_stopped = || steer.interrupted() && !steer.suspended();
  let unreached = || {
    let _ = tx.send(Reply::Note(format!(
      "[Your stop did not reach {node}: what runs there goes on, and shows here once synced. \
       Stop it again once {node} is in reach.]"
    )));
  };
  // The user's stop, on its way there: asked from before the first way out
  // below, so it goes on whichever is taken.
  let mut stopping = user_stopped().then(|| stop_all(&assignment, &later, &woven));
  let reaching = || {
    let what = if round { "round" } else { "turn" };
    let _ = tx.send(Reply::Note(format!(
      "[Reaching {node}: this {what} waits for it.]"
    )));
  };
  // A room's message that node has not taken, as this chat ends.
  let queued = || {
    if round {
      let _ = tx.send(Reply::Note(format!(
        "[Your message is queued for {node}, which runs this room's rounds: its round runs there \
         once {node} has it, and shows here once synced.]"
      )));
    }
  };
  let older = || {
    let _ = tx.send(Reply::Note(format!(
      "[{node} runs an older version, which takes no room's messages from here: yours is queued \
       until it is updated.]"
    )));
  };
  let mut here_stops = s.stopping();
  // Since when it is out of touch, when it is.
  let mut lost = None;
  // `None`: not reached yet, so where its feed stands is not known.
  let mut after = match start {
    Ok(f) => Some(f.next),
    Err(Unasked::Unreachable) if typed.patience.is_some() => {
      reaching();
      lost = Some(tokio::time::Instant::now());
      None
    }
    Err(Unasked::Unreachable) => {
      let _ = tx.send(Reply::Note(format!(
        "[{node} is not reachable now: this thread runs there, so your message waits for it \
         (an assignment, synced to it once it is back), and runs there then. Its reply shows \
         here once synced. To go on here instead, bring the thread back (Continue here, \
         `/run-on here`).]"
      )));
      if stopping.is_some() {
        unreached();
      }
      return done(s, thread, node, "queued", false).await;
    }
    Err(Unasked::Unknown) if round => {
      older();
      return done(s, thread, node, "queued", false).await;
    }
    Err(Unasked::Unknown) => {
      let _ = tx.send(Reply::Note(format!(
        "[Sent to {node}, which runs this thread; it is of an older version and cannot stream \
         its turn here: its reply shows once synced.]"
      )));
      return done(s, thread, node, "elsewhere", false).await;
    }
    Err(Unasked::Failed(e)) => {
      eprintln!("thread {thread}: following it on {node}: {e}");
      Some(0)
    }
  };
  let mut begun = tokio::time::Instant::now();
  // Since when it is in touch without having taken the message.
  let mut started = tokio::time::Instant::now();
  let untaken = typed.patience.map_or(UNTAKEN, |p| p.within.max(UNTAKEN));
  let mut taken = false;
  let mut failures = 0;
  // Out of touch as the user stopped it: asked once before the chat ends.
  let mut stopped_lost = false;
  loop {
    let arrival = steer.arrival();
    tokio::pin!(arrival);
    arrival.as_mut().enable();
    // What the client typed meanwhile goes to that turn too; once it
    // stopped that, it stays the client's, as in a chat here.
    let more = if user_stopped() {
      Vec::new()
    } else {
      steer.take()
    };
    for i in more {
      if i.text.trim().is_empty() && i.attachments.is_empty() && i.scope.is_none() {
        continue;
      }
      let more = Typed {
        text: &i.text,
        attachments: &i.attachments,
        spoken: false,
        scopes: i.scope.as_ref().map_or(&[][..], |sc| sc.targets.as_slice()),
        room_turn: None,
        ..typed
      };
      match pass_on(s, root, node, thread, &more) {
        // Left to the client, which sends it after this one: not said woven.
        Ok(None) => eprintln!("room {thread}: moved from {node}, a message not passed on"),
        Ok(Some(a)) => {
          if round {
            later.push_back(a);
          } else {
            woven.push(a);
          }
          if let Some(id) = i.id {
            let _ = tx.send(Reply::Woven(vec![id]));
          }
        }
        Err(e) => eprintln!("thread {thread}: a message for {node} not passed on: {e}"),
      }
    }
    let asked = tokio::select! {
      f = answered(typed.patience, follow(s, node, thread, after, Some(&assignment))) => f,
      // The node here stops: what it waited for is said where it stands.
      () = async { let _ = here_stops.wait_for(|stops| *stops).await; }, if typed.patience.is_some() => {
        if !taken {
          queued();
        }
        return done(s, thread, node, if taken { "elsewhere" } else { "queued" }, false).await;
      }
      // Out of touch, or in touch and slow to take it.
      () = until_enough(typed.patience),
        if !steer.interrupted() && (lost.is_some() || (!taken && begun.elapsed() > CONNECT)) =>
      {
        return done(s, thread, node, if taken { "elsewhere" } else { "queued" }, false).await;
      }
      () = steer.stopped(), if stopping.is_none() => {
        if steer.suspended() {
          // The app going to sleep: the turn goes on there, unfollowed.
          return done(s, thread, node, "elsewhere", false).await;
        }
        stopping = Some(stop_all(&assignment, &later, &woven));
        stopped_lost = lost.is_some();
        continue;
      }
      () = Stop::changed(&mut stopping) => {
        let how = stopping.as_ref().map(Stop::how);
        if how == Some(Stopping::GivenUp) || (stopped_lost && how == Some(Stopping::Unheard)) {
          unreached();
          return done(s, thread, node, if taken { "elsewhere" } else { "queued" }, false).await;
        }
        continue;
      }
      () = steer.left() => {
        // Stopped, then gone at once.
        if stopping.is_none() && user_stopped() {
          stop_all(&assignment, &later, &woven);
        }
        return done(s, thread, node, "elsewhere", false).await;
      }
      _ = &mut arrival => continue,
    };
    let f = match asked {
      Ok(f) => {
        failures = 0;
        if lost.take().is_some() {
          started = tokio::time::Instant::now();
          if !taken && !f.taken {
            // Its message, which may not have gone yet.
            let (s, node) = (s.clone(), node.to_owned());
            tokio::spawn(async move { crate::weave::nudge(&s, &node, None).await });
          }
          // It could not say, before the message was written.
          if round && !taken && !f.taken && matches!(takes_rounds(s, node).await, Takes::Older) {
            older();
            return done(s, thread, node, "queued", false).await;
          }
        }
        f
      }
      // Until that node has the stop, or it is given up.
      Err(Unasked::Unreachable | Unasked::Failed(_))
        if stopping
          .as_ref()
          .is_some_and(|st| st.how() != Stopping::Heard) =>
      {
        tokio::select! {
          () = tokio::time::sleep(AGAIN) => {}
          () = steer.left() => {}
        }
        continue;
      }
      Err(Unasked::Failed(e)) if failures + 1 < TRIES => {
        failures += 1;
        eprintln!("thread {thread}: following it on {node}: {e}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        continue;
      }
      Err(Unasked::Unreachable)
        if failures + 1 < TRIES
          // Never reached, and waited for in vain before: no more tries.
          && !(after.is_none() && typed.patience.is_some_and(|p| p.within.is_zero())) =>
      {
        failures += 1;
        continue;
      }
      // Out of touch: tried again for as long as it is waited for.
      Err(Unasked::Unreachable | Unasked::Failed(_))
        if stopping.is_none()
          && typed.patience.is_some_and(|p| {
            lost.is_none_or(|l: tokio::time::Instant| l.elapsed() < p.within)
              && (taken || begun.elapsed() < p.within + UNTAKEN)
          }) =>
      {
        if lost.is_none() {
          reaching();
          lost = Some(tokio::time::Instant::now());
        }
        tokio::select! {
          () = tokio::time::sleep(AGAIN) => {}
          () = steer.stopped() => {}
          () = steer.left() => {}
        }
        continue;
      }
      Err(_) if stopping.is_some() => {
        let _ = tx.send(Reply::Note(format!(
          "[Lost touch with {node}, which has your stop: what it stopped shows here once synced.]"
        )));
        return done(s, thread, node, "elsewhere", false).await;
      }
      Err(_) if !taken && (after.is_none() || round) => {
        queued();
        return done(s, thread, node, "queued", false).await;
      }
      Err(_) => {
        let _ = tx.send(Reply::Note(format!(
          "[Lost touch with {node}: its turn goes on there, and shows here once synced.]"
        )));
        return done(s, thread, node, "elsewhere", false).await;
      }
    };
    if f.gap {
      let _ = tx.send(Reply::Note(format!(
        "[Some of {node}'s turn is not shown here live: the transcript has it once synced.]"
      )));
    }
    for e in f.events {
      let r = match e {
        LiveEvent::Text(t) => Reply::Text(t),
        LiveEvent::Thinking(t) => Reply::Thinking(t),
        LiveEvent::ToolCall(c) => Reply::ToolCall(c),
        LiveEvent::ToolResult { ok, output } => Reply::ToolResult { ok, output },
        LiveEvent::Note(n) => Reply::Note(n),
        LiveEvent::Retry(r) => Reply::Retry(r),
        // Its client switches to the new thread; the turn there is the
        // one this chat follows still (its assignment's).
        LiveEvent::Compacted(c) => {
          let _ = tx.send(Reply::Compacted(c.clone()));
          Reply::Thread(c.to)
        }
        LiveEvent::Started | LiveEvent::Ended => continue,
      };
      let _ = tx.send(r);
    }
    after = Some(f.next);
    taken |= f.taken;
    if f.done
      && let Some(next) = later.pop_front()
    {
      assignment = next;
      taken = false;
      begun = tokio::time::Instant::now();
      started = begun;
      continue;
    }
    if f.done {
      let stop = if stopping.is_some() {
        "interrupted"
      } else {
        "end_turn"
      };
      return done(s, thread, node, stop, true).await;
    }
    // In touch by fits and starts, `started` begins anew: a bound to all.
    let too_long = typed
      .patience
      .is_some_and(|p| begun.elapsed() > p.within + UNTAKEN);
    if !f.taken && (started.elapsed() > untaken || too_long) {
      let _ = tx.send(Reply::Note(format!(
        "[{node} has not taken your message yet: it waits there (an assignment) and runs once \
         {node} has it. Its reply shows here once synced.]"
      )));
      return done(s, thread, node, "queued", false).await;
    }
  }
}

/// The chat's end: the thread synced from `node` first when its turn
/// ended there (`synced`), so its transcript here has it.
async fn done(
  s: &Arc<Shared>,
  thread: &RecordId,
  node: &str,
  stop: &str,
  synced: bool,
) -> Result<Reply> {
  let (root, _) = s.thread_place(thread)?;
  if synced {
    crate::weave::reach(s, node, root.repo()).await;
    let _ = s.state().index.lock().expect("index lock").refresh(&root);
  }
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let segment = chat::line_head(&ctx, thread)?
    .map(|h| h.to_string())
    .unwrap_or_default();
  let model = state
    .index
    .lock()
    .expect("index lock")
    .record(thread)?
    .and_then(|r| {
      r.fields
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    })
    .unwrap_or_default();
  let thread_usd = crate::detached::spent_by_chain(s, thread, None).and_then(|(_, u)| u);
  Ok(Reply::ChatDone {
    thread: thread.to_string(),
    segment,
    model,
    stop: stop.into(),
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    usd: None,
    forked: false,
    thread_usd,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A peer that never answers is offered as offline, in time; the others
  /// as they said.
  #[tokio::test]
  async fn a_peer_that_does_not_answer_is_offline_in_time() {
    let within = Duration::from_millis(50);
    let started = std::time::Instant::now();
    let hung = runs_within(std::future::pending(), within).await;
    assert_eq!(hung, Runs::Unknown);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(runs_within(async { Runs::Yes }, within).await, Runs::Yes);
    assert_eq!(runs_within(async { Runs::No }, within).await, Runs::No);
  }

  /// A stop is asked again until each message's is heard, not past that,
  /// and given up in time when none answers.
  #[tokio::test(start_paused = true)]
  async fn a_stop_is_asked_again_until_it_is_heard() {
    let id = |n: u32| -> RecordId { format!("2026-12-26T00000{n}Z-phone-aaaa").parse().unwrap() };
    let asked = std::cell::RefCell::new(Vec::new());
    let unheard = std::cell::Cell::new(0);
    let ask = |a: RecordId| {
      let mut asked = asked.borrow_mut();
      asked.push(a.clone());
      let times = asked.iter().filter(|b| **b == a).count();
      let heard = a == id(1) || times == 3;
      async move { if heard { Heard::Yes } else { Heard::No } }
    };
    let tell = || unheard.set(unheard.get() + 1);
    assert!(until_heard(vec![id(1), id(2)], STOP_WITHIN, ask, tell).await);
    assert_eq!(*asked.borrow(), [id(1), id(2), id(2), id(2)]);
    assert_eq!(unheard.get(), 2);
    let begun = tokio::time::Instant::now();
    let never = |_| async { Heard::No };
    assert!(!until_heard(vec![id(1)], STOP_WITHIN, never, || ()).await);
    assert_eq!(begun.elapsed(), STOP_WITHIN);
    // However long each takes to answer, and however many they are.
    let begun = tokio::time::Instant::now();
    let slow = |_| async {
      tokio::time::sleep(CONNECT + QUICK_REPLY).await;
      Heard::No
    };
    assert!(!until_heard(vec![id(1), id(2), id(3)], STOP_WITHIN, slow, || ()).await);
    assert_eq!(begun.elapsed(), STOP_WITHIN);
  }

  /// A peer whose answer this build reads as another reply, or cannot
  /// decode at all, runs another build: said so, not offered as offline.
  #[test]
  fn an_answer_of_another_build_is_said_so() {
    let runs = |asked| Runs::of(reached(asked));
    let lines = |l: &[&str]| Ok(Reply::Lines(l.iter().map(|s| s.to_string()).collect()));
    assert_eq!(runs(lines(&["yes", "platform: linux x86_64"])), Runs::Yes);
    assert_eq!(runs(lines(&["no", "its shell is off"])), Runs::No);
    assert_eq!(runs(Err(Unasked::Unreachable)), Runs::Unknown);
    assert_eq!(runs(Err(Unasked::Unknown)), Runs::Unknown);
    assert_eq!(runs(Err(Unasked::Failed("reset".into()))), Runs::Unknown);
    // `Lines` numbered as another build numbers it.
    assert_eq!(runs(Ok(Reply::Rebind("yes".into()))), Runs::OtherBuild);
    // Bytes that are no reply at all.
    let garbled = postcard::from_bytes::<Reply>(&[250, 1])
      .err()
      .map(|e| Unasked::Failed(format!("{UNREADABLE}: {e}")))
      .unwrap();
    assert_eq!(runs(Err(garbled)), Runs::OtherBuild);
  }

  #[test]
  fn peer_working_tracks_entries_in_flight_and_expires_stale() {
    let pw = PeerWorking::default();
    let call = WorkingCall {
      id: "c1".into(),
      name: "shell_run".into(),
      headline: "$ cargo test".into(),
      summary: "cargo test".into(),
      since: Some("2026-12-30T15:00:00Z".into()),
    };
    let room = WorkingEntry {
      thread: "2026-12-30T150000Z-a-room".into(),
      running: true,
      starting: false,
      queued: 0,
      room: true,
      room_turn: false,
      loop_here: true,
      turn_start: Some(2),
      in_flight: None,
    };
    let part = WorkingEntry {
      thread: "2026-12-30T150001Z-a-part".into(),
      running: true,
      starting: false,
      queued: 1,
      room: false,
      room_turn: true,
      loop_here: true,
      turn_start: Some(5),
      in_flight: Some(call.clone()),
    };
    // JSON round-trip used over Question::Working.
    let json = serde_json::to_string(&vec![room.clone(), part.clone()]).unwrap();
    let decoded: Vec<WorkingEntry> = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, vec![room.clone(), part.clone()]);

    pw.test_set("peer-a", decoded);
    assert!(pw.is_running(&room.thread));
    assert!(pw.is_room_running(&room.thread));
    assert!(pw.is_running(&part.thread));
    assert_eq!(pw.in_flight(&part.thread), Some(call));
    assert_eq!(
      pw.active_ids(),
      vec![room.thread.clone(), part.thread.clone()]
    );
    assert_eq!(
      pw.mark_key(),
      vec![
        (
          room.thread.clone(),
          WorkingSig {
            running: true,
            starting: false,
            queued: 0,
            room: true,
            room_turn: false,
            in_flight_id: None,
          }
        ),
        (
          part.thread.clone(),
          WorkingSig {
            running: true,
            starting: false,
            queued: 1,
            room: false,
            room_turn: true,
            in_flight_id: Some("c1".into()),
          }
        ),
      ]
    );

    // Expired samples drop out so an offline/crashed peer leaves no ghost.
    {
      let mut by_peer = pw.by_peer.lock().unwrap();
      let st = by_peer.get_mut("peer-a").unwrap();
      let old = Instant::now() - PEER_STALE - Duration::from_secs(1);
      st.sampled = Some((old, vec![room.clone(), part.clone()]));
    }
    assert!(!pw.is_running(&room.thread));
    assert!(!pw.is_room_running(&room.thread));
    assert!(pw.active_ids().is_empty());
    assert!(pw.in_flight(&part.thread).is_none());
  }

  #[test]
  fn peer_working_merges_multi_peer_entries_and_selects_executor() {
    let call = WorkingCall {
      id: "exec-call".into(),
      name: "shell_run".into(),
      headline: "$ cargo check".into(),
      summary: "cargo check".into(),
      since: None,
    };
    let tid = "2026-12-30T150002Z-a-part".to_owned();
    let host_entry = WorkingEntry {
      thread: tid.clone(),
      running: true,
      starting: false,
      queued: 0,
      room: false,
      room_turn: true,
      loop_here: false,
      turn_start: None,
      in_flight: None,
    };
    let exec_entry = WorkingEntry {
      thread: tid.clone(),
      running: true,
      starting: false,
      queued: 0,
      room: false,
      room_turn: false,
      loop_here: true,
      turn_start: Some(9),
      in_flight: Some(call.clone()),
    };

    // Regardless of alphabetical ordering between host and executor, the
    // executor (`loop_here: true`) wins for peer selection, `turn_start` and
    // `in_flight`, while `room_turn` is preserved from the host.
    for (host, exec) in [("peer-a", "peer-z"), ("peer-z", "peer-a")] {
      let pw = PeerWorking::default();
      pw.test_set(host, vec![host_entry.clone()]);
      pw.test_set(exec, vec![exec_entry.clone()]);
      let (chosen, merged) = pw.get(&tid).expect("merged entry");
      assert_eq!(chosen, exec);
      assert!(merged.room_turn);
      assert!(merged.loop_here);
      assert_eq!(merged.turn_start, Some(9));
      assert_eq!(merged.in_flight, Some(call.clone()));
    }
  }

  #[test]
  fn peer_working_backoff_unknown_expiry_and_malformed_reply() {
    // Empty or malformed JSON must be treated as a miss, not an idle snapshot.
    assert!(parse_working_reply(Reply::Lines(vec![])).is_none());
    assert!(parse_working_reply(Reply::Lines(vec!["not-json".into()])).is_none());
    assert!(parse_working_reply(Reply::Error("boom".into())).is_none());
    assert_eq!(
      parse_working_reply(Reply::Lines(vec!["[]".into()])),
      Some(Vec::new())
    );

    let now = Instant::now();
    // Unknown-question backoff blocks until it expires, then retries so an
    // upgraded peer is discovered.
    let unknown_active = PeerState {
      unknown: true,
      skip_until: Some(now + Duration::from_secs(60)),
      ..PeerState::default()
    };
    assert!(!unknown_active.needs_poll(now, PollMode::IfStale));
    assert!(!unknown_active.needs_poll(now, PollMode::ForceReachable));
    #[cfg(not(mobile))]
    assert!(!unknown_active.needs_poll(now, PollMode::ForceAll));
    let unknown_expired = PeerState {
      unknown: true,
      skip_until: Some(now - Duration::from_secs(1)),
      ..PeerState::default()
    };
    assert!(unknown_expired.needs_poll(now, PollMode::IfStale));

    // Unreachable backoff is respected by IfStale and ForceReachable (so
    // after_sync does not redial sleeping peers), cleared only per peer via
    // `peer_reached`.
    let pw = PeerWorking::default();
    {
      let mut by_peer = pw.by_peer.lock().unwrap();
      by_peer.insert(
        "peer-a".into(),
        PeerState {
          skip_until: Some(now + Duration::from_secs(20)),
          misses: 2,
          ..PeerState::default()
        },
      );
      by_peer.insert(
        "peer-b".into(),
        PeerState {
          skip_until: Some(now + Duration::from_secs(20)),
          misses: 3,
          ..PeerState::default()
        },
      );
    }
    {
      let by_peer = pw.by_peer.lock().unwrap();
      assert!(!by_peer["peer-a"].needs_poll(now, PollMode::ForceReachable));
      assert!(!by_peer["peer-b"].needs_poll(now, PollMode::ForceReachable));
    }
    pw.peer_reached("peer-a");
    {
      let by_peer = pw.by_peer.lock().unwrap();
      assert!(by_peer["peer-a"].needs_poll(now, PollMode::ForceReachable));
      assert!(!by_peer["peer-b"].needs_poll(now, PollMode::ForceReachable));
    }
  }
}
