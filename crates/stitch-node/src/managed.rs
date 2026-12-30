//! Offline places created by the embedded app. Names are labels only;
//! never use one as a component of a real filesystem path.
use std::{fs, path::Path};

use crate::{
  Error, NodeHandle, Result, folders,
  place::{self, Place},
};

fn storage(dir: &Path) -> Result<()> {
  match fs::create_dir(dir) {
    Ok(()) => Ok(()),
    Err(e)
      if e.kind() == std::io::ErrorKind::AlreadyExists
        && dir.symlink_metadata().is_ok_and(|m| m.is_dir()) =>
    {
      Ok(())
    }
    Err(e) => Err(Error::io(dir.display())(e)),
  }
}

impl NodeHandle {
  /// Called serially under the app's node lock, on its blocking pool.
  pub fn create_place(&self, name: &str, project: bool) -> Result<Place> {
    let clean = name.trim();
    if clean.is_empty()
      || clean.starts_with('.')
      || clean.len() > 128
      || clean.contains(['/', '\\', ':'])
      || name.chars().any(char::is_control)
    {
      return Err(Error::Config(
        "Choose a short name without paths, a leading dot or control characters.".into(),
      ));
    }
    let name = clean;
    let s = self.shared();
    let state = s.state();
    let here = state.node.as_str();
    let places = s.places();
    let lower = name.to_lowercase();
    if places.listed().any(|p| p.name.to_lowercase() == lower)
      || places
        .folders
        .managed(here)
        .any(|p| p.label(here, &places).to_lowercase() == lower)
    {
      return Err(Error::Config(format!(
        "A place named {name} already exists."
      )));
    }
    let home = state
      .home()
      .ok_or_else(|| Error::Config("no home workspace here".into()))?;
    let id = stitch_records::RecordId::random(jiff::Timestamp::now(), &state.node);
    if project {
      #[cfg(any(mobile, test))]
      return create_project(s, name, &id.to_string());
      #[cfg(not(any(mobile, test)))]
      return Err(Error::Config(
        "Local project creation requires a mobile device.".into(),
      ));
    }
    let key = format!("{here}:/.stitch-places/{id}/{name}");
    storage(&s.data.join("folders"))?;
    let files = folders::copy_dir(&s.data, &key);
    let parent = files.parent().expect("copy directory has a parent");
    fs::create_dir(parent).map_err(Error::io(parent.display()))?;
    fs::create_dir(&files).map_err(Error::io(files.display()))?;
    home.publish(&state.node, place::sync_draft(&state.node, &key, false)?)?;
    state.index.lock().expect("index lock").refresh(&home)?;
    Ok(Place::Folder(key))
  }
}

#[cfg(any(mobile, test))]
fn create_project(s: &crate::node::Shared, name: &str, nonce: &str) -> Result<Place> {
  let base = s.data.join("checkouts");
  storage(&base)?;
  let temp = tempfile::tempdir_in(&base).map_err(Error::io(base.display()))?;
  let err = |e: gix::Error| Error::Config(e.to_string());
  let repo: gix::Repository = gix::ThreadSafeRepository::init_opts(
    temp.path(),
    gix::create::Kind::WithWorktree,
    Default::default(),
    gix::open::Options::isolated().config_overrides([
      "user.name=Stitch",
      "user.email=stitch@localhost",
      "init.defaultBranch=main",
    ]),
  )
  .map_err(err)?
  .into();
  let tree = repo.write_object(gix::objs::Tree::default()).map_err(err)?;
  // The root commit identifies the project. Even two empty repositories
  // created in the same second must have different histories.
  let root = repo
    .commit(
      "HEAD",
      format!("Initial commit\n\nStitch: {nonce}\n"),
      tree,
      [] as [gix::ObjectId; 0],
    )
    .map_err(err)?
    .to_string();
  let id = place::project_repo(&root, None);
  let top = crate::clones::dir(&s.data, &id);
  if s.state().root(&id).is_some() {
    return Err(Error::Config("Project identity already in use".into()));
  }
  fs::create_dir(&top).map_err(Error::io(top.display()))?;
  fs::rename(repo.git_dir(), top.join(".git")).map_err(Error::io(top.display()))?;
  let co = place::Checkout {
    top,
    root,
    remote: None,
  };
  s.list_named_project(&id, &co, false, name)?;
  s.saw_checkout(&id, &co.top);
  Ok(Place::Project(id))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn offline_places_survive_restart_without_threads() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let home = crate::setup::default_home(&data);
    crate::setup::setup(&data, &"phone".parse().unwrap(), Some(&home), true, true).unwrap();
    let mut config = crate::config::Config::load(&data).unwrap();
    config.apps = Some(crate::config::AppsSettings {
      port: Some(0),
      ..Default::default()
    });
    config.save(&data).unwrap();
    let node = crate::start(&data).await.unwrap();
    for bad in [
      " ",
      "..",
      ".git",
      "../a",
      "a/b",
      "a:b",
      "a\\b",
      "bad\nname",
      &"x".repeat(129),
    ] {
      assert!(node.create_place(bad, false).is_err());
    }
    let folder = node.create_place("  Notes 📓 ", false).unwrap();
    assert!(node.create_place("notes 📓", true).is_err());
    let project = node.create_place("Source", true).unwrap();
    assert!(node.create_place("source", false).is_err());
    assert_ne!(project, node.create_place("Other", true).unwrap());
    for place in [&folder, &project] {
      let dir = node.shared().place_dir(place).unwrap();
      assert!(dir.starts_with(&data));
      fs::write(dir.join("notes.txt"), "hello").unwrap();
    }
    node.stop().await.unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared();
    let places = s.places();
    assert_eq!(
      places.folders.managed("phone").collect::<Vec<_>>(),
      std::slice::from_ref(&folder)
    );
    assert_eq!(folder.label("phone", &places), "Notes 📓");
    assert_eq!(project.label("phone", &places), "Source");
    for place in [&folder, &project] {
      let (_, resolved, _) = s.place_named(&place.key()).unwrap();
      assert_eq!(&resolved, place);
      let dir = s.place_dir(place).unwrap();
      assert_eq!(fs::read_to_string(dir.join("notes.txt")).unwrap(), "hello");
      match place {
        Place::Folder(key) => assert_eq!(places.folders.sync(key), Some(false)),
        Place::Project(id) => {
          let co = place::Checkout::of(&dir).unwrap();
          assert_eq!(place::project_repo(&co.root, None), *id);
          assert_eq!(co.remote, None);
          assert_eq!(crate::clones::changes(&data, id).unwrap().len(), 1);
        }
        _ => unreachable!(),
      }
    }
    node.stop().await.unwrap();
  }
}
