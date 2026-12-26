//! Published apps (design §2.24, "Published apps"): a static snapshot of an
//! app's version, uploaded to a web gateway that takes them, which serves it
//! to anyone with its link. Nothing a published page asks reaches a node.
//!
//! - **What goes** (`bundle`): the version's files, its entry page with the
//!   bridge (in its public mode: `localStorage` in the visitor's browser, no
//!   threads, files, services or live state), and the bundled libraries it
//!   loads. Never its saved state, its data folder, `stitch-app.json` or
//!   hidden files; a file that holds one of this node's secrets stops it.
//! - **Who:** the user. What a thread's command asks is put to them, yolo or
//!   not (`hazard::ask_user`), with what would go.
//! - **The gateway** and the publisher's key it gave are one managed secret
//!   (`publish.gateway`), shared by the user's nodes. The gateway holds the
//!   list of what is published: there is none here.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Manifest, serve};
use crate::api::Reply;
use crate::node::Shared;
use crate::peer::Caller;
use crate::{Error, Result};

const SECRET: &str = "publish.gateway";

/// A request, as `Request::AppPublish` has it in JSON.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
  /// Publish `what` (as `stitch app export` names it): at a new address,
  /// or in place of a published app (`update`: its address, ID or name).
  Publish {
    what: String,
    #[serde(default)]
    update: Option<String>,
    /// A new address even when an app of this name is published.
    #[serde(default)]
    new: bool,
  },
  Unpublish {
    app: String,
  },
  List,
  /// The gateway to publish on, and the publisher's key its operator gave.
  Setup {
    gateway: String,
    key: String,
    #[serde(default)]
    file: bool,
  },
  Forget,
}

/// The gateway, as the secret keeps it (`access_token`: redacted alone too,
/// `secrets::MANAGED_REDACT_KEYS`).
#[derive(Serialize, Deserialize)]
struct Saved {
  gateway: String,
  access_token: String,
}

/// An app as the gateway says it.
#[derive(Clone, Debug, Deserialize)]
struct Published {
  id: String,
  url: String,
  name: String,
  files: usize,
  bytes: u64,
  networking: bool,
  updated: String,
}

impl Published {
  /// What a gateway says goes into addresses and into what the user reads:
  /// only in the form it must have.
  fn checked(self) -> Result<Published> {
    let plain = |t: &str| !t.chars().any(char::is_control);
    if super::relay::good_hex32(&self.id)
      && self.url.starts_with("https://")
      && plain(&self.url)
      && plain(&self.name)
      && plain(&self.updated)
    {
      Ok(self)
    } else {
      Err(bad("the gateway names an app in no form it should"))
    }
  }
}

/// A file of what is published.
#[derive(Clone, Debug, PartialEq)]
struct File {
  path: String,
  media_type: &'static str,
  body: Vec<u8>,
}

fn bad(why: impl Into<String>) -> Error {
  Error::Config(why.into())
}

fn size(bytes: u64) -> String {
  if bytes < 1 << 20 {
    format!("{} KiB", bytes.div_ceil(1 << 10))
  } else {
    format!("{:.1} MiB", bytes as f64 / f64::from(1 << 20))
  }
}

pub(crate) async fn request(s: &Arc<Shared>, caller: &Caller, input: &str) -> Result<Reply> {
  let input: Input = serde_json::from_str(input).map_err(|e| bad(e.to_string()))?;
  if *caller == Caller::Node {
    return Err(bad(
      "publishing is the user's to allow, and the caller is neither the user nor a thread",
    ));
  }
  let lines = match input {
    Input::Setup { gateway, key, file } => {
      only_user(caller)?;
      super::relay::check_gateway(&gateway).map_err(bad)?;
      // Asked before it is kept: a wrong key says so now.
      let g = Gateway::new(format!("https://{gateway}"), key.trim().to_owned())?;
      let n = g.list().await?.len();
      let saved = json!(Saved {
        gateway: gateway.clone(),
        access_token: g.key.clone(),
      });
      crate::secrets::set_managed(s, SECRET, &saved.to_string(), file).await?;
      vec![format!("Apps are published on {gateway} ({n} there now).")]
    }
    Input::Forget => {
      only_user(caller)?;
      crate::secrets::remove_managed(s, SECRET).await?;
      vec!["This gateway's key is forgotten; what is published stays there.".into()]
    }
    Input::List => {
      let apps = gateway(s)?.list().await?;
      if apps.is_empty() {
        vec!["No published apps.".into()]
      } else {
        apps
          .iter()
          .map(|a| {
            format!(
              "{}  {}  ({}, {}, updated {})",
              a.url,
              a.name,
              files_said(a.files),
              size(a.bytes),
              a.updated
            )
          })
          .collect()
      }
    }
    Input::Unpublish { app } => {
      let g = gateway(s)?;
      let a = find(&g.list().await?, &app)?;
      allowed(
        s,
        caller,
        &format!("unpublish the app {} ({})", a.name, a.url),
      )
      .await?;
      g.unpublish(&a.id).await?;
      vec![format!("{} is no longer at {}", a.name, a.url)]
    }
    Input::Publish { what, update, new } => publish(s, caller, &what, update, new).await?,
  };
  Ok(Reply::Lines(lines))
}

