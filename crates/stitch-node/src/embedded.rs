//! An embedded node (design §2.35): a node an application starts in its
//! own process, for itself, as the phone's app does, but with nothing
//! ambient. Everything it has is passed in: its data directory, its one
//! model provider, the tools its threads get (the host's own
//! `ToolRunner`) and their system prompt. It starts with no service but
//! its threads, and each further one is named (`Services`).
//!
//! What it never has: a socket for other processes, a network endpoint
//! (no peers, no discovery, no relay), the apps' HTTP server, a handler of
//! the process's signals, the node's own tools (shell, files, web,
//! browser, desktop, SSH, MCP, Otter, threads), keys or credentials from
//! anywhere (the environment, the keychain, files), the user's instructions
//! or skills. Requests from its in-process client are served only when
//! they are about its threads (`refuses`).
//!
//! ```no_run
//! # async fn run(tools: std::sync::Arc<dyn stitch_node::tools::ToolRunner>,
//! #   provider: stitch_providers::Provider) -> stitch_node::Result<()> {
//! use stitch_node::embedded::{Options, Services, Supplied};
//! let node = stitch_node::embedded::start(Options {
//!   data: "/path/the/app/owns/stitch".into(),
//!   node: "wisp".into(),
//!   provider: Supplied::new("local", provider, "small-model"),
//!   tools,
//!   system: "You are the wisp.".into(),
//!   services: Services::default(),
//! })
//! .await?;
//! let client = node.client().await?;
//! # Ok(()) }
//! ```

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use stitch_providers::Provider;
use stitch_store::{RecordRoot, Role};

use crate::api::Request;
use crate::config::{
  AppsSettings, BrowserSettings, Config, DigestSettings, MemorySettings, NotificationSettings,
  ProviderConfig, ShellSettings, ThreadSettings,
};
use crate::node::{NodeHandle, Shared};
use crate::tools::ToolRunner;
use crate::{Error, Result};

/// What an embedded node answers what needs another node.
pub const NO_NETWORK: &str = "an embedded node reaches no other node";

/// What an embedded node is started with.
pub struct Options {
  /// Where it keeps everything (records, index, blobs, its
  /// `config.toml`, memory's model when it has memory): a directory of the
  /// application's own, absolute. Never read from the environment, and
  /// never the data directory of another node (one with a node key or
  /// peers is refused).
  pub data: PathBuf,
  /// Its name in its records (1 to 12 lowercase letters and digits).
  pub node: String,
  /// The one provider it asks: every model call of its threads, and of the
  /// services named, goes there; no other is ever resolved.
  pub provider: Supplied,
  /// The tools of every turn, and only those: their definitions, calls,
  /// `admit` before each model call and `metered` after it.
  pub tools: Arc<dyn ToolRunner>,
  /// The system prompt of its threads, in place of Stitch's own.
  pub system: String,
  /// What runs besides its threads; none by default.
  pub services: Services,
}

/// The provider an embedded node is given: `name/model` names its models.
#[derive(Clone, Debug)]
pub struct Supplied {
  pub name: String,
  pub provider: Provider,
  /// The model its threads run on.
  pub model: String,
  /// The model of the node's own small calls (summaries for compaction,
  /// titles); `model` when `None`.
  pub quick_model: Option<String>,
}

impl Supplied {
  pub fn new(name: impl Into<String>, provider: Provider, model: impl Into<String>) -> Supplied {
    Supplied {
      name: name.into(),
      provider,
      model: model.into(),
      quick_model: None,
    }
  }

  fn full(&self, model: &str) -> String {
    format!("{}/{model}", self.name)
  }
}

/// The services an embedded node runs besides its threads, each named.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Services {
  /// Schedules and event subscriptions fire (design §2.3, docs/events.md).
  /// Their checks and filters run on pure Otter only: no shard with an
  /// effect (files, network, processes, time) compiles.
  pub schedules: bool,
  /// Memory (design §2.9), when its model is in the data directory's
  /// `models`: nothing is downloaded.
  pub memory: bool,
  /// A thread near its model's window is compacted (a summary by the quick
  /// model) and goes on.
  pub compaction: bool,
  /// New threads are titled by the utility model.
  pub titles: bool,
}

