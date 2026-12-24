//! What has to outlive the node's process, in one small file: phones in
//! their user's hands, display streams that may still run, and the calls an
//! action was sent for.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::Result;

/// Calls kept.
const KEPT: usize = 200;

/// A tool call of a thread's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Call {
  pub thread: String,
  pub call: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct State {
  /// Phones their user has, each with the token of who gave it to them.
  pub held: BTreeMap<String, String>,
  pub streaming: BTreeSet<String>,
  pub sent: Vec<Call>,
}

impl State {
  /// Something is about to be sent for `call`.
  pub fn note(&mut self, call: Call) {
    if self.sent.last() != Some(&call) {
      self.sent.push(call);
      let over = self.sent.len().saturating_sub(KEPT);
      self.sent.drain(..over);
    }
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
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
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
  pub fn change(&self, f: impl FnOnce(&mut State)) -> Result<()> {
    let mut state = self.state.lock().expect("phone state lock");
    let mut new = state.clone();
    f(&mut new);
    if let Some(file) = &self.file {
      write(file, &new).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    *state = new;
    Ok(())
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
  std::fs::rename(&new, file)
}