fn only_user(caller: &Caller) -> Result<()> {
  match caller {
    Caller::User => Ok(()),
    _ => Err(bad(
      "the gateway apps are published on is the user's to set, from a terminal of theirs",
    )),
  }
}

/// The user's own request goes; a thread's asks them, whatever yolo says:
/// what is published leaves their machines.
async fn allowed(s: &Arc<Shared>, caller: &Caller, what: &str) -> Result<()> {
  match caller {
    Caller::User => Ok(()),
    Caller::Thread(t) => crate::hazard::ask_user(s, t, what).await,
    Caller::Node => Err(bad("this is the user's to allow")),
  }
}

fn gateway(s: &Shared) -> Result<Gateway> {
  let saved = s
    .vault
    .managed_secret(SECRET)
    .and_then(|v| serde_json::from_str::<Saved>(&v).ok())
    .ok_or_else(|| {
      bad(
        "no gateway to publish on: `stitch app publish-setup <gateway>` with the publisher's key \
         its operator gave (docs/setup.md, \"Publishing apps\")",
      )
    })?;
  Gateway::new(format!("https://{}", saved.gateway), saved.access_token)
}

/// A published app by its address, ID or (when only one has it) name.
fn find(apps: &[Published], what: &str) -> Result<Published> {
  let what = what.trim();
  let bare = what.trim_end_matches('/');
  if let Some(a) = apps
    .iter()
    .find(|a| a.id == what || a.url.trim_end_matches('/') == bare)
  {
    return Ok(a.clone());
  }
  let named: Vec<&Published> = apps.iter().filter(|a| a.name == what).collect();
  match named[..] {
    [a] => Ok(a.clone()),
    [] => Err(bad(format!(
      "no published app `{what}` (stitch app published)"
    ))),
    _ => Err(bad(format!(
      "{} published apps are named `{what}`: give its address (stitch app published)",
      named.len()
    ))),
  }
}

fn files_said(n: usize) -> String {
  format!("{n} file{}", if n == 1 { "" } else { "s" })
}

