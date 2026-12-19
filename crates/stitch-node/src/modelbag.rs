//! Shuffle bags for the model roles' pools (design §2.7, "Pools"): a role
//! may hold several models, and each new thread draws the next from a
//! shuffled bag, every model once before any comes again, none twice in a
//! row across a reshuffle. A bag is this node's own (`model-bags.json` in
//! its data directory, never synced: two nodes drawing from one bag would
//! be a merge problem for nothing), one per role and lane: the user's
//! chats and agents' spawns rotate apart, so a delegation tree does not
//! eat the rotation of the next chats. A pool of one has no bag.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

/// Whose threads draw: the user's chats, or what agents and schedules start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
  Interactive,
  Delegated,
}

impl Lane {
  fn name(self) -> &'static str {
    match self {
      Lane::Interactive => "interactive",
      Lane::Delegated => "delegated",
    }
  }
}

/// One bag: the pool it was filled from (a changed pool starts it over),
/// what is left of this round in order, and the last model drawn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Bag {
  #[serde(default)]
  pool: Vec<String>,
  #[serde(default)]
  left: Vec<String>,
  #[serde(default)]
  last: Option<String>,
}

impl Bag {
  /// Filled for `pool`: left as it is when it holds a round of that pool,
  /// else shuffled anew (`pick(n)`: a number below `n`), its first not the
  /// last drawn.
  fn fill(&mut self, pool: &[String], pick: &mut dyn FnMut(usize) -> usize) {
    if self.pool != pool {
      self.pool = pool.to_vec();
      self.left.clear();
    }
    if !self.left.is_empty() {
      return;
    }
    let mut round = pool.to_vec();
    for i in (1..round.len()).rev() {
      round.swap(i, pick(i + 1).min(i));
    }
    if round.len() > 1 && round.first() == self.last.as_ref() {
      let other = 1 + pick(round.len() - 1).min(round.len() - 2);
      round.swap(0, other);
    }
    self.left = round;
  }

  /// The next model of `pool`, not taken.
  pub(crate) fn peek(
    &mut self,
    pool: &[String],
    pick: &mut dyn FnMut(usize) -> usize,
  ) -> Option<String> {
    self.fill(pool, pick);
    self.left.first().cloned()
  }

  /// Takes the next model of `pool` that `fits`: the first of what is left
  /// of the round, else (the round holds none) any of the pool, the round
  /// left as it is. `None`: no model of the pool fits.
  pub(crate) fn draw(
    &mut self,
    pool: &[String],
    fits: &dyn Fn(&str) -> bool,
    pick: &mut dyn FnMut(usize) -> usize,
  ) -> Option<String> {
    self.fill(pool, pick);
    let drawn = match self.left.iter().position(|m| fits(m)) {
      Some(i) => self.left.remove(i),
      None => {
        let fitting: Vec<&String> = pool.iter().filter(|m| fits(m)).collect();
        if fitting.is_empty() {
          return None;
        }
        fitting[pick(fitting.len()).min(fitting.len() - 1)].clone()
      }
    };
    self.last = Some(drawn.clone());
    Some(drawn)
  }

  /// Takes `model` out of the round when it is its next (a client started
  /// a chat on the model it was shown); whether it was.
  pub(crate) fn take(&mut self, pool: &[String], model: &str) -> bool {
    if self.pool == pool && self.left.first().is_some_and(|m| m == model) {
      self.left.remove(0);
      self.last = Some(model.to_owned());
      true
    } else {
      false
    }
  }

  /// Moves on from the next model without running it (a reroll): it goes
  /// to the end of the round, or the round is shuffled anew when it was
  /// its last.
  pub(crate) fn skip(&mut self, pool: &[String], pick: &mut dyn FnMut(usize) -> usize) {
    self.fill(pool, pick);
    if self.left.len() > 1 {
      let head = self.left.remove(0);
      self.left.push(head);
    } else if let Some(head) = self.left.pop() {
      let last = self.last.replace(head);
      self.fill(pool, pick);
      self.last = last;
    }
  }
}

/// A node's bags, by `role/lane`, as kept in `model-bags.json`.
type Bags = BTreeMap<String, Bag>;

/// Every node of this process (tests run several), by data directory.
static NODES: LazyLock<Mutex<HashMap<PathBuf, Bags>>> = LazyLock::new(Default::default);

fn file(data: &Path) -> PathBuf {
  data.join("model-bags.json")
}

/// A number below `n`, from the system's randomness.
fn system_pick(n: usize) -> usize {
  use ring::rand::SecureRandom;
  let mut bytes = [0u8; 8];
  if n < 2 || ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
    return 0;
  }
  (u64::from_le_bytes(bytes) % n as u64) as usize
}

