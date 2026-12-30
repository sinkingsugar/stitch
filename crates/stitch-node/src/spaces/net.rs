//! The spaces' network on this node (docs/spaces.md §3): the endpoint of
//! their own, invitations and joining, and syncing with the other members.
//!
//! **Nothing of the personal node is reachable from here**: what these
//! functions hold is [`Spaces`] and paths, never the node's state, index or
//! blobs. A peer's bytes come in through `stitch-space-net`, which cannot
//! name them either; this is the one place in this crate that could, so a
//! test below reads this file for it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stitch_space::write::route;
use stitch_space::{Caps, MemberId, MemberKind, SpaceId, Store};
use stitch_space_net::{
  DEFAULT_INVITE_TTL, Discovery, EndpointHint, JoinApprover, JoinCandidate, JoinConfirmer,
  JoinDecision, JoinProofInfo, JoinedSpace, SpaceEntry, SpaceInvite, SpacesEndpoint,
  create_invite_for_kind,
};
use tokio::sync::{Notify, oneshot, watch};

use super::{
  Local, MemberLine, SpaceLine, Spaces, all, change, check_name, failed, hex, io, kept,
  private_dir, random, read_json, refuse, resolve, write_json,
};
use crate::{Error, Result};

/// Between two rounds of syncing with nothing published here.
const EVERY: Duration = Duration::from_secs(60);
/// After something is published here: what is published at once goes once.
const SETTLE: Duration = Duration::from_millis(250);
/// One peer, dialed and synced with.
const PEER_TIME: Duration = Duration::from_secs(120);
/// People dialed in a round, besides the space's storage machines: what
/// one has reaches the rest by them.
const PEOPLE: usize = 4;
/// Dialed when the user asks for a sync.
const ASKED: usize = 32;
/// How long one call waits for a join to end before it says "waiting".
/// One member asked for another's log tips.
const SWEEP_TIME: Duration = Duration::from_secs(15);
/// Under what the web client waits for an answer (20 seconds): it asks again.
const JOIN_POLL: Duration = Duration::from_secs(12);

fn net(e: stitch_space_net::Error) -> Error {
  Error::Config(format!("space: {e}"))
}

/// Where this node's spaces are, and how they find each other.
#[derive(Clone, Debug)]
pub(crate) struct Place {
  /// `<data>/spaces`.
  pub root: PathBuf,
  /// `<data>/identity/spaces-endpoint.key`.
  pub key: PathBuf,
  /// Direct addresses only (tests, a LAN).
  pub local: bool,
}

#[derive(Default)]
pub(crate) struct Net {
  up: tokio::sync::Mutex<Option<Arc<SpacesEndpoint>>>,
  /// Newcomers waiting for a person's yes, by the request's ID.
  requests: Mutex<BTreeMap<String, Request>>,
  /// Joins of this node's, going on or just ended.
  joins: Mutex<HashMap<String, watch::Receiver<Joining>>>,
  /// Addresses an invitation gave, for where nothing else finds them.
  hints: Mutex<HashMap<[u8; 32], EndpointHint>>,
  kick: Notify,
  /// The devices being synced with by the rounds, and whether to go again
  /// when done: each on its own, so that one asleep holds up no other.
  busy: Mutex<HashMap<(SpaceId, [u8; 32]), bool>>,
}

struct Request {
  who: JoinCandidate,
  answer: oneshot::Sender<JoinDecision>,
}

/// Someone who holds an invitation and asks to be let in.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinRequest {
  pub request: String,
  pub space: SpaceLine,
  pub who: MemberLine,
  /// The words both sides see when nobody is between them.
  pub words: String,
  pub reads_history: bool,
  /// The second person of the space.
  pub second: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Invited {
  pub space: SpaceLine,
  pub ticket: String,
  /// Seconds it lasts, while this node runs.
  pub lasts: u64,
  pub machine: bool,
}

/// How a join stands.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Joining {
  /// The inviter's node is being reached.
  Dialing,
  /// The inviter proved itself; a person there has to say yes.
  Waiting {
    inviter: String,
    words: String,
  },
  Joined(SpaceLine),
  Failed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinState {
  pub join: String,
  pub state: Joining,
}