async fn publish(
  s: &Arc<Shared>,
  caller: &Caller,
  what: &str,
  update: Option<String>,
  new: bool,
) -> Result<Vec<String>> {
  let g = gateway(s)?;
  let Reply::AppFiles {
    name,
    version,
    files,
  } = super::export(s, what.trim()).await?
  else {
    return Err(bad("the app's files could not be read"));
  };
  let blobs = s.state().blobs.clone();
  let hash = version
    .parse()
    .map_err(|e| bad(format!("{version}: {e}")))?;
  let m = Manifest::read(&blobs, &hash).ok_or_else(|| bad(format!("no app {version} here")))?;
  let mut own = Vec::new();
  let mut left = Vec::new();
  for (path, blob) in files {
    if private(&path) {
      left.push(path);
      continue;
    }
    let blob = blob.parse().map_err(|e| bad(format!("{path}: {e}")))?;
    let from = blobs.path(&blob);
    own.push((
      path,
      std::fs::read(&from).map_err(Error::io(from.display()))?,
    ));
  }
  let token = std::fs::read_to_string(s.data.join("apps.token")).unwrap_or_default();
  for (path, body) in &own {
    if let Some(label) = secret_in(&s.vault, token.trim(), body) {
      return Err(bad(format!(
        "{path} holds {label}: not published. Take it out of the app and show it again"
      )));
    }
  }
  let own_paths: Vec<String> = own.iter().map(|(p, _)| p.clone()).collect();
  let files = bundle(own, &m, &name, &hash.hex()[..8])?;

  let there = g.list().await?;
  let update = match update {
    Some(u) => Some(find(&there, &u)?),
    None => {
      if !new && let Some(a) = there.iter().find(|a| a.name == name) {
        return Err(bad(format!(
          "{name} is published already, at {}: `--update {}` replaces it there, `--new` publishes \
           this one at another address",
          a.url, a.url
        )));
      }
      None
    }
  };

  let total: u64 = files.iter().map(|f| f.body.len() as u64).sum();
  // The version too: an answer is for these very files.
  let mut asked = format!(
    "publish the app {name} (version {}, {}, {}) on {}, {}, for anyone with the link",
    &hash.hex()[..12],
    files_said(files.len()),
    size(total),
    g.base.trim_start_matches("https://"),
    match &update {
      Some(a) => format!("replacing {} ({})", a.name, a.url),
      None => "at a new address".into(),
    }
  );
  if m.networking {
    asked.push_str("; it may reach the network");
  }
  const SHOWN: usize = 30;
  asked.push_str(&format!(
    "\nIts files: {}{}",
    own_paths[..own_paths.len().min(SHOWN)].join(", "),
    if own_paths.len() > SHOWN {
      format!(" and {} more", own_paths.len() - SHOWN)
    } else {
      String::new()
    }
  ));
  allowed(s, caller, &asked).await?;

  let done = g
    .publish(&name, &version, &m, update.as_ref(), files)
    .await?;
  let mut out = vec![format!("{name} is published: {}", done.url)];
  out.push(format!(
    "{}, {}. Anyone with the link can open it, and the gateway's operator can read it.",
    files_said(done.files),
    size(done.bytes)
  ));
  if done.networking {
    out.push("It may reach the network, as the app was shown with networking.".into());
  }
  if !left.is_empty() {
    out.push(format!("Left out: {}", left.join(", ")));
  }
  if m.needs.is_some() {
    out.push(
      "It uses this node (threads, files or services), which a published app cannot: those parts \
       do not work there."
        .into(),
    );
  }
  out.push(format!("Take it back: stitch app unpublish {}", done.url));
  Ok(out)
}

/// What never leaves: the declaration of the app's needs (it names places
/// and nodes), hidden files.
fn private(path: &str) -> bool {
  // Whatever its case: a file system that ignores it reads it so.
  path.eq_ignore_ascii_case("stitch-app.json") || path.split('/').any(|p| p.starts_with('.'))
}

/// The secret a file holds, as redaction labels it.
fn secret_in(vault: &crate::secrets::Vault, token: &str, body: &[u8]) -> Option<String> {
  let text = String::from_utf8_lossy(body);
  if token.len() >= 16
    && text
      .to_ascii_lowercase()
      .contains(&token.to_ascii_lowercase())
  {
    return Some("the node's apps token".into());
  }
  let red = vault.redact(&text);
  if red == text {
    return None;
  }
  // The label where the two part.
  let at = red
    .char_indices()
    .zip(text.chars())
    .find(|((_, a), b)| a != b)
    .map_or(0, |((i, _), _)| i);
  let label = red[at..].split_once('»').map_or("a secret", |(l, _)| l);
  Some(match label.strip_prefix("«secret:") {
    Some(n) => format!("the secret `{n}`"),
    None => "a secret of this node".into(),
  })
}

/// The files to serve: the app's, its entry with the bridge in public mode,
/// Stitch's own that every app may load, and the libraries it does.
fn bundle(
  own: Vec<(String, Vec<u8>)>,
  m: &Manifest,
  name: &str,
  version: &str,
) -> Result<Vec<File>> {
  let mut out: BTreeMap<String, File> = BTreeMap::new();
  let mut texts = Vec::new();
  for (path, body) in own {
    // The bridge's own paths are Stitch's on every origin an app has.
    if ["_stitch/", "_lib/", "_svc/"]
      .iter()
      .any(|p| path.starts_with(p))
    {
      return Err(bad(format!(
        "{path}: this path is Stitch's own on an app's address; rename it"
      )));
    }
    let media_type = serve::media_type(&path);
    // Before the bridge's import map, which names every module.
    if ["text/", "application/json"]
      .iter()
      .any(|t| media_type.starts_with(t))
    {
      texts.push(String::from_utf8_lossy(&body).into_owned());
    }
    let body = if path == m.entry {
      let start = json!({"name": name, "version": version, "public": true});
      serve::with_bridge(&body, &start, "")
    } else {
      body
    };
    out.insert(
      path.clone(),
      File {
        path,
        media_type,
        body,
      },
    );
  }
  if !out.contains_key(&m.entry) {
    return Err(bad(format!("{}: the app's page is not there", m.entry)));
  }
  for (path, body) in serve::own_files().into_iter().chain(
    super::libs::used(&texts)
      .into_iter()
      .map(|(n, b)| (format!("_lib/{n}"), b)),
  ) {
    let media_type = serve::media_type(&path);
    out.insert(
      path.clone(),
      File {
        path,
        media_type,
        body,
      },
    );
  }
  Ok(out.into_values().collect())
}