/// Runs `f` on the bag of `role` and `lane` of the node at `data`, read
/// from its file the first time and written back when `f` changed it.
pub(crate) fn with<T>(
  data: &Path,
  role: &str,
  lane: Lane,
  f: impl FnOnce(&mut Bag, &mut dyn FnMut(usize) -> usize) -> T,
) -> T {
  let mut nodes = NODES.lock().expect("model bags lock");
  let bags = nodes.entry(data.to_path_buf()).or_insert_with(|| {
    std::fs::read(file(data))
      .ok()
      .and_then(|b| serde_json::from_slice(&b).ok())
      .unwrap_or_default()
  });
  let bag = bags.entry(format!("{role}/{}", lane.name())).or_default();
  let before = bag.clone();
  let out = f(bag, &mut system_pick);
  if *bag != before {
    // Lost with a crash at worst: the round starts over.
    let tmp = file(data).with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(bags)
      && std::fs::write(&tmp, bytes).is_ok()
    {
      let _ = std::fs::rename(&tmp, file(data));
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn pool(n: &[&str]) -> Vec<String> {
    n.iter().map(|m| (*m).to_owned()).collect()
  }

  /// A deterministic `pick`: a small generator, so the tests see many
  /// orders without the system's randomness.
  fn picker(seed: u64) -> impl FnMut(usize) -> usize {
    let mut x = seed.wrapping_mul(2).wrapping_add(1);
    move |n| {
      x = x
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
      ((x >> 33) % n.max(1) as u64) as usize
    }
  }

  #[test]
  fn every_model_comes_once_a_round_and_never_twice_in_a_row() {
    let p = pool(&["a", "b", "c"]);
    for seed in 0..200 {
      let mut pick = picker(seed);
      let mut bag = Bag::default();
      let drawn: Vec<String> = (0..12)
        .map(|_| bag.draw(&p, &|_| true, &mut pick).unwrap())
        .collect();
      for round in drawn.chunks(3) {
        let mut r = round.to_vec();
        r.sort();
        assert_eq!(r, p, "seed {seed}: {drawn:?}");
      }
      assert!(
        drawn.windows(2).all(|w| w[0] != w[1]),
        "seed {seed}: {drawn:?}"
      );
    }
  }

  #[test]
  fn a_pool_of_one_or_none() {
    let mut pick = picker(1);
    let mut bag = Bag::default();
    let one = pool(&["a"]);
    assert_eq!(bag.draw(&one, &|_| true, &mut pick), Some("a".into()));
    assert_eq!(bag.draw(&one, &|_| true, &mut pick), Some("a".into()));
    assert_eq!(bag.draw(&[], &|_| true, &mut pick), None);
    assert_eq!(bag.peek(&[], &mut pick), None);
  }

  #[test]
  fn a_peek_shows_what_the_next_draw_takes() {
    let p = pool(&["a", "b", "c"]);
    let mut pick = picker(7);
    let mut bag = Bag::default();
    for _ in 0..10 {
      let shown = bag.peek(&p, &mut pick).unwrap();
      assert_eq!(bag.peek(&p, &mut pick).as_ref(), Some(&shown));
      assert_eq!(bag.draw(&p, &|_| true, &mut pick), Some(shown));
    }
  }

  #[test]
  fn a_changed_pool_starts_the_round_over() {
    let mut pick = picker(3);
    let mut bag = Bag::default();
    bag.draw(&pool(&["a", "b", "c"]), &|_| true, &mut pick);
    let p = pool(&["x", "y"]);
    let mut two = vec![
      bag.draw(&p, &|_| true, &mut pick).unwrap(),
      bag.draw(&p, &|_| true, &mut pick).unwrap(),
    ];
    two.sort();
    assert_eq!(two, p);
  }

  #[test]
  fn a_draw_takes_what_fits_and_leaves_the_rest_of_the_round() {
    let p = pool(&["a", "b", "c"]);
    let mut pick = picker(5);
    let mut bag = Bag::default();
    assert_eq!(bag.draw(&p, &|m| m == "c", &mut pick), Some("c".into()));
    // The round holds no `c` now: one is drawn all the same, the round kept.
    let left = bag.left.clone();
    assert_eq!(bag.draw(&p, &|m| m == "c", &mut pick), Some("c".into()));
    assert_eq!(bag.left, left);
    assert_eq!(bag.draw(&p, &|m| m == "z", &mut pick), None);
    let mut rest = vec![
      bag.draw(&p, &|_| true, &mut pick).unwrap(),
      bag.draw(&p, &|_| true, &mut pick).unwrap(),
    ];
    rest.sort();
    assert_eq!(rest, pool(&["a", "b"]));
  }

  #[test]
  fn the_model_shown_is_taken_and_a_reroll_moves_on() {
    let p = pool(&["a", "b", "c"]);
    let mut pick = picker(11);
    let mut bag = Bag::default();
    let shown = bag.peek(&p, &mut pick).unwrap();
    bag.skip(&p, &mut pick);
    let next = bag.peek(&p, &mut pick).unwrap();
    assert_ne!(next, shown);
    assert!(!bag.take(&p, &shown), "no longer the next");
    assert!(bag.take(&p, &next));
    assert_ne!(bag.peek(&p, &mut pick), Some(next));
    // Skipping the last of a round shows another model, not the same.
    let mut bag = Bag::default();
    let two = pool(&["a", "b"]);
    for _ in 0..6 {
      let shown = bag.peek(&two, &mut pick).unwrap();
      bag.skip(&two, &mut pick);
      assert_ne!(bag.peek(&two, &mut pick), Some(shown));
    }
  }

  #[test]
  fn bags_are_kept_per_node_role_and_lane() {
    let dir = tempfile::tempdir().unwrap();
    let p = pool(&["a", "b", "c"]);
    let first = with(dir.path(), "default", Lane::Interactive, |b, pick| {
      b.peek(&p, pick).unwrap()
    });
    // Another lane's draws leave it alone.
    for _ in 0..5 {
      with(dir.path(), "default", Lane::Delegated, |b, pick| {
        b.draw(&p, &|_| true, pick)
      });
    }
    let again = with(dir.path(), "default", Lane::Interactive, |b, pick| {
      b.peek(&p, pick).unwrap()
    });
    assert_eq!(first, again);
    // Written: another process reads the same round.
    let kept: Bags = serde_json::from_slice(&std::fs::read(file(dir.path())).unwrap()).unwrap();
    assert_eq!(kept["default/interactive"].left.first(), Some(&first));
  }
}
