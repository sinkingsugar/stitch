//! What has to outlive the node's process, in one small file: phones in
//! their user's hands, display streams that may still run, and the calls an
//! action was sent for.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::Result;

/// How long calls are kept, counted when another is noted: far longer than one
/// may run, so that none goes while it could be run again. Not counted from
/// the node's start: it may have been down for longer.
const KEPT_SECS: u64 = 24 * 60 * 60;
const VERSION: u32 = 1;

/// A tool call of a thread's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Call {
  pub thread: String,
  pub call: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct State {
  /// Asked for in the file: something else's is not taken for an empty one.
  version: u32,
  /// Phones their user has, each with the token of who gave it to them.
  pub held: BTreeMap<String, String>,
  pub streaming: BTreeSet<String>,
  /// Each with when, in seconds since 1970.
  pub sent: Vec<(Call, u64)>,
}

impl Default for State {
  fn default() -> Self {
    State {
      version: VERSION,
      held: BTreeMap::new(),
      streaming: BTreeSet::new(),
      sent: Vec::new(),
    }
  }
}

impl State {
  /// Something is about to be sent for `call`.
  pub fn note(&mut self, call: Call) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |d| d.as_secs());
    self
      .sent
      .retain(|(c, at)| *c != call && now.saturating_sub(*at) < KEPT_SECS);
    self.sent.push((call, now));
  }
}

pub(crate) struct Kept {
  file: Option<PathBuf>,
  state: Mutex<State>,
}

impl Kept {
  /// An error when the file is there and cannot be read: a phone may be in
  /// its user's hands.
  pub fn open(file: Option<PathBuf>) -> Result<Self> {
    let state = match file.as_deref().map(std::fs::read) {
      None => State::default(),
      Some(Err(e)) if e.kind() == ErrorKind::NotFound => State::default(),
      Some(read) => read
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<State>(&b).map_err(|e| e.to_string()))
        .and_then(|s| match s.version {
          VERSION => Ok(s),
          v => Err(format!("version {v}, this node knows {VERSION}")),
        })
        .map_err(|e| {
          let file = file.as_deref().unwrap_or(Path::new("")).display();
          format!(
            "{file} cannot be read ({e}), so whether the user has the phone is not known: ask \
             them; they delete the file and restart the node to go on"
          )
        })?,
    };
    Ok(Kept {
      file,
      state: Mutex::new(state),
    })
  }

  pub fn read<T>(&self, f: impl FnOnce(&State) -> T) -> T {
    f(&self.state.lock().expect("phone state lock"))
  }

  /// Changes it, on disk first: nothing changed when that fails.
  pub fn change<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T> {
    let mut state = self.state.lock().expect("phone state lock");
    let mut new = state.clone();
    let out = f(&mut new);
    if let Some(file) = &self.file {
      write(file, &new).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    *state = new;
    Ok(out)
  }
}

fn write(file: &Path, state: &State) -> std::io::Result<()> {
  if let Some(dir) = file.parent() {
    std::fs::create_dir_all(dir)?;
  }
  let new = file.with_extension("new");
  let mut f = std::fs::File::create(&new)?;
  f.write_all(&serde_json::to_vec(state)?)?;
  f.sync_all()?;
  std::fs::rename(&new, file)?;
  // The renaming too, where a directory can be synced.
  if let Some(dir) = file.parent()
    && let Ok(dir) = std::fs::File::open(dir)
  {
    let _ = dir.sync_all();
  }
  Ok(())
}