/// What a running embedded node keeps of its options (`Shared::embedded`).
pub(crate) struct Embedding {
  pub(crate) provider: Supplied,
  pub(crate) tools: Arc<dyn ToolRunner>,
  pub(crate) system: String,
  pub(crate) services: Services,
}

impl Embedding {
  /// `Config::resolve` on this node: the supplied provider, for its models
  /// only.
  pub(crate) fn resolve(&self, full: &str) -> Result<(Provider, String, String)> {
    let (name, model) = full
      .split_once('/')
      .ok_or_else(|| Error::Config(format!("`{full}`: name a model as provider/model")))?;
    if name != self.provider.name {
      return Err(Error::Config(format!(
        "`{full}`: this embedded node has one provider, `{}`",
        self.provider.name
      )));
    }
    Ok((
      self.provider.provider.clone(),
      name.to_owned(),
      model.to_owned(),
    ))
  }
}

/// The data directories of the embedded nodes of this process, and what
/// they were started with: every key, credential and provider read for
/// one of them is answered from here (`sealed`, `supplied`), never from
/// the environment, the keychain or a file.
type Registry = Mutex<Vec<(PathBuf, Arc<Embedding>)>>;
static EMBEDDED: LazyLock<Registry> = LazyLock::new(Default::default);

fn registered(data: &Path) -> Option<Arc<Embedding>> {
  let list = EMBEDDED.lock().expect("embedded lock");
  if list.is_empty() {
    return None;
  }
  if let Some((_, e)) = list.iter().find(|(d, _)| d == data) {
    return Some(e.clone());
  }
  let canon = std::fs::canonicalize(data).ok()?;
  list
    .iter()
    .find(|(d, _)| *d == canon)
    .map(|(_, e)| e.clone())
}

/// Whether `data` is an embedded node's: no key nor credential is read
/// for it from anywhere.
pub(crate) fn sealed(data: &Path) -> bool {
  registered(data).is_some()
}

/// The embedded node whose data directory `data` is.
pub(crate) fn supplied(data: &Path) -> Option<Arc<Embedding>> {
  registered(data)
}

/// Files that say a directory is another node's.
const ANOTHER_NODES: &[&str] = &["node.key", "peers.toml", "identity", "node.sock"];

/// Starts an embedded node in this process, on the runtime it is called
/// on; it runs until `NodeHandle::stop`. Its client is
/// `NodeHandle::client`.
pub async fn start(o: Options) -> Result<NodeHandle> {
  if !o.data.is_absolute() {
    return Err(Error::Config(format!(
      "an embedded node's data directory is given whole: {} is relative",
      o.data.display()
    )));
  }
  let name: stitch_records::NodeName = o.node.parse()?;
  if o.provider.name.is_empty() || o.provider.name.contains('/') || o.provider.model.is_empty() {
    return Err(Error::Config(
      "an embedded node's provider needs a name (no `/`) and a model".into(),
    ));
  }
  if let Some(f) = ANOTHER_NODES.iter().find(|f| o.data.join(f).exists()) {
    return Err(Error::Config(format!(
      "{} holds another node's data ({f}): an embedded node's directory is its own",
      o.data.display()
    )));
  }
  std::fs::create_dir_all(&o.data).map_err(Error::io(o.data.display()))?;
  let data = std::fs::canonicalize(&o.data).map_err(Error::io(o.data.display()))?;
  config(&name, &o.provider, o.services).save(&data)?;
  // Its home workspace, where its threads are written.
  let home = crate::setup::default_home(&data);
  let root = match RecordRoot::open(&home) {
    Ok(r) => r,
    Err(_) => RecordRoot::init(&home, "home".parse()?, Role::Home)?,
  };
  stitch_store::Index::open(&data.join("index.sqlite"))?.refresh(&root)?;
  let embedding = Arc::new(Embedding {
    provider: o.provider,
    tools: o.tools,
    system: o.system,
    services: o.services,
  });
  {
    let mut list = EMBEDDED.lock().expect("embedded lock");
    list.retain(|(d, _)| *d != data);
    list.push((data.clone(), embedding.clone()));
  }
  crate::node::start_embedded(&data, embedding).await
}