/// One member's device, and how syncing with it went.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Synced {
  pub member: MemberLine,
  /// Records' contents that came in.
  pub records: usize,
  /// Nothing was left behind (a limit, something it did not have).
  pub complete: bool,
  pub error: Option<String>,
}

fn line_of(store: &Store, id: MemberId) -> MemberLine {
  super::member_line(store, id)
}

/// The endpoint, started now if it is not up; every space here is served
/// by it.
pub(crate) async fn up(spaces: &Arc<Spaces>, place: &Place) -> Result<Arc<SpacesEndpoint>> {
  let mut up = spaces.net.up.lock().await;
  if let Some(ep) = &*up {
    return Ok(ep.clone());
  }
  let (s, root) = (spaces.clone(), place.root.clone());
  blocking(move || {
    for (id, name) in all(&root)? {
      // One that cannot be opened does not keep the others down.
      if let Err(e) = s.entry(&root, id) {
        eprintln!("space {name}: {e}");
        continue;
      }
      let kept = root.join(id.to_string()).join("local/hints.json");
      if let Ok(hints) = read_json::<Vec<EndpointHint>>(&kept) {
        s.net.remember(&hints);
      }
    }
    Ok(())
  })
  .await?;
  let discovery = if place.local {
    Discovery::Local
  } else {
    Discovery::N0
  };
  let ep = SpacesEndpoint::bind(&place.key, discovery, spaces.manager.clone())
    .await
    .map_err(net)?;
  let ep = Arc::new(ep);
  *up = Some(ep.clone());
  drop(up);
  tokio::spawn(rounds(
    Arc::downgrade(spaces),
    Arc::downgrade(&ep),
    place.clone(),
  ));
  Ok(ep)
}

/// At the node's start, and once a space is made: the endpoint, only where
/// there is a space, and in each where it is dialed.
pub(crate) async fn start(spaces: Arc<Spaces>, place: Place) {
  let root = place.root.clone();
  let _ = tokio::task::spawn_blocking(move || change::finish(&root)).await;
  match all(&place.root) {
    Ok(l) if l.is_empty() => return,
    Ok(_) => {}
    Err(e) => eprintln!("spaces: {e}"),
  }
  let reached = async {
    let ep = up(&spaces, &place).await?;
    routes(&spaces, &ep, &place).await
  };
  if let Err(e) = reached.await {
    eprintln!("spaces: not reachable by the others: {e}");
  }
}

/// Stops serving, telling peers rather than leaving them to time out.
pub(crate) async fn stop(spaces: &Spaces) {
  if let Some(ep) = spaces.net.up.lock().await.take()
    && let Ok(ep) = Arc::try_unwrap(ep)
  {
    let _ = tokio::time::timeout(Duration::from_secs(2), ep.shutdown()).await;
  }
}

