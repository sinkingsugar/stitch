//! One local registration. The first line holds config, followed by at most
//! LIMIT requests. Start grants also log claims and outcomes, never text.
//! Never replace or truncate a live grant's replay log.
mod commands;
use super::*;
use crate::node::Shared;
use commands::Commands;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::sync::Weak;
use std::{
  fs::{self, File, OpenOptions},
  io::{self, Write},
  os::unix::fs::{MetadataExt, OpenOptionsExt},
};
use tokio::{net::TcpStream, sync::watch, time::sleep};
use tokio_tungstenite::{
  WebSocketStream,
  tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
use url::Url;

#[cfg(test)]
mod tests;
const FILE: &str = "light-v1";
const LIMIT: usize = 16384;
const SECOND: Duration = Duration::from_secs(1);
#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
  origin: String,
  node: String,
  secret: [u8; 32],
  key: [u8; 32],
  expires: i64,
  threads: bool,
  #[serde(default)]
  start: bool,
  #[serde(default)]
  reply: bool,
  #[serde(default)]
  answer: bool,
  // Older start+read keys retain the exact pre-interaction response surface.
  #[serde(default)]
  turns: bool,
}
#[derive(Clone, Copy, Default)]
pub struct Writes {
  pub start: bool,
  pub reply: bool,
  pub answer: bool,
}
fn origin(input: &str) -> Option<Url> {
  let url = Url::parse(input).ok()?;
  let canonical = url.origin().ascii_serialization();
  let local = cfg!(any(test, debug_assertions))
    && url.scheme() == "http"
    && url.host_str() == Some("127.0.0.1");
  ((url.scheme() == "https" || local) && (input == canonical || input == format!("{canonical}/")))
    .then_some(url)
}
fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Provision offline, with no node API for exporting or changing authority.
pub fn provision(
  data: &Path,
  gateway: &str,
  output: &Path,
  hours: u32,
  threads: bool,
) -> Result<(), Box<dyn std::error::Error>> {
  provision_scoped(data, gateway, output, hours, threads, false)
}

pub fn provision_scoped(
  data: &Path,
  gateway: &str,
  output: &Path,
  hours: u32,
  threads: bool,
  start: bool,
) -> Result<(), Box<dyn std::error::Error>> {
  provision_with(
    data,
    gateway,
    output,
    hours,
    threads,
    Writes {
      start,
      ..Default::default()
    },
  )
}
pub fn provision_with(
  data: &Path,
  gateway: &str,
  output: &Path,
  hours: u32,
  threads: bool,
  writes: Writes,
) -> Result<(), Box<dyn std::error::Error>> {
  let Writes {
    start,
    reply,
    answer,
  } = writes;
  if !threads && (reply || answer) {
    return Err("reply and answer require threads".into());
  }
  let node = crate::config::Config::load(data)?.node_name()?.to_string();
  let fail = |msg: &str| -> Box<dyn std::error::Error> { msg.into() };
  let origin = origin(gateway)
    .ok_or_else(|| fail("expected canonical HTTPS gateway origin"))?
    .origin()
    .ascii_serialization();
  if !(1..=24 * 365).contains(&hours) {
    return Err(fail("expected 1..8760 hours"));
  }
  let rng = || random::<32>().ok_or_else(|| fail("random source failed"));
  let reg = Registration {
    origin,
    node,
    secret: rng()?,
    key: rng()?,
    expires: now() + i64::from(hours) * 3600,
    threads,
    turns: threads && (start || reply),
    start,
    reply,
    answer,
  };
  let route = hex(&Sha256::digest(reg.secret));
  let url = format!("{}/_light/v1/{route}{PATH}", reg.origin);
  let mut grant =
    json!({"url":url,"key":STANDARD.encode(reg.key),"expires":reg.expires,"node":reg.node});
  if threads {
    grant["threads"] = json!(true);
  }
  for (key, on) in [("start", start), ("reply", reply), ("answer", answer)] {
    if on {
      grant[key] = json!(true);
    }
  }
  let path = data.join(FILE);
  if path.try_exists()? {
    return Err(fail("revoke the existing light registration first"));
  }
  let mut tmp = tempfile::NamedTempFile::new_in(data)?;
  writeln!(
    tmp,
    "{}",
    serde_json::to_string(&reg).map_err(|_| fail("registration encoding failed"))?
  )?;
  tmp.as_file().sync_all()?;
  write_grant(output, grant.to_string().as_bytes())?;
  tmp
    .persist_noclobber(path)
    .map_err(|_| fail("registration not activated; discard the exported grant"))?;
  File::open(data)?.sync_all()?;
  Ok(())
}

