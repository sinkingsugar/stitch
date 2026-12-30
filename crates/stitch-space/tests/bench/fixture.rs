//! A big space, generated log by log so that it is never held whole in
//! memory: 50 members (3 admins), 200 logs, about 2,000 trust statements,
//! and as many records as asked for, in a mix a team would write: posts
//! (two in five a reply), attempts, withdrawals, erasures, designations,
//! restores; two members removed with pins, one departed, two devices
//! revoked, three logs forked.
#![allow(dead_code)]

use stitch_space::statement::DeviceReason;
use stitch_space::{
  Checkpoint, Hash, LogId, LogWriter, MemberId, Payload, Post, RecordHash, SecretBundle, Signed,
  Signer, SpaceId, found, kind, write,
};

pub const MEMBERS: usize = 50;
pub const LOGS_EACH: usize = 4;
pub const ADMINS: usize = 3;
/// Members whose admission lets the space's acts.
pub const ACTORS: usize = 10;
/// Devices each member retired over the years: a revocation each.
const RETIRED: u16 = 30;

/// SplitMix64.
pub struct Rng(pub u64);

impl Rng {
  pub fn next(&mut self) -> u64 {
    self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = self.0;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
  }
  pub fn below(&mut self, n: usize) -> usize {
    (self.next() % n.max(1) as u64) as usize
  }
}

/// A sample of what was written, of bounded size.
struct Pool<T> {
  items: Vec<T>,
  cap: usize,
  seen: usize,
}

impl<T: Copy> Pool<T> {
  fn new(cap: usize) -> Self {
    Pool {
      items: Vec::new(),
      cap,
      seen: 0,
    }
  }
  fn put(&mut self, x: T, rng: &mut Rng) {
    self.seen += 1;
    if self.items.len() < self.cap {
      self.items.push(x);
    } else if rng.below(self.seen) < self.cap {
      let i = rng.below(self.cap);
      self.items[i] = x;
    }
  }
  fn pick(&self, rng: &mut Rng) -> Option<T> {
    (!self.items.is_empty()).then(|| self.items[rng.below(self.items.len())])
  }
}

/// What one sync brings of one log: headers oldest first, the payloads of
/// its contributions, the checkpoints over its tips.
pub struct LogBatch {
  pub member: MemberId,
  pub log: LogId,
  pub headers: Vec<(RecordHash, Vec<u8>)>,
  pub payloads: Vec<(RecordHash, Payload)>,
  pub checkpoints: Vec<Checkpoint>,
}

struct GLog {
  member: usize,
  device: usize,
  writer: LogWriter,
  /// The entry a later removal or revocation pins.
  pin: Option<RecordHash>,
}

pub struct Fixture {
  pub space: SpaceId,
  pub genesis: Signed,
  pub head: Hash,
  keys: Vec<SecretBundle>,
  devices: Vec<SecretBundle>,
  pub members: Vec<MemberId>,
  logs: Vec<GLog>,
  rng: Rng,
  salt: u64,
  words: Vec<String>,
  posts: Pool<(RecordHash, usize)>,
  own: Vec<Pool<RecordHash>>,
  withdrawals: Pool<(RecordHash, usize)>,
  pub per_log: usize,
}