/// With no space here and none being joined, nothing of spaces runs: the
/// endpoint is closed, and the rounds end with it.
pub(super) async fn rest(spaces: &Spaces, place: &Place) {
  let mut up = spaces.net.up.lock().await;
  let joining = {
    let joins = spaces.net.joins.lock().expect("joins lock");
    joins
      .values()
      .any(|j| !matches!(*j.borrow(), Joining::Joined(_) | Joining::Failed(_)))
  };
  if joining || all(&place.root).map_or(true, |l| !l.is_empty()) {
    return;
  }
  let Some(mut ep) = up.take() else { return };
  // A call that still has it ends first.
  for _ in 0..50 {
    match Arc::try_unwrap(ep) {
      Ok(ep) => {
        let _ = tokio::time::timeout(Duration::from_secs(2), ep.shutdown()).await;
        // Its rounds end now, not at their next look.
        changed(spaces);
        return;
      }
      Err(held) => ep = held,
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
}

/// Whether the spaces' endpoint is up.
#[cfg(test)]
pub(super) async fn is_up(spaces: &Spaces) -> bool {
  spaces.net.up.lock().await.is_some()
}

/// Something was published, or someone let in: the others are synced with
/// soon.
pub(crate) fn changed(spaces: &Spaces) {
  spaces.net.kick.notify_one();
}

pub(super) async fn blocking<T: Send + 'static>(
  f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
  tokio::task::spawn_blocking(f)
    .await
    .map_err(|e| Error::Config(e.to_string()))?
}

/// Says, in each space, where this device is dialed, when it is not said
/// or was somewhere else.
async fn routes(spaces: &Arc<Spaces>, ep: &SpacesEndpoint, place: &Place) -> Result<()> {
  let (s, root, at) = (spaces.clone(), place.root.clone(), *ep.id().as_bytes());
  blocking(move || {
    for (id, name) in all(&root)? {
      let Ok(entry) = s.entry(&root, id) else {
        continue;
      };
      let mut e = entry.lock().expect("space lock");
      let e = &mut *e;
      let now = e
        .store
        .roster()
        .logs
        .get(&(e.member, e.log))
        .and_then(|l| l.route.as_ref())
        .map(|r| (r.endpoint, r.seq));
      if now.is_some_and(|(there, _)| there == at) {
        continue;
      }
      let seq = now.map_or(1, |(_, seq)| seq + 1);
      let said = route(id, e.member, e.log, &e.device_key, at, seq);
      if let Err(e) = e.store.ingest_statements(&[said]) {
        eprintln!("space {name}: saying where this device is: {e}");
      }
    }
    Ok(())
  })
  .await
}

impl Net {
  fn remember(&self, hints: &[EndpointHint]) {
    let mut known = self.hints.lock().expect("hints lock");
    for h in hints.iter().filter(|h| !h.addrs.is_empty()) {
      known.insert(h.endpoint, h.clone());
    }
  }
}

/// Takes a request out of the list when its newcomer stops waiting.
struct Asked {
  spaces: Weak<Spaces>,
  id: String,
}

impl Drop for Asked {
  fn drop(&mut self) {
    if let Some(s) = self.spaces.upgrade() {
      s.net
        .requests
        .lock()
        .expect("requests lock")
        .remove(&self.id);
    }
  }
}

/// Every newcomer is put to a person: an invitation alone lets nobody in.
fn approver(spaces: &Arc<Spaces>) -> JoinApprover {
  let spaces = Arc::downgrade(spaces);
  Arc::new(move |who: JoinCandidate| {
    let spaces = spaces.clone();
    Box::pin(async move {
      let (answer, answered) = oneshot::channel();
      let asked = Asked {
        spaces: spaces.clone(),
        id: hex(&random::<4>()),
      };
      match spaces.upgrade() {
        Some(s) => {
          s.net
            .requests
            .lock()
            .expect("requests lock")
            .insert(asked.id.clone(), Request { who, answer });
        }
        None => return JoinDecision::Deny,
      }
      answered.await.unwrap_or(JoinDecision::Deny)
    })
  })
}

pub(crate) async fn invite(
  spaces: &Arc<Spaces>,
  place: &Place,
  space: &str,
  machine: bool,
) -> Result<Invited> {
  let (id, name) = resolve(&place.root, space)?;
  change::stays(&place.root, id)?;
  let ep = up(spaces, place).await?;
  let (s, root) = (spaces.clone(), place.root.clone());
  let inviter = blocking(move || {
    let entry = s.entry(&root, id)?;
    let e = entry.lock().expect("space lock");
    Ok(line_of(&e.store, e.member).name)
  })
  .await?;
  let kind = if machine {
    MemberKind::Node {
      storage: true,
      compute: false,
    }
  } else {
    MemberKind::Person
  };
  let ticket = create_invite_for_kind(
    &spaces.manager,
    id,
    name.clone(),
    inviter,
    kind,
    vec![ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approver(spaces),
  )
  .map_err(net)?;
  Ok(Invited {
    space: SpaceLine {
      id: id.to_string(),
      name,
    },
    ticket: ticket.to_string(),
    lasts: DEFAULT_INVITE_TTL.as_secs(),
    machine,
  })
}

/// Who waits to be let in, to every space or one.
pub(crate) fn requests(
  spaces: &Spaces,
  place: &Place,
  space: Option<&str>,
) -> Result<Vec<JoinRequest>> {
  let only = space.map(|s| resolve(&place.root, s)).transpose()?;
  let names: HashMap<SpaceId, String> = all(&place.root)?.into_iter().collect();
  let waiting = spaces.net.requests.lock().expect("requests lock");
  Ok(
    waiting
      .iter()
      .filter(|(_, r)| only.as_ref().is_none_or(|(id, _)| *id == r.who.space))
      .map(|(id, r)| JoinRequest {
        request: id.clone(),
        space: SpaceLine {
          id: r.who.space.to_string(),
          name: names.get(&r.who.space).cloned().unwrap_or_default(),
        },
        who: MemberLine {
          id: super::short(&r.who.member),
          name: r.who.name.clone(),
          machine: !r.who.kind.is_person(),
        },
        words: r.who.sas.clone(),
        reads_history: r.who.reads_existing_history,
        second: r.who.is_second_member,
      })
      .collect(),
  )
}

/// A person's answer to a request.
pub(crate) fn admit(spaces: &Spaces, request: &str, yes: bool, can_act: bool) -> Result<()> {
  let Some(r) = spaces
    .net
    .requests
    .lock()
    .expect("requests lock")
    .remove(request)
  else {
    return refuse(format!("no one waits as `{request}` (they may have gone)"));
  };
  let answer = if yes {
    JoinDecision::Admit { can_act }
  } else {
    JoinDecision::Deny
  };
  r.answer
    .send(answer)
    .map_err(|_| Error::Config("they stopped waiting: invite them again".into()))
}

/// Starts joining by `ticket`: returns once the inviter's node has proven
/// itself (or why it did not); `joined` then waits for the end.
pub(crate) async fn join(
  spaces: &Arc<Spaces>,
  place: &Place,
  ticket: &str,
  name: Option<&str>,
  as_name: &str,
) -> Result<JoinState> {
  let ticket: SpaceInvite = ticket.parse().map_err(net)?;
  if !ticket.member_kind().is_person() {
    return refuse("this invitation is for a machine of the space, not for a person");
  }
  check_name("your name in it", as_name)?;
  let name = name.unwrap_or(&ticket.space_name).to_owned();
  check_name("the space's name", &name)?;
  let here = all(&place.root)?;
  if here.iter().any(|(id, _)| *id == ticket.space) {
    return refuse("you are in that space already");
  }
  if here.iter().any(|(_, n)| *n == name) {
    return refuse(format!(
      "there is a space `{name}` here already: give this one another name (--name)"
    ));
  }
  let ep = up(spaces, place).await?;
  spaces.net.remember(&ticket.endpoints);
  let id = hex(&random::<4>());
  let (tell, mut told) = watch::channel(Joining::Dialing);
  {
    let mut joins = spaces.net.joins.lock().expect("joins lock");
    joins.retain(|_, j| !matches!(*j.borrow(), Joining::Joined(_) | Joining::Failed(_)));
    joins.insert(id.clone(), told.clone());
  }
  let tell = Arc::new(tell);
  let seen = tell.clone();
  let confirm: JoinConfirmer = Arc::new(move |p: JoinProofInfo| {
    seen.send_replace(Joining::Waiting {
      inviter: p.inviter_name,
      words: p.sas,
    });
    Box::pin(async { true })
  });
  let (s, place, as_name) = (spaces.clone(), place.clone(), as_name.to_owned());
  tokio::spawn(async move {
    let done = async {
      let joined = ep
        .join_with_confirm(&ticket, as_name, Some(confirm))
        .await
        .map_err(net)?;
      let line = SpaceLine {
        id: joined.space.to_string(),
        name: name.clone(),
      };
      let s2 = s.clone();
      let root = place.root.clone();
      blocking(move || keep(&s2, &root, joined, name, &ticket.endpoints)).await?;
      changed(&s);
      Ok::<_, Error>(line)
    };
    let done = done.await;
    drop(ep);
    tell.send_replace(match done {
      Ok(line) => Joining::Joined(line),
      Err(e) => Joining::Failed(e.to_string()),
    });
    rest(&s, &place).await;
  });
  let _ = told.wait_for(|j| !matches!(j, Joining::Dialing)).await;
  let state = told.borrow().clone();
  Ok(JoinState { join: id, state })
}

/// Waits a while for a join to end, and says how it stands.
pub(crate) async fn joined(spaces: &Spaces, id: &str) -> Result<JoinState> {
  let j = spaces
    .net
    .joins
    .lock()
    .expect("joins lock")
    .get(id)
    .cloned();
  let Some(mut j) = j else {
    return refuse(format!("no join `{id}` here"));
  };
  let _ = tokio::time::timeout(
    JOIN_POLL,
    j.wait_for(|j| matches!(j, Joining::Joined(_) | Joining::Failed(_))),
  )
  .await;
  let state = j.borrow().clone();
  Ok(JoinState {
    join: id.to_owned(),
    state,
  })
}

/// Writes down a space just joined: made beside, then renamed.
fn keep(
  spaces: &Spaces,
  root: &Path,
  joined: JoinedSpace,
  name: String,
  hints: &[EndpointHint],
) -> Result<()> {
  private_dir(root)?;
  let tmp = root.join(format!(".new-{}", hex(&random::<8>())));
  let local = tmp.join("local");
  let made = (|| {
    private_dir(&local.join("drafts"))?;
    let key = |e: stitch_sig::Error| Error::Config(e.to_string());
    joined
      .member_key
      .save(&local.join("member.key"))
      .map_err(key)?;
    joined
      .device_key
      .save(&local.join("device.key"))
      .map_err(key)?;
    write_json(&local.join("log"), &joined.log.0)?;
    write_json(&local.join("hints.json"), &hints)?;
    write_json(&local.join("space.json"), &Local { name })?;
    let mut store = Store::join_with(
      &tmp.join("store"),
      joined.space,
      Caps::default(),
      kept(root, joined.space)?,
    )
    .map_err(failed)?;
    store
      .ingest_statements(&joined.statements)
      .map_err(failed)?;
    store.set_backlog(&joined.backlog_tips).map_err(failed)?;
    Ok::<_, Error>(())
  })();
  if let Err(e) = made {
    let _ = std::fs::remove_dir_all(&tmp);
    return Err(e);
  }
  let dir = root.join(joined.space.to_string());
  std::fs::rename(&tmp, &dir).map_err(io(&dir))?;
  spaces.entry(root, joined.space).map(drop)
}

/// The devices of the others to dial in `space`: its storage machines
/// first, then people, at most `people` of them, others each time.
fn peers(e: &SpaceEntry, own: &[u8; 32], people: usize) -> Vec<(MemberLine, [u8; 32])> {
  let roster = e.store.roster();
  let mut machines = Vec::new();
  let mut persons = Vec::new();
  for ((member, log), l) in &roster.logs {
    let Some(m) = roster.members.get(member) else {
      continue;
    };
    let Some(r) = &l.route else { continue };
    if !m.active
      || !m.kind.syncs_content()
      || !l.disowns.is_empty()
      || (*member, *log) == (e.member, e.log)
      || r.endpoint == *own
    {
      continue;
    }
    let to = (line_of(&e.store, *member), r.endpoint);
    if m.kind.is_person() {
      persons.push((random::<4>(), to));
    } else {
      machines.push(to);
    }
  }
  persons.sort_by_key(|(at, _)| *at);
  machines.extend(persons.into_iter().map(|(_, to)| to).take(people));
  machines
}

/// Whom to dial in `space`.
async fn others(
  spaces: &Arc<Spaces>,
  ep: &SpacesEndpoint,
  root: &Path,
  space: SpaceId,
  people: usize,
) -> Result<Vec<(MemberLine, [u8; 32])>> {
  let (s, root, own) = (spaces.clone(), root.to_owned(), *ep.id().as_bytes());
  blocking(move || {
    let entry = s.entry(&root, space)?;
    let e = entry.lock().expect("space lock");
    Ok(peers(&e, &own, people))
  })
  .await
}

/// Where a device is dialed.
fn hint(spaces: &Spaces, endpoint: [u8; 32]) -> EndpointHint {
  spaces
    .net
    .hints
    .lock()
    .expect("hints lock")
    .get(&endpoint)
    .cloned()
    .unwrap_or(EndpointHint {
      endpoint,
      addrs: vec![],
    })
}

/// Every device of the others that can be dialed (`ASKED` at most).
pub(super) async fn everyone(
  spaces: &Arc<Spaces>,
  ep: &SpacesEndpoint,
  place: &Place,
  space: SpaceId,
) -> Result<Vec<(MemberLine, [u8; 32])>> {
  others(spaces, ep, &place.root, space, ASKED).await
}

/// Asks every member that can be reached for the tips of `subject`'s logs
/// and takes what is new of them (`subject` too, when `them`). Who could
/// not be asked, of all who have the space's records.
pub(super) async fn sweep(
  spaces: &Arc<Spaces>,
  place: &Place,
  space: SpaceId,
  subject: MemberId,
  them: bool,
) -> Result<Vec<MemberLine>> {
  let ep = up(spaces, place).await?;
  let to = everyone(spaces, &ep, place, space).await?;
  let skip = super::short(&subject);
  let asked = to
    .into_iter()
    .filter(|(who, _)| them || who.id != skip)
    .map(|(who, to)| {
      let (ep, hint) = (&ep, hint(spaces, to));
      async move {
        let done = async { ep.sweep_tips(space, hint.to_addr()?, subject).await };
        let ok = matches!(tokio::time::timeout(SWEEP_TIME, done).await, Ok(Ok(_)));
        ok.then_some(who.id)
      }
    });
  let asked: Vec<String> = futures_util::future::join_all(asked)
    .await
    .into_iter()
    .flatten()
    .collect();
  let (s, root) = (spaces.clone(), place.root.clone());
  blocking(move || {
    let entry = s.entry(&root, space)?;
    let e = entry.lock().expect("space lock");
    let members = &e.store.roster().members;
    Ok(
      members
        .iter()
        .filter(|(id, m)| {
          m.active && m.kind.syncs_content() && **id != e.member && (them || **id != subject)
        })
        .map(|(id, _)| line_of(&e.store, *id))
        .filter(|l| !asked.contains(&l.id))
        .collect(),
    )
  })
  .await
}

/// Hands this node's departure to one device: whether it took it.
pub(super) async fn tell(
  spaces: &Spaces,
  ep: &SpacesEndpoint,
  space: SpaceId,
  endpoint: [u8; 32],
  statements: Vec<stitch_space::Signed>,
) -> std::result::Result<bool, String> {
  let hint = hint(spaces, endpoint);
  let done = async { ep.tell(space, hint.to_addr()?, statements).await };
  match tokio::time::timeout(PEER_TIME, done).await {
    Ok(done) => done.map_err(|e| e.to_string()),
    Err(_) => Err("no answer in time".into()),
  }
}

/// Syncs `space`, both ways, with one device: how many records' contents
/// came in, and whether that was all there is.
pub(super) async fn sync_with(
  spaces: &Spaces,
  ep: &SpacesEndpoint,
  space: SpaceId,
  endpoint: [u8; 32],
) -> std::result::Result<(usize, bool), String> {
  let hint = hint(spaces, endpoint);
  let done = async { ep.sync_peer_kept(space, hint.to_addr()?).await };
  match tokio::time::timeout(PEER_TIME, done).await {
    Ok(Ok(r)) => Ok((r.payloads_in, r.complete)),
    Ok(Err(e)) => Err(e.to_string()),
    Err(_) => Err("no answer in time".into()),
  }
}

/// What waits before a sync that failed is tried again, when there is news
/// for the others: one lost connection must not hold a message until the
/// next round. After these it does wait for that.
const RETRIES: [Duration; 4] = [
  Duration::from_millis(500),
  Duration::from_secs(2),
  Duration::from_secs(5),
  Duration::from_secs(15),
];

/// Syncs with one device beside everything else. One being synced with is
/// synced with once more after, for what came since. With `news` (something
/// was published here) a sync that fails is tried again soon.
fn sync_beside(
  spaces: &Arc<Spaces>,
  ep: &Arc<SpacesEndpoint>,
  space: SpaceId,
  to: [u8; 32],
  news: bool,
) {
  let key = (space, to);
  {
    let mut busy = spaces.net.busy.lock().expect("busy lock");
    if let Some(again) = busy.get_mut(&key) {
      *again |= news;
      return;
    }
    busy.insert(key, false);
  }
  let (spaces, ep) = (Arc::downgrade(spaces), Arc::downgrade(ep));
  tokio::spawn(until_given(
    news,
    {
      let spaces = spaces.clone();
      move || {
        let (spaces, ep) = (spaces.clone(), ep.clone());
        async move {
          let (s, ep) = (spaces.upgrade()?, ep.upgrade()?);
          Some(sync_with(&s, &ep, space, to).await.map(drop))
        }
      }
    },
    move |last| {
      let s = spaces.upgrade()?;
      let mut busy = s.net.busy.lock().expect("busy lock");
      let again = busy.get(&key) == Some(&true);
      if last && !again {
        busy.remove(&key);
      } else {
        busy.insert(key, false);
      }
      Some(again)
    },
  ));
}

/// Runs `sync` until what is new was given. `came` says whether more came
/// since it was last asked, and is told when this would be the end; none
/// from either: the node is going away.
async fn until_given<F: Future<Output = Option<std::result::Result<(), String>>>>(
  mut news: bool,
  sync: impl Fn() -> F,
  came: impl Fn(bool) -> Option<bool>,
) {
  let mut failed = 0;
  loop {
    let Some(done) = sync().await else { return };
    let wait = match &done {
      Ok(()) => None,
      Err(_) => RETRIES.get(failed).copied().filter(|_| news),
    };
    let Some(more) = came(wait.is_none()) else {
      return;
    };
    if more {
      // Something new: tried afresh.
      news = true;
      failed = 0;
      if done.is_err() {
        tokio::time::sleep(RETRIES[0]).await;
      }
      continue;
    }
    match (done, wait) {
      (Err(_), Some(wait)) => {
        failed += 1;
        tokio::time::sleep(wait).await;
      }
      (Err(e), None) if news => {
        eprintln!("spaces: a member's device was not reached, tried again in a minute: {e}");
        return;
      }
      _ => return,
    }
  }
}

/// The user asks for a sync now.
pub(crate) async fn sync(spaces: &Arc<Spaces>, place: &Place, space: &str) -> Result<Vec<Synced>> {
  let (id, _) = resolve(&place.root, space)?;
  let ep = up(spaces, place).await?;
  let to = others(spaces, &ep, &place.root, id, ASKED).await?;
  let each = to.into_iter().map(|(member, endpoint)| {
    let ep = &ep;
    async move {
      let done = sync_with(spaces, ep, id, endpoint).await;
      let (records, complete) = *done.as_ref().unwrap_or(&(0, false));
      Synced {
        member,
        records,
        complete,
        error: done.err(),
      }
    }
  });
  Ok(futures_util::future::join_all(each).await)
}

/// Syncs every space now and then, and soon after something is published
/// here. Ends with the node (it holds neither the spaces nor the endpoint).
async fn rounds(spaces: Weak<Spaces>, ep: Weak<SpacesEndpoint>, place: Place) {
  // What was published before the endpoint was up counts as news.
  let mut news = true;
  loop {
    {
      let (Some(s), Some(ep)) = (spaces.upgrade(), ep.upgrade()) else {
        return;
      };
      for (id, name) in all(&place.root).unwrap_or_default() {
        if change::leaving(&place.root, id) {
          let (s, ep, place) = (s.clone(), ep.clone(), place.clone());
          tokio::spawn(async move {
            match change::depart(&s, ep, &place, id).await {
              Ok(left) if left.gone => eprintln!("space {name}: left"),
              Ok(_) => {}
              Err(e) => eprintln!("space {name}: not left yet: {e}"),
            }
          });
          continue;
        }
        match others(&s, &ep, &place.root, id, PEOPLE).await {
          Ok(to) => to
            .into_iter()
            .for_each(|(_, to)| sync_beside(&s, &ep, id, to, news)),
          Err(e) => eprintln!("space {name}: {e}"),
        }
      }
    }
    // Waited for in turns, so that a node gone is noticed.
    news = false;
    let until = tokio::time::Instant::now() + EVERY;
    while tokio::time::Instant::now() < until {
      let Some(s) = spaces.upgrade() else { return };
      let kicked = tokio::time::timeout(Duration::from_secs(5), s.net.kick.notified())
        .await
        .is_ok();
      if ep.strong_count() == 0 {
        // The endpoint was closed, and another may be up since: its rounds
        // are whom this was for.
        if kicked {
          s.net.kick.notify_one();
        }
        return;
      }
      if kicked {
        drop(s);
        tokio::time::sleep(SETTLE).await;
        news = true;
        break;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::cell::{Cell, RefCell};
  use std::time::Duration;

  use super::{EVERY, until_given};

  /// Runs `until_given` with syncs that end as `script` says: when each
  /// was tried.
  async fn tried(news: bool, script: &[bool], came_at: Option<usize>) -> Vec<Duration> {
    let start = tokio::time::Instant::now();
    let at = RefCell::new(Vec::new());
    let told = Cell::new(false);
    until_given(
      news,
      || async {
        let n = at.borrow().len();
        at.borrow_mut().push(start.elapsed());
        Some(match script.get(n) {
          Some(true) => Ok(()),
          _ => Err("lost".into()),
        })
      },
      |_| Some(came_at == Some(at.borrow().len()) && !told.replace(true)),
    )
    .await;
    at.into_inner()
  }

  /// A push that fails once is made again at once, not at the next round.
  #[tokio::test(start_paused = true)]
  async fn a_push_that_fails_is_tried_again_soon() {
    let at = tried(true, &[false, true], None).await;
    assert_eq!(at.len(), 2);
    assert!(at[1] <= Duration::from_secs(1), "{at:?}");
  }

  /// One who is away is tried a few times, then left to the rounds; with
  /// nothing new, once.
  #[tokio::test(start_paused = true)]
  async fn one_who_is_away_is_not_dialed_for_ever() {
    let at = tried(true, &[], None).await;
    assert_eq!(at.len(), 5);
    assert!(*at.last().unwrap() < EVERY, "{at:?}");
    assert_eq!(tried(false, &[], None).await.len(), 1);
  }

  /// What is published during a sync goes after it, a failed one too.
  #[tokio::test(start_paused = true)]
  async fn what_comes_during_a_sync_goes_after_it() {
    assert_eq!(tried(true, &[true, true], Some(1)).await.len(), 2);
    let at = tried(false, &[false, true], Some(1)).await;
    assert_eq!(at.len(), 2);
    assert!(at[1] <= Duration::from_secs(1), "{at:?}");
  }

  /// `stitch-space-net` cannot reach the personal node (its crate graph is
  /// tested); this file is in the crate that can, and must not.
  #[test]
  fn nothing_of_the_personal_node_is_named_here() {
    let code = include_str!("net.rs")
      .split("#[cfg(test)]")
      .next()
      .expect("the code");
    for word in [
      "Shared",
      "NodeState",
      "node_state",
      "stitch_net",
      "stitch_store",
      "stitch_records",
      "crate::node",
      "BlobStore",
      "vault",
    ] {
      assert!(!code.contains(word), "{word}");
    }
    for l in code.lines().filter(|l| l.contains("crate::")) {
      assert_eq!(l.trim(), "use crate::{Error, Result};");
    }
  }
}