/// A gateway that takes apps, and the publisher's key.
struct Gateway {
  /// `https://<host>`.
  base: String,
  key: String,
  http: reqwest::Client,
}

impl Gateway {
  fn new(base: String, key: String) -> Result<Gateway> {
    if key.is_empty()
      || !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
      return Err(bad("not a publisher's key: letters, digits, `-` and `_`"));
    }
    // Errors when a provider is installed already, which is fine.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http = reqwest::Client::builder()
      .user_agent(concat!("stitch/", env!("CARGO_PKG_VERSION")))
      .connect_timeout(std::time::Duration::from_secs(20))
      .timeout(std::time::Duration::from_secs(300))
      // The key goes to the gateway named, nowhere it points to.
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .map_err(|e| bad(e.to_string()))?;
    Ok(Gateway { base, key, http })
  }

  async fn call(
    &self,
    method: reqwest::Method,
    path: &str,
    body: Option<Vec<u8>>,
  ) -> Result<Value> {
    let mut req = self
      .http
      .request(method, format!("{}/api/apps{path}", self.base))
      .bearer_auth(&self.key);
    if let Some(b) = body {
      req = req.body(b);
    }
    let r = req
      .send()
      .await
      .map_err(|e| bad(format!("the gateway {}: {}", self.base, e.without_url())))?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    let said: Option<Value> = serde_json::from_str(&text).ok();
    if status.is_success() {
      return said.ok_or_else(|| {
        bad(format!(
          "{} does not answer as a gateway that publishes apps",
          self.base
        ))
      });
    }
    let why = said
      .as_ref()
      .and_then(|v| v["error"].as_str())
      .map_or_else(|| text.chars().take(200).collect(), str::to_owned);
    Err(bad(format!("the gateway {} ({status}): {why}", self.base)))
  }

  fn read<T: serde::de::DeserializeOwned>(&self, v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| bad(format!("{}: {e}", self.base)))
  }

  async fn list(&self) -> Result<Vec<Published>> {
    let mut v = self.call(reqwest::Method::GET, "", None).await?;
    let apps: Vec<Published> = self.read(v["apps"].take())?;
    apps.into_iter().map(Published::checked).collect()
  }

  async fn unpublish(&self, id: &str) -> Result<()> {
    self
      .call(reqwest::Method::DELETE, &format!("/{id}"), None)
      .await
      .map(drop)
  }

  /// Uploaded beside what is served, then served at once.
  async fn publish(
    &self,
    name: &str,
    version: &str,
    m: &Manifest,
    update: Option<&Published>,
    files: Vec<File>,
  ) -> Result<Published> {
    use futures_util::{StreamExt, TryStreamExt};
    let listed: Vec<Value> = files
      .iter()
      .map(|f| {
        let sum = ring::digest::digest(&ring::digest::SHA256, &f.body);
        let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        json!({"path": f.path, "type": f.media_type, "size": f.body.len(), "sha256": hex})
      })
      .collect();
    let mut manifest = json!({
      "name": name,
      "version": version,
      "entry": m.entry,
      "networking": m.networking,
      "files": listed,
    });
    if let Some(a) = update {
      manifest["id"] = json!(a.id);
    }
    #[derive(Deserialize)]
    struct Upload {
      id: String,
      r#gen: String,
    }
    let up: Upload = self.read(
      self
        .call(
          reqwest::Method::POST,
          "",
          Some(manifest.to_string().into_bytes()),
        )
        .await?,
    )?;
    if !super::relay::good_hex32(&up.id) || !super::relay::good_hex32(&up.r#gen) {
      return Err(bad("the gateway names the upload in no form it should"));
    }
    let at = format!("/{}/{}", up.id, up.r#gen);
    let puts: Vec<_> = files
      .into_iter()
      .enumerate()
      .map(|(i, f)| {
        let path = format!("{at}/{i}");
        async move { self.call(reqwest::Method::PUT, &path, Some(f.body)).await }
      })
      .collect();
    futures_util::stream::iter(puts)
      .buffer_unordered(6)
      .try_for_each(|_| async { Ok(()) })
      .await?;
    let done: Published = self.read(
      self
        .call(reqwest::Method::POST, &format!("{at}/commit"), None)
        .await?,
    )?;
    done.checked()
  }
}