impl Fixture {
  /// The space and its trust statements; no record yet.
  pub fn new(records: usize) -> (Fixture, Vec<Signed>) {
    let keys: Vec<SecretBundle> = (0..MEMBERS as u8)
      .map(|i| SecretBundle::from_seeds(&[i.wrapping_mul(29).wrapping_add(3); 64]))
      .collect();
    let devices: Vec<SecretBundle> = (0..16u8)
      .map(|i| SecretBundle::from_seeds(&[i.wrapping_mul(31).wrapping_add(200); 64]))
      .collect();
    let genesis = found(&keys[0], "founder", [5; 32], 0);
    let space = SpaceId::of_genesis(genesis.hash());
    let members: Vec<MemberId> = keys
      .iter()
      .map(|k| MemberId::derive(&space, k.public()))
      .collect();
    let founder = Signer::new(space, &keys[0], 0);
    let mut statements = vec![genesis.clone()];
    for (i, k) in keys.iter().enumerate().skip(1) {
      let adm = founder.admission(genesis.hash(), k.public(), &format!("m{i}"), 1, i < ACTORS);
      statements.push(founder.sign(&adm));
    }
    let admins = (0..ADMINS)
      .map(|i| Signer::new(space, &keys[i], 0).admin())
      .collect();
    let authority = founder.sign(&founder.authority(&[genesis.hash()], admins));
    let head = authority.hash();
    statements.push(authority);
    let mut logs = Vec::new();
    for (m, k) in keys.iter().enumerate() {
      let me = Signer::new(space, k, 0);
      for l in 0..LOGS_EACH {
        let mut id = [0u8; 16];
        id[0] = m as u8;
        id[1] = l as u8;
        id[2] = 0xb5;
        let device = (m * LOGS_EACH + l) % devices.len();
        statements.push(me.sign(&me.delegation(LogId(id), devices[device].public())));
        let mut endpoint = [l as u8; 32];
        endpoint[0] = m as u8;
        statements.push(write::route(
          space,
          members[m],
          LogId(id),
          &devices[device],
          endpoint,
          1,
        ));
        logs.push(GLog {
          member: m,
          device,
          writer: LogWriter::new(space, members[m], LogId(id)),
          pin: None,
        });
      }
    }
    for (m, k) in keys.iter().enumerate() {
      let me = Signer::new(space, k, 0);
      for r in 0..RETIRED {
        let mut id = [0u8; 16];
        id[0] = m as u8;
        id[1..3].copy_from_slice(&r.to_le_bytes());
        id[3] = 0x0d;
        statements.push(me.sign(&me.revocation(head, LogId(id), None, DeviceReason::Retired)));
      }
    }
    let mut rng = Rng(0x5ace);
    let syllables = [
      "ka", "to", "mi", "ren", "sol", "va", "che", "dor", "lin", "pa", "zu", "fe", "gro", "ni",
      "ta", "bel", "os", "qui", "ham", "ex",
    ];
    let words = (0..2000)
      .map(|_| {
        (0..2 + rng.below(2))
          .map(|_| syllables[rng.below(syllables.len())])
          .collect::<String>()
      })
      .collect();
    let f = Fixture {
      space,
      genesis,
      head,
      keys,
      devices,
      members,
      logs,
      rng,
      salt: 0,
      words,
      posts: Pool::new(4096),
      own: (0..MEMBERS).map(|_| Pool::new(128)).collect(),
      withdrawals: Pool::new(256),
      per_log: records / (MEMBERS * LOGS_EACH),
    };
    (f, statements)
  }

  /// The device a log is delegated to.
  pub fn device_of(&self, member: MemberId, log: LogId) -> stitch_space::KeyId {
    let l = self
      .logs
      .iter()
      .find(|l| l.writer.member() == member && l.writer.log() == log);
    self.devices[l.expect("a log").device].key_id()
  }

  pub fn logs(&self) -> usize {
    self.logs.len()
  }

  /// A word about one post in a hundred has.
  pub fn common_word(&self) -> &str {
    &self.words[7]
  }

  fn text(&mut self) -> String {
    let n = 12 + self.rng.below(20);
    let mut s = String::new();
    for _ in 0..n {
      s.push_str(&self.words[self.rng.below(self.words.len())]);
      s.push(' ');
    }
    s
  }

  fn entry(&mut self, i: usize, batch: &mut LogBatch) {
    let m = self.logs[i].member;
    let head = self.head;
    let r = self.rng.below(100);
    let own = self.own[m].pick(&mut self.rng);
    let any = self.posts.pick(&mut self.rng);
    let hidden = self.withdrawals.pick(&mut self.rng);
    let w = &mut self.logs[i].writer;
    let written = match (r, own, any, hidden) {
      (0..=3, Some(t), _, _) => {
        let x = w.withdraw(head, t).expect("a withdrawal");
        self.withdrawals.put((x.hash, m), &mut self.rng);
        x
      }
      (4..=5, _, Some((t, by)), _) if m < ADMINS && by != m => w.erase(head, t).expect("an erase"),
      (6, _, Some((t, _)), _) if m < ACTORS => w.act(head, kind::DESIGNATE, t).expect("an act"),
      (7, _, _, Some((t, by))) if m < ADMINS && by != m => w.restore(head, t).expect("a restore"),
      _ => {
        let mut post = Post::text(&self.text());
        if r % 5 < 2 {
          post.replies_to = any.map(|(t, _)| t);
        }
        if r.is_multiple_of(7) {
          post.title = Some(self.text().chars().take(24).collect());
        }
        self.salt += 1;
        let payload = Payload {
          salt: *blake3::hash(&self.salt.to_le_bytes()).as_bytes(),
          bytes: post.encode(),
        };
        let k = if (8..=13).contains(&r) {
          kind::ATTEMPT
        } else {
          kind::POST
        };
        let w = &mut self.logs[i].writer;
        let x = w
          .contribution(head, k, payload.reference())
          .expect("a post");
        self.posts.put((x.hash, m), &mut self.rng);
        self.own[m].put(x.hash, &mut self.rng);
        batch.payloads.push((x.hash, payload));
        x
      }
    };
    batch.headers.push((written.hash, written.bytes));
  }