pub fn revoke(data: &Path) -> io::Result<()> {
  match fs::remove_file(data.join(FILE)) {
    Ok(()) => File::open(data)?.sync_all(),
    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
    Err(e) => Err(e),
  }
}

pub(super) struct Journal {
  file: Mutex<Option<File>>,
  path: PathBuf,
  identity: (u64, u64),
  commands: Option<Commands>,
}
impl Journal {
  fn current(&self) -> bool {
    fs::symlink_metadata(&self.path)
      .is_ok_and(|m| m.mode() & 0o077 == 0 && m.nlink() == 1 && (m.dev(), m.ino()) == self.identity)
  }
  pub(super) fn record(&self, id: Uuid) -> Option<()> {
    self.append(0, id)
  }
  fn append(&self, tag: u8, id: Uuid) -> Option<()> {
    let mut guard = self.file.lock().ok()?;
    if !self.current() {
      return None;
    }
    // A short write or failed sync disables further answers under this handle.
    let mut file = guard.take()?;
    if self.commands.is_some() {
      file.write_all(&[tag]).ok()?;
    }
    file.write_all(id.as_bytes()).ok()?;
    file.sync_data().ok()?;
    *guard = Some(file);
    Some(())
  }
}
struct Active {
  reg: Registration,
  trial: Arc<Trial>,
}
impl Active {
  #[cfg(test)]
  fn load(data: &Path, node: &str) -> Option<Self> {
    Self::load_for(data, node, Weak::new())
  }
  fn load_for(data: &Path, node: &str, owner: Weak<Shared>) -> Option<Self> {
    let path = data.join(FILE);
    let mut file = OpenOptions::new()
      .read(true)
      .append(true)
      .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
      .open(&path)
      .ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file()
      || m.uid() != fs::metadata(data).ok()?.uid()
      || m.len() > (4096 + LIMIT * 3 * 17) as u64
    {
      return None;
    }
    file.try_lock().ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let (header, log) = bytes.split_at(bytes.iter().position(|b| *b == b'\n')? + 1);
    let reg: Registration = serde_json::from_slice(header).ok()?;
    origin(&reg.origin)?;
    if reg.node != node || reg.expires <= now() {
      return None;
    }
    let mut seen = HashSet::new();
    if (reg.reply || reg.answer) && !reg.threads {
      return None;
    }
    let commands = if reg.start || reg.reply || reg.answer {
      Some(Commands::restore(
        log,
        owner,
        &mut seen,
        reg.turns && reg.threads,
        Writes {
          start: reg.start,
          reply: reg.reply,
          answer: reg.answer,
        },
      )?)
    } else {
      for bytes in log.chunks(16) {
        if !seen.insert(Uuid::from_slice(bytes).ok()?) {
          return None;
        }
      }
      None
    };
    if seen.len() >= LIMIT {
      return None;
    }
    let journal = Journal {
      commands,
      file: Mutex::new(Some(file)),
      path,
      identity: (m.dev(), m.ino()),
    };
    if !journal.current() {
      return None;
    }
    let trial = Arc::new(Trial {
      index: data.join("index.sqlite"),
      node: node.into(),
      key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &reg.key).ok()?),
      expires: reg.expires,
      seen: Mutex::new(seen),
      journal: Some(journal),
      reader: Arc::new(Semaphore::new(1)),
      tail_reader: Arc::new(Semaphore::new(1)),
      threads: reg.threads.then(Threads::default),
    });
    Some(Self { reg, trial })
  }
  fn current(&self) -> bool {
    now() < self.reg.expires && self.trial.journal.as_ref().is_some_and(Journal::current)
  }
  async fn maintain(&self) {
    let mut delay = 1;
    loop {
      let start = Instant::now();
      if let Ok(Some(mut ws)) = timeout(15 * SECOND, self.connect()).await {
        self.session(&mut ws).await;
      }
      if start.elapsed() > 60 * SECOND {
        delay = 1;
      }
      let jitter = u16::from_be_bytes(random().unwrap_or_default()) % 1000;
      sleep(SECOND * delay + Duration::from_millis(jitter.into())).await;
      delay = (delay * 2).min(60);
    }
  }
  async fn connect(&self) -> Option<WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>> {
    let url = origin(&self.reg.origin)?;
    let host = url.host_str()?;
    let tcp = TcpStream::connect((host, url.port_or_known_default()?))
      .await
      .ok()?;
    let stream = if url.scheme() == "https" {
      let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
      };
      let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
      ))
      .with_safe_default_protocol_versions()
      .ok()?
      .with_root_certificates(roots)
      .with_no_client_auth();
      let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(host.to_owned().try_into().ok()?, tcp)
        .await
        .ok()?;
      tokio_tungstenite::MaybeTlsStream::Rustls(tls)
    } else {
      tokio_tungstenite::MaybeTlsStream::Plain(tcp)
    };
    let mut req = format!(
      "{}/_light/v1/connect",
      self.reg.origin.replacen("http", "ws", 1)
    )
    .into_client_request()
    .ok()?;
    let mut auth =
      hyper::header::HeaderValue::from_str(&format!("Bearer {}", hex(&self.reg.secret))).ok()?;
    auth.set_sensitive(true);
    req.headers_mut().insert(hyper::header::AUTHORIZATION, auth);
    let config = WebSocketConfig::default()
      .max_message_size(Some(1040))
      .max_frame_size(Some(1040));
    // client_async does one handshake only. Never redirect a bearer token.
    tokio_tungstenite::client_async_with_config(req, stream, Some(config))
      .await
      .ok()
      .map(|(ws, _)| ws)
  }
  async fn session<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    &self,
    ws: &mut WebSocketStream<T>,
  ) -> Option<()> {
    let mut ticks = tokio::time::interval(25 * SECOND);
    ticks.tick().await;
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pending = None;
    loop {
      let out = tokio::select! {
        _ = ticks.tick() => {
          if pending.is_some() { return None; }
          let token = random::<8>()?.to_vec();
          pending = Some(token.clone());
          Message::Ping(token.into())
        },
        msg = ws.next() => match msg?.ok()? {
          Message::Ping(_) => {
            // Tungstenite queues the matching pong itself.
            timeout(5 * SECOND, ws.flush()).await.ok()?.ok()?;
            continue;
          }
          Message::Pong(v) => {
            if pending.as_deref() == Some(v.as_ref()) { pending = None; }
            continue;
          }
          Message::Binary(raw) => {
            let (id, body) = raw.split_at_checked(16)?;
            let mut reply = id.to_vec();
            if let Ok(Some(payload)) = timeout(6 * SECOND, self.trial.respond(&mut body.to_vec())).await
              && payload.len() <= 131072 && self.current()
            {
              reply.extend(payload);
            }
            Message::Binary(reply.into())
          }
          _ => return None,
        }
      };
      timeout(5 * SECOND, ws.send(out)).await.ok()?.ok()?;
    }
  }
}

pub(crate) async fn run(
  data: PathBuf,
  node: String,
  owner: Weak<Shared>,
  mut shutdown: watch::Receiver<bool>,
) {
  let service = async {
    loop {
      if let Some(active) = Active::load_for(&data, &node, owner.clone()) {
        // Dropping maintain closes the socket even during connect, backoff or a slow read.
        tokio::select! {
          _ = active.maintain() => {},
          _ = async { while active.current() { sleep(SECOND).await; } } => {},
        }
      } else {
        sleep(2 * SECOND).await;
      }
    }
  };
  tokio::select! {_=shutdown.changed()=>{},_=service=>{}}
}