#[cfg(test)]
mod tests {
  use stitch_records::BlobHash;

  use super::*;

  fn manifest() -> Manifest {
    Manifest {
      app: 1,
      name: "T".into(),
      tree: BlobHash::of(b"t"),
      entry: "index.html".into(),
      networking: false,
      thread: Some("2026-10-28T120000Z-mbp-abcd".parse().unwrap()),
      needs: None,
    }
  }

  fn text<'a>(files: &'a [File], path: &str) -> std::borrow::Cow<'a, str> {
    let f = files.iter().find(|f| f.path == path).unwrap();
    String::from_utf8_lossy(&f.body)
  }

  #[test]
  fn a_bundle_has_the_public_bridge_and_only_the_libraries_it_loads() {
    let own = vec![
      (
        "index.html".to_owned(),
        b"<head></head><script src=\"/_lib/chart.min.js\"></script>".to_vec(),
      ),
      ("data.json".to_owned(), b"{}".to_vec()),
    ];
    let files = bundle(own, &manifest(), "T", "abcd1234").unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
      paths,
      [
        "_lib/chart.min.js",
        "_stitch/bridge.js",
        "_stitch/stitch.css",
        "data.json",
        "index.html"
      ]
    );
    let page = text(&files, "index.html");
    assert!(page.contains("\"public\":true"));
    // Not the thread it came from.
    assert!(!page.contains("2026-10-28T120000Z"));
    assert!(bundle(vec![], &manifest(), "T", "v").is_err());
    let clash = vec![
      ("index.html".to_owned(), vec![]),
      ("_lib/x.js".to_owned(), vec![]),
    ];
    assert!(bundle(clash, &manifest(), "T", "v").is_err());
  }

  #[test]
  fn modules_and_what_libraries_load_come_too() {
    let of = |page: &str| -> Vec<String> {
      let own = vec![("index.html".to_owned(), page.as_bytes().to_vec())];
      bundle(own, &manifest(), "T", "v")
        .unwrap()
        .into_iter()
        .filter_map(|f| f.path.strip_prefix("_lib/").map(str::to_owned))
        .collect()
    };
    assert_eq!(
      of(
        "<script type=module>import {OrbitControls} from 'three/addons/controls/OrbitControls.js'</script>"
      ),
      ["OrbitControls.min.js", "three.module.min.js"]
    );
    let music = of("<script src='/_lib/leadsheet.js'></script>");
    for f in [
      "leadsheet.js",
      "leadsheet_wasm.js",
      "leadsheet_wasm_bg.wasm",
      "spessasynth.min.js",
      "GeneralUserGS.sf3",
    ] {
      assert!(music.iter().any(|m| m == f), "{f}: {music:?}");
    }
    assert!(of("<p>nothing</p>").is_empty());
  }

  #[test]
  fn a_file_with_a_secret_is_told() {
    let v = crate::secrets::Vault::default();
    v.add_ephemeral("sk-very-secret-1", "acme");
    let found = secret_in(&v, "", b"let k = 'sk-very-secret-1';").unwrap();
    assert!(found.contains("secret"), "{found}");
    assert!(!found.contains("sk-very"), "{found}");
    assert!(secret_in(&v, "", b"nothing").is_none());
    let token = "0123456789abcdef0123456789abcdef";
    assert!(secret_in(&v, token, format!("k={token}").as_bytes()).is_some());
  }

  #[test]
  fn private_files_stay() {
    for p in [
      "stitch-app.json",
      "Stitch-App.json",
      ".env",
      "a/.git/config",
    ] {
      assert!(private(p), "{p}");
    }
    assert!(!private("a/stitch-app.json.js"));
    assert!(!private("index.html"));
  }

  #[test]
  fn a_published_app_is_named_by_address_id_or_its_only_name() {
    let app = |id: &str, name: &str| Published {
      id: id.into(),
      url: format!("https://p{id}.example/"),
      name: name.into(),
      files: 1,
      bytes: 1,
      networking: false,
      updated: String::new(),
    };
    let apps = [app("1", "A"), app("2", "B"), app("3", "B")];
    assert_eq!(find(&apps, "A").unwrap().id, "1");
    assert_eq!(find(&apps, "https://p2.example").unwrap().id, "2");
    assert_eq!(find(&apps, "3").unwrap().id, "3");
    assert!(find(&apps, "B").is_err());
    assert!(find(&apps, "C").is_err());
  }

  /// In yolo too: a thread's publishing waits for the user, and a decline
  /// stops it; the gateway is the user's alone to set; no caller that is
  /// neither publishes.
  #[tokio::test]
  async fn a_threads_publishing_is_asked_of_the_user_even_in_yolo() {
    use stitch_records::{Author, Draft, kinds};
    let dir = tempfile::tempdir().unwrap();
    let (data, home) = (dir.path().join("data"), dir.path().join("home"));
    crate::config::Config {
      node: Some("laptop".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      shell: Some(crate::config::ShellSettings {
        approval: Some("allow".into()),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let thread = root
      .publish(
        &me,
        Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap(),
      )
      .unwrap()
      .id;
    s.state().index.lock().unwrap().refresh(&root).unwrap();

    let caller = Caller::Thread(thread);
    let (s2, c2) = (s.clone(), caller.clone());
    let asking = tokio::spawn(async move { allowed(&s2, &c2, "publish the app X").await });
    let question = loop {
      let found = {
        let mut index = s.state().index.lock().unwrap();
        index.refresh(&root).unwrap();
        index.records(Some(kinds::QUESTION)).unwrap().pop()
      };
      if let Some(q) = found {
        break q;
      }
      assert!(!asking.is_finished(), "not asked");
      tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(question.fields["user_only"], json!(true));
    assert!(!asking.is_finished());
    crate::detached::answer(&s, &question.id, crate::tools::Decision::decline(None)).unwrap();
    let said = asking.await.unwrap().unwrap_err().to_string();
    assert!(said.contains("declined"), "{said}");

    let setup = r#"{"action": "setup", "gateway": "g.example.com", "key": "k"}"#;
    assert!(request(&s, &caller, setup).await.is_err());
    assert!(
      request(&s, &Caller::Node, r#"{"action": "list"}"#)
        .await
        .is_err()
    );
    node.stop().await.unwrap();
  }

  /// Against a real gateway (its URL and a publisher's key in
  /// `STITCH_PUBLISH_BASE`, `STITCH_PUBLISH_KEY`): published, updated at the
  /// same address, unpublished.
  #[tokio::test]
  #[ignore = "needs a gateway"]
  async fn live() {
    let var = |n: &str| std::env::var(n).unwrap();
    let g = Gateway::new(var("STITCH_PUBLISH_BASE"), var("STITCH_PUBLISH_KEY")).unwrap();
    let files = |t: &str| {
      let own = vec![("index.html".to_owned(), t.as_bytes().to_vec())];
      bundle(own, &manifest(), "Live test", "v").unwrap()
    };
    // With `STITCH_PUBLISH_KEEP`, a page to look at stays there.
    let two = std::env::var("STITCH_PUBLISH_KEEP")
      .map_or("<p>two</p>".into(), |p| std::fs::read_to_string(p).unwrap());
    let m = manifest();
    let a = g
      .publish("Live test", "v1", &m, None, files("<p>one</p>"))
      .await
      .unwrap();
    let there = find(&g.list().await.unwrap(), &a.id).unwrap();
    let b = g
      .publish("Live test", "v2", &m, Some(&there), files(&two))
      .await
      .unwrap();
    assert_eq!(a.url, b.url);
    if std::env::var_os("STITCH_PUBLISH_KEEP").is_some() {
      println!("{}", b.url);
      return;
    }
    g.unpublish(&a.id).await.unwrap();
    assert!(find(&g.list().await.unwrap(), &a.id).is_err());
  }
}