  fn batch(&self, i: usize) -> LogBatch {
    LogBatch {
      member: self.logs[i].writer.member(),
      log: self.logs[i].writer.log(),
      headers: vec![],
      payloads: vec![],
      checkpoints: vec![],
    }
  }

  fn seal(&self, i: usize, batch: &mut LogBatch) {
    let l = &self.logs[i];
    let c = l.writer.checkpoint(&self.devices[l.device]);
    batch.checkpoints.push(c.expect("an entry"));
  }

  /// The whole of log `i`, once.
  pub fn log(&mut self, i: usize) -> LogBatch {
    let mut batch = self.batch(i);
    let n = self.per_log.max(1);
    for at in 0..n {
      self.entry(i, &mut batch);
      // What a removal or a revocation will pin: a little before the tip.
      if at + 1 == n.saturating_sub(n / 50 + 1).max(1) {
        self.logs[i].pin = batch.headers.last().map(|h| h.0);
      }
      // Three logs fork a few entries before their end.
      if at + 6 == n && [41, 87, 133].contains(&i) {
        let trunk = self.logs[i].writer.clone();
        for _ in 0..3 {
          self.entry(i, &mut batch);
        }
        self.seal(i, &mut batch);
        self.logs[i].writer = trunk;
      }
    }
    self.seal(i, &mut batch);
    batch
  }

  /// `n` more entries at the tip of log `i`.
  pub fn more(&mut self, i: usize, n: usize) -> LogBatch {
    let mut batch = self.batch(i);
    for _ in 0..n {
      self.entry(i, &mut batch);
    }
    self.seal(i, &mut batch);
    batch
  }

  fn pins(&self, m: usize, skip: usize) -> Vec<(LogId, RecordHash)> {
    self
      .logs
      .iter()
      .filter(|l| l.member == m)
      .skip(skip)
      .filter_map(|l| l.pin.map(|p| (l.writer.log(), p)))
      .collect()
  }

  /// The removal of member `m` by the founder, pinning three of their
  /// four logs a little before their tips.
  pub fn removal(&self, m: usize) -> Signed {
    let founder = Signer::new(self.space, &self.keys[0], 0);
    founder.sign(&founder.removal(self.head, self.members[m], self.pins(m, 1)))
  }

  /// What happened to members since: two removed, one departed, two
  /// devices revoked.
  pub fn endings(&self) -> Vec<Signed> {
    let mut out = vec![self.removal(MEMBERS - 1), self.removal(MEMBERS - 2)];
    let m = MEMBERS - 3;
    let leaver = Signer::new(self.space, &self.keys[m], 0);
    out.push(leaver.sign(&leaver.departure(self.head, self.pins(m, 0))));
    let m = MEMBERS - 4;
    let owner = Signer::new(self.space, &self.keys[m], 0);
    for (log, pin) in self.pins(m, 2) {
      out.push(owner.sign(&owner.revocation(self.head, log, Some(pin), DeviceReason::Lost)));
    }
    out
  }
}

impl Fixture {
  /// A new roster head that lists one more admin: what makes every act
  /// of the space be judged again.
  pub fn another_admin(&self) -> Signed {
    let founder = Signer::new(self.space, &self.keys[0], 0);
    let admins = (0..=ADMINS)
      .map(|i| Signer::new(self.space, &self.keys[i], 0).admin())
      .collect();
    founder.sign(&founder.authority(&[self.head], admins))
  }
}