/// Its `config.toml`, written at each start from its options: what is not
/// named is off.
fn config(name: &stitch_records::NodeName, p: &Supplied, services: Services) -> Config {
  let mut c = Config {
    node: Some(name.to_string()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    default_model: Some(p.full(&p.model)),
    quick_model: Some(p.full(p.quick_model.as_deref().unwrap_or(&p.model))),
    ..Config::default()
  };
  c.providers.insert(
    p.name.clone(),
    ProviderConfig {
      kind: p.provider.kind().to_owned(),
      ..ProviderConfig::default()
    },
  );
  c.shell = Some(ShellSettings {
    approval: Some("off".into()),
    ..ShellSettings::default()
  });
  c.browser = Some(BrowserSettings {
    enabled: Some(false),
    ..BrowserSettings::default()
  });
  c.desktop = Some(crate::desktop::DesktopSettings {
    enabled: Some(false),
    ..Default::default()
  });
  c.phone = Some(crate::phone::PhoneSettings {
    enabled: Some(false),
  });
  c.apps = Some(AppsSettings {
    port: Some(0),
    ..AppsSettings::default()
  });
  c.notifications = Some(NotificationSettings {
    desktop: Some(false),
  });
  c.memory = Some(MemorySettings {
    enabled: Some(services.memory),
    ..MemorySettings::default()
  });
  c.threads = Some(ThreadSettings {
    titles: Some(services.titles),
    compact_at: Some(if services.compaction { 80 } else { 0 }),
    ..ThreadSettings::default()
  });
  c.digests = Some(DigestSettings {
    enabled: Some(false),
    ..DigestSettings::default()
  });
  c
}

/// Why an embedded node does not serve `req` from its client: only what is
/// about its threads, their schedules, events and memory is. Nothing on a
/// node that is not embedded.
pub(crate) fn refuses(s: &Shared, req: &Request) -> Option<String> {
  let e = s.embedded.as_ref()?;
  if !e.services.schedules
    && matches!(
      req,
      Request::Schedule { .. }
        | Request::Event { .. }
        | Request::EventStatus { .. }
        | Request::Events { .. }
    )
  {
    return Some(
      "this embedded node runs no schedules nor subscriptions (`Services::schedules`)".into(),
    );
  }
  let served = matches!(
    req,
    Request::Chat { .. }
      | Request::Resume { .. }
      | Request::Stop
      | Request::Status
      | Request::Models { .. }
      | Request::EffectiveModel { .. }
      | Request::Detach { .. }
      | Request::Send { .. }
      | Request::Answer { .. }
      | Request::Approval { .. }
      | Request::Cancel { .. }
      | Request::Interject { .. }
      | Request::Interrupt
      | Request::Retract { .. }
      | Request::Fork { .. }
      | Request::Rename { .. }
      | Request::Pin { .. }
      | Request::SetExpiry { .. }
      | Request::Read { .. }
      | Request::ReadAll { .. }
      | Request::Opened { .. }
      | Request::Rewind { .. }
      | Request::DeleteThreads { .. }
      | Request::Threads { .. }
      | Request::Transcript { .. }
      | Request::Live { .. }
      | Request::InFlight { .. }
      | Request::SearchWords { .. }
      | Request::Search { .. }
      | Request::Suspend
      | Request::Memory { .. }
      | Request::MemoryRecall { .. }
      | Request::MemoryNotes
      | Request::MemoryShow { .. }
      | Request::MemoryForget { .. }
      | Request::Remember { .. }
      | Request::Schedule { .. }
      | Request::Event { .. }
      | Request::EventStatus { .. }
      | Request::Events { .. }
  );
  (!served)
    .then(|| "an embedded node serves its threads only: this request is not about them".to_owned())
}

/// The shard rule an embedded node's checks and filters compile under:
/// pure Otter only (an untrusted profile that allows no effect).
pub(crate) fn check_rule() -> crate::profile::ShardRule {
  crate::profile::ShardRule(vec![crate::profile::Profile::default()])
}
