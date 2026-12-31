//! Direct file and directory transfers between Stitch nodes: push, pull,
//! overwrite guard, Unix file modes (`0600` & executable bits), empty
//! directories, symlink skipping, concurrent same-file pulls, and isolated
//! transient store cleanup (preserving durable `<data>/blobs`).

#[path = "support/ports.rs"]
mod ports;
use ports::{bind_on, free_port};
#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_net::{BlobPolicy, Net, NodeState, Peers, Policy, Ticket};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ShellSettings, ThreadSettings};
use stitch_node::keys::{self, Store};
use stitch_node::transfer::TransferResult;
use stitch_store::{BlobStore, Index, IndexedRecord, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn config(data: &Path, name: &str, port: u16) {
  Config {
    node: Some(name.into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    port: Some(port),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Config::default()
  }
  .save(data)
  .unwrap();
}

async fn join(data: &Path, name: &str, port: u16, ticket: &Ticket) {
  let key = stitch_net::load_or_create_key(&data.join("node.key")).unwrap();
  let index = || Index::open(&data.join("index.sqlite")).unwrap();
  let state = |roots| {
    let peers_path = data.join("peers.toml");
    NodeState::new(
      name.parse().unwrap(),
      roots,
      index(),
      BlobStore::open(&data.join("blobs")).unwrap(),
      Peers::load(&peers_path).unwrap(),
      Some(peers_path),
      Policy {
        blobs: BlobPolicy::All,
      },
    )
  };
  let endpoint = bind_on(&key, port).await;
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("inviter holds home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind_on(&key, port).await;
  let net = Net::spawn(endpoint, Arc::new(state(roots)));
  net
    .sync_with(joined.inviter.addr().unwrap(), root.repo())
    .await
    .unwrap();
  net.shutdown().await.unwrap();
}

async fn transfer(
  c: &mut Client,
  from: &str,
  to: &str,
  overwrite: bool,
) -> stitch_node::Result<TransferResult> {
  match c
    .request(&Request::Transfer {
      from: from.into(),
      to: to.into(),
      cwd: None,
      overwrite,
    })
    .await?
  {
    Reply::Lines(lines) => Ok(serde_json::from_str(&lines[0]).unwrap()),
    other => panic!("unexpected reply: {other:?}"),
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn push_pull_directory_and_overwrite_between_paired_nodes() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let alpha_data = d.join("alpha");
  let beta_data = d.join("beta");
  let alpha_port = free_port();
  let beta_port = free_port();

  config(&alpha_data, "alpha", alpha_port);
  RecordRoot::init(
    &alpha_data.join("home"),
    "home".parse().unwrap(),
    Role::Home,
  )
  .unwrap();
  let alpha_node = restart(&alpha_data).await;
  let mut alpha = Client::connect(&alpha_data).await.unwrap();

  let Reply::Ticket(raw_ticket) = alpha
    .request(&Request::Invite { ttl_secs: 300 })
    .await
    .unwrap()
  else {
    panic!("expected Ticket");
  };
  let ticket: Ticket = raw_ticket.parse().unwrap();
  config(&beta_data, "beta", beta_port);
  join(&beta_data, "beta", beta_port, &ticket).await;
  let beta_node = restart(&beta_data).await;
  let mut beta = Client::connect(&beta_data).await.unwrap();

  // Sync once so both nodes know each other.
  let _ = alpha.request(&Request::Sync { peer: None }).await.unwrap();

  // 1) Push a single executable binary file from alpha -> beta.
  let src_bin = d.join("alpha_files").join("tool.bin");
  std::fs::create_dir_all(src_bin.parent().unwrap()).unwrap();
  let payload: Vec<u8> = (0..65_537u32).map(|i| (i % 251) as u8).collect();
  std::fs::write(&src_bin, &payload).unwrap();
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&src_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
  }
  let beta_dst_dir = d.join("beta_inbox");
  std::fs::create_dir_all(&beta_dst_dir).unwrap();
  let pushed = transfer(
    &mut alpha,
    src_bin.to_str().unwrap(),
    &format!("beta:{}", beta_dst_dir.display()),
    false,
  )
  .await
  .unwrap();
  assert_eq!(pushed.from_node, "alpha");
  assert_eq!(pushed.to_node, "beta");
  assert_eq!(pushed.files, 1);
  assert_eq!(pushed.bytes, payload.len() as u64);
  let landed = beta_dst_dir.join("tool.bin");
  assert_eq!(std::fs::read(&landed).unwrap(), payload);
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    assert_ne!(
      std::fs::metadata(&landed).unwrap().permissions().mode() & 0o111,
      0
    );
  }

  // 2) Overwrite protection: pushing again without overwrite=true fails and
  // leaves the existing file untouched; with overwrite=true replaces it.
  let new_payload = b"replaced payload".to_vec();
  std::fs::write(&src_bin, &new_payload).unwrap();
  let err = transfer(
    &mut alpha,
    src_bin.to_str().unwrap(),
    &format!("beta:{}", beta_dst_dir.display()),
    false,
  )
  .await
  .unwrap_err();
  assert!(err.to_string().contains("already exists"), "{err}");
  assert_eq!(std::fs::read(&landed).unwrap(), payload);

  let replaced = transfer(
    &mut alpha,
    src_bin.to_str().unwrap(),
    &format!("beta:{}", beta_dst_dir.display()),
    true,
  )
  .await
  .unwrap();
  assert_eq!(replaced.bytes, new_payload.len() as u64);
  assert_eq!(std::fs::read(&landed).unwrap(), new_payload);

  // 3) Pull a nested directory (with an empty dir, a 0600 secret file, and a
  // symlink skipped) from beta -> alpha.
  let beta_assets = d.join("beta_assets");
  std::fs::create_dir_all(beta_assets.join("textures")).unwrap();
  std::fs::create_dir_all(beta_assets.join("empty_dir")).unwrap();
  std::fs::write(beta_assets.join("manifest.json"), r#"{"v":1}"#).unwrap();
  std::fs::write(beta_assets.join("textures/albedo.raw"), [9u8, 8, 7, 6]).unwrap();
  std::fs::write(beta_assets.join("secret.key"), "private-key-material").unwrap();
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
      beta_assets.join("secret.key"),
      std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::os::unix::fs::symlink("/etc/hosts", beta_assets.join("link")).unwrap();
  }

  let alpha_out = d.join("alpha_pulled");
  let pulled = transfer(
    &mut alpha,
    &format!("beta:{}", beta_assets.display()),
    alpha_out.to_str().unwrap(),
    false,
  )
  .await
  .unwrap();
  assert_eq!(pulled.from_node, "beta");
  assert_eq!(pulled.to_node, "alpha");
  assert_eq!(pulled.files, 3);
  #[cfg(unix)]
  assert_eq!(pulled.skipped_symlinks, 1);
  assert!(alpha_out.join("empty_dir").is_dir());
  assert_eq!(
    std::fs::read_to_string(alpha_out.join("manifest.json")).unwrap(),
    r#"{"v":1}"#
  );
  assert_eq!(
    std::fs::read(alpha_out.join("textures/albedo.raw")).unwrap(),
    vec![9, 8, 7, 6]
  );
  assert_eq!(
    std::fs::read_to_string(alpha_out.join("secret.key")).unwrap(),
    "private-key-material"
  );
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
      std::fs::metadata(alpha_out.join("secret.key"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777,
      0o600
    );
  }
  assert!(!alpha_out.join("link").exists());

  // 4) Durable blobs in `<data>/blobs` are untouched, AND transient blobs in
  // `<data>/transfers` were refcount-cleaned on both nodes.
  let secret_hash = stitch_records::BlobHash(blake3::hash(b"private-key-material"));
  let payload_hash = stitch_records::BlobHash(blake3::hash(&new_payload));
  let alpha_blobs = BlobStore::open(&alpha_data.join("blobs")).unwrap();
  let beta_blobs = BlobStore::open(&beta_data.join("blobs")).unwrap();
  let alpha_xfers = BlobStore::open_private(&alpha_data.join("transfers")).unwrap();
  let beta_xfers = BlobStore::open_private(&beta_data.join("transfers")).unwrap();
  assert!(!alpha_blobs.contains(&secret_hash));
  assert!(!beta_blobs.contains(&secret_hash));
  assert!(!alpha_xfers.contains(&secret_hash));
  assert!(!beta_xfers.contains(&secret_hash));
  assert!(!alpha_xfers.contains(&payload_hash));
  assert!(!beta_xfers.contains(&payload_hash));

  // 5) Two concurrent pulls of the same large file from beta -> alpha:
  // per-hash lock prevents interleaved partial writes, both copies match byte
  // for byte, and refcounted cleanup leaves zero blobs behind in `transfers`.
  let shared_payload: Vec<u8> = (0..512_000u32).map(|i| ((i * 31) % 251) as u8).collect();
  let shared_src = d.join("beta_shared.bin");
  std::fs::write(&shared_src, &shared_payload).unwrap();
  let dst1 = d.join("alpha_concurrent_1.bin");
  let dst2 = d.join("alpha_concurrent_2.bin");
  let mut alpha2 = Client::connect(&alpha_data).await.unwrap();
  let src_spec = format!("beta:{}", shared_src.display());
  let (r1, r2) = tokio::join!(
    transfer(&mut alpha, &src_spec, dst1.to_str().unwrap(), false),
    transfer(&mut alpha2, &src_spec, dst2.to_str().unwrap(), false),
  );
  r1.unwrap();
  r2.unwrap();
  assert_eq!(std::fs::read(&dst1).unwrap(), shared_payload);
  assert_eq!(std::fs::read(&dst2).unwrap(), shared_payload);
  let shared_hash = stitch_records::BlobHash(blake3::hash(&shared_payload));
  assert!(!alpha_xfers.contains(&shared_hash));
  assert!(!beta_xfers.contains(&shared_hash));

  // 6) A durable blob in `<data>/blobs` with the same content as a transferred
  // file is NEVER removed when the transfer finishes.
  let durable_bytes = b"shared-with-durable-store";
  let (durable_hash, _) = beta_blobs
    .put_bytes(durable_bytes)
    .map(|h| (h, durable_bytes.len()))
    .unwrap();
  let (alpha_durable_hash, _) = alpha_blobs
    .put_bytes(durable_bytes)
    .map(|h| (h, durable_bytes.len()))
    .unwrap();
  assert_eq!(durable_hash, alpha_durable_hash);
  let same_src = d.join("beta_same.txt");
  std::fs::write(&same_src, durable_bytes).unwrap();
  let same_dst = d.join("alpha_same.txt");
  transfer(
    &mut alpha,
    &format!("beta:{}", same_src.display()),
    same_dst.to_str().unwrap(),
    false,
  )
  .await
  .unwrap();
  assert!(alpha_blobs.contains(&durable_hash));
  assert!(beta_blobs.contains(&durable_hash));
  assert!(!alpha_xfers.contains(&durable_hash));
  assert!(!beta_xfers.contains(&durable_hash));

  // 7) Direct-source streaming + concurrent heavy transfer, sync, and small
  // concurrent transfer: zero bytes copied into `<data>/transfers` on either
  // node, and all three complete cleanly without starvation or drops.
  let heavy_dir = d.join("alpha_heavy");
  std::fs::create_dir_all(&heavy_dir).unwrap();
  let chunk_a: Vec<u8> = (0..(2 * 1024 * 1024usize))
    .map(|i| ((i * 17) % 251) as u8)
    .collect();
  let chunk_b: Vec<u8> = (0..(2 * 1024 * 1024usize))
    .map(|i| ((i * 29 + 7) % 251) as u8)
    .collect();
  std::fs::write(heavy_dir.join("part_a.bin"), &chunk_a).unwrap();
  std::fs::write(heavy_dir.join("part_b.bin"), &chunk_b).unwrap();
  // Also include a duplicate file with identical content to test wire dedup.
  std::fs::write(heavy_dir.join("part_a_dup.bin"), &chunk_a).unwrap();

  let tiny_src = d.join("alpha_tiny.bin");
  let tiny_bytes: Vec<u8> = (0..64_000usize).map(|i| (i % 199) as u8).collect();
  std::fs::write(&tiny_src, &tiny_bytes).unwrap();

  let heavy_dst = d.join("beta_heavy_out");
  let tiny_dst = d.join("beta_tiny_out.bin");
  let mut alpha3 = Client::connect(&alpha_data).await.unwrap();
  let mut beta2 = Client::connect(&beta_data).await.unwrap();
  let heavy_spec = format!("beta:{}", heavy_dst.display());
  let tiny_spec = format!("beta:{}", tiny_dst.display());
  let (heavy_res, tiny_res, sync_res) = tokio::join!(
    transfer(&mut alpha, heavy_dir.to_str().unwrap(), &heavy_spec, false),
    transfer(&mut alpha3, tiny_src.to_str().unwrap(), &tiny_spec, false),
    beta2.request(&Request::Sync { peer: None }),
  );
  let heavy_res = heavy_res.unwrap();
  assert_eq!(heavy_res.files, 3);
  assert_eq!(heavy_res.bytes, (chunk_a.len() * 2 + chunk_b.len()) as u64);
  assert_eq!(
    std::fs::read(heavy_dst.join("part_a.bin")).unwrap(),
    chunk_a
  );
  assert_eq!(
    std::fs::read(heavy_dst.join("part_b.bin")).unwrap(),
    chunk_b
  );
  assert_eq!(
    std::fs::read(heavy_dst.join("part_a_dup.bin")).unwrap(),
    chunk_a
  );
  let tiny_res = tiny_res.unwrap();
  assert_eq!(tiny_res.bytes, tiny_bytes.len() as u64);
  assert_eq!(std::fs::read(&tiny_dst).unwrap(), tiny_bytes);
  sync_res.unwrap();

  // Neither node staged any files into `<data>/transfers/blake3` or left
  // partials in `<data>/transfers/tmp`.
  for data_dir in [&alpha_data, &beta_data] {
    let blake_dir = data_dir.join("transfers/blake3");
    assert!(
      !blake_dir.exists() || std::fs::read_dir(&blake_dir).unwrap().count() == 0,
      "unexpected staged files in {}",
      blake_dir.display()
    );
    let tmp_dir = data_dir.join("transfers/tmp");
    assert_eq!(
      std::fs::read_dir(&tmp_dir).unwrap().count(),
      0,
      "unexpected partial files in {}",
      tmp_dir.display()
    );
  }

  // 8) Partial destination write resume without `overwrite`: pre-seed 1 of 3
  // matching files under a destination parent directory and rerun with
  // `overwrite: false`; it must resume and transfer the remaining files.
  let resume_parent = d.join("beta_resume_parent");
  let resume_root = resume_parent.join("alpha_heavy");
  std::fs::create_dir_all(&resume_root).unwrap();
  std::fs::write(resume_root.join("part_a.bin"), &chunk_a).unwrap();
  let resumed = transfer(
    &mut alpha,
    heavy_dir.to_str().unwrap(),
    &format!("beta:{}", resume_parent.display()),
    false,
  )
  .await
  .unwrap();
  assert_eq!(resumed.files, 3);
  assert_eq!(
    std::fs::read(resume_root.join("part_b.bin")).unwrap(),
    chunk_b
  );
  assert_eq!(
    std::fs::read(resume_root.join("part_a_dup.bin")).unwrap(),
    chunk_a
  );

  // 9) Single-file partial resume from sibling `.stitch-xfer-part-*` file.
  let resume_single_dst = d.join("beta_resumed_single.bin");
  let key_hex = blake3::hash(resume_single_dst.to_string_lossy().as_bytes()).to_hex();
  let pre_part = d.join(format!(".stitch-xfer-part-{}", &key_hex[..16]));
  std::fs::write(&pre_part, &chunk_a[..512 * 1024]).unwrap();
  let single_resumed = transfer(
    &mut alpha,
    heavy_dir.join("part_a.bin").to_str().unwrap(),
    &format!("beta:{}", resume_single_dst.display()),
    false,
  )
  .await
  .unwrap();
  assert_eq!(single_resumed.bytes, chunk_a.len() as u64);
  assert_eq!(std::fs::read(&resume_single_dst).unwrap(), chunk_a);
  assert!(!pre_part.exists(), "partial file must be removed on commit");

  // 10) Directory sibling staging resume: pre-seed `.stitch-xfer-<key>` with
  // one already-completed file (`part_a.bin`) and one half-written partial
  // (`.part_b.bin.stitch-part`) while the final destination does not exist yet.
  // Rerun with `overwrite: false` must keep `part_a.bin`, resume `part_b.bin`,
  // atomically rename the staging dir to the final destination, and leave no
  // staging directory behind.
  let staged_dst = d.join("beta_staged_resume");
  let dir_key = blake3::hash(staged_dst.to_string_lossy().as_bytes()).to_hex();
  let pre_staging = d.join(format!(".stitch-xfer-{}", &dir_key[..16]));
  std::fs::create_dir_all(&pre_staging).unwrap();
  std::fs::write(pre_staging.join("part_a.bin"), &chunk_a).unwrap();
  std::fs::write(
    pre_staging.join(".part_b.bin.stitch-part"),
    &chunk_b[..768 * 1024],
  )
  .unwrap();
  let dir_resumed = transfer(
    &mut alpha,
    heavy_dir.to_str().unwrap(),
    &format!("beta:{}", staged_dst.display()),
    false,
  )
  .await
  .unwrap();
  assert_eq!(dir_resumed.files, 3);
  assert_eq!(
    std::fs::read(staged_dst.join("part_a.bin")).unwrap(),
    chunk_a
  );
  assert_eq!(
    std::fs::read(staged_dst.join("part_b.bin")).unwrap(),
    chunk_b
  );
  assert_eq!(
    std::fs::read(staged_dst.join("part_a_dup.bin")).unwrap(),
    chunk_a
  );
  assert!(
    !pre_staging.exists(),
    "sibling staging dir must be renamed away on commit"
  );

  assert!(matches!(
    alpha.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  assert!(matches!(
    beta.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  alpha_node.wait().await.unwrap();
  beta_node.wait().await.unwrap();
}

/// Reads one HTTP request: its first line and JSON body.
async fn read_request(sock: &mut tokio::net::TcpStream) -> (String, Value) {
  let mut buf = Vec::new();
  let mut chunk = [0u8; 65536];
  loop {
    let n = sock.read(&mut chunk).await.unwrap();
    buf.extend_from_slice(&chunk[..n]);
    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
      let head = String::from_utf8_lossy(&buf[..end]).to_string();
      let len: usize = head
        .lines()
        .find_map(|l| {
          l.to_ascii_lowercase()
            .strip_prefix("content-length:")
            .map(|v| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
      while buf.len() < end + 4 + len {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
      }
      let body = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap_or(Value::Null);
      return (head.lines().next().unwrap_or("").to_owned(), body);
    }
  }
}

/// Anthropic's Messages API: a request whose last message is a tool's result
/// or the node's note is answered with text, else (the goal) with a call of
/// `transfer`, its input the goal. The requests' last messages are kept.
async fn serve_model() -> (String, Arc<Mutex<Vec<String>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      let (_, body) = read_request(&mut sock).await;
      let messages = body["messages"].as_array().cloned().unwrap_or_default();
      let last = messages.last().map(Value::to_string).unwrap_or_default();
      let response = match messages.len() {
        1 => {
          let goal = messages[0]["content"].to_string();
          let text = goal.replace("\\\"", "\"");
          let start = text.find("{\"from\"").expect("a transfer's input");
          let end = start + text[start..].find('}').unwrap() + 1;
          tool_use("t1", serde_json::from_str(&text[start..end]).unwrap())
        }
        _ => answer("Done."),
      };
      log.lock().unwrap().push(last);
      sock.write_all(response.as_bytes()).await.unwrap();
      sock.shutdown().await.unwrap();
    }
  });
  (base, seen)
}

/// Gemini's Decisions API: 0.95 for an input naming `precious`, else 0.05;
/// the inputs kept.
async fn serve_decisions() -> (String, Arc<Mutex<Vec<String>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}/v1beta", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      let (_, body) = read_request(&mut sock).await;
      let input = body["input"].as_str().unwrap_or_default().to_owned();
      let p = if input.contains("precious") {
        0.95
      } else {
        0.05
      };
      log.lock().unwrap().push(input);
      let reply = json!({
        "answers": {"catastrophic": {"type": "noul", "noul": p, "confidence": 0.95}},
        "usage": {"total_input_tokens": 120, "total_output_tokens": 0}
      })
      .to_string();
      let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{reply}",
        reply.len()
      );
      sock.write_all(response.as_bytes()).await.unwrap();
      sock.shutdown().await.unwrap();
    }
  });
  (base, seen)
}

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn tool_use(id: &str, input: Value) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": "transfer", "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

fn answer(text: &str) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

fn records(home: &Path, kind: &str) -> Vec<IndexedRecord> {
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  index.records(Some(kind)).unwrap()
}

async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
  for _ in 0..300 {
    if let Some(v) = f() {
      return v;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  panic!("timed out waiting for {what}");
}

/// Answering a question is the user's alone, from no sandbox: inside one
/// (an agent's `just quick`) the node rightly refuses the test's own
/// answer, so the tests that answer as the user are not run there. On
/// Linux the node's sense of "confined" is `no_new_privs` (`NoNewPrivs:` in
/// `/proc/<pid>/status`, as `peer::confined` reads it), which the fixers'
/// sandbox sets. With `CI` set (GitHub Actions does) it never skips: the
/// tests must run there, so a sandboxed CI fails them loudly.
fn outside_any_sandbox() -> bool {
  let ok = if std::env::var_os("CI").is_some() {
    true
  } else if cfg!(target_os = "macos") {
    stitch_shell::Sandbox::available(None).is_ok()
  } else if cfg!(target_os = "linux") {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|s| {
      s.lines()
        .find_map(|l| l.strip_prefix("NoNewPrivs:"))
        .is_some_and(|v| v.trim() == "0")
    })
  } else {
    true
  };
  if !ok {
    eprintln!("inside a sandbox: only the user answers questions; not run");
  }
  ok
}

/// Sets the approval mode and a provider in a node's configuration.
fn with_mode(data: &Path, mode: &str, provider: &str, url: &str) {
  let mut c = Config::load(data).unwrap();
  c.shell = Some(ShellSettings {
    approval: Some(mode.into()),
    ..Default::default()
  });
  c.threads = Some(ThreadSettings {
    titles: Some(false),
    ..Default::default()
  });
  c.providers.insert(
    provider.into(),
    ProviderConfig {
      kind: provider.into(),
      base_url: Some(url.into()),
      ..ProviderConfig::default()
    },
  );
  c.save(data).unwrap();
  keys::set(data, provider, "sk-test", Store::File).unwrap();
}

/// Starts a thread on `c` that calls `transfer` once.
async fn agent_transfers(c: &mut Client, from: &Path, to: &str, overwrite: bool) {
  let input = json!({"from": from.display().to_string(), "to": to, "overwrite": overwrite});
  let Reply::Detached(_) = c
    .request(&Request::Detach {
      goal: input.to_string(),
      model: None,
      repo: None,
      cwd: None,
      parent: None,
      budget_usd: None,
      budget_tokens: None,
      budget_minutes: None,
      max_steps: None,
      global: true,
      node: None,
      context: None,
      no_tools: false,
      tools: Vec::new(),
      skills: Vec::new(),
      keep: false,
      memory: false,
      read_only: false,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
}

/// A conversation's turn, to its end.
async fn talks(c: &mut Client, text: String) {
  c.chat(
    &Request::Chat {
      thread: None,
      text,
      attachments: Vec::new(),
      model: None,
      repo: None,
      cwd: None,
      global: true,
      env: Vec::new(),
      tools: Vec::new(),
      skills: Vec::new(),
      place: None,
      memory: None,
      end_user: None,
      node: None,
      spoken: false,
      scopes: Vec::new(),
      ttl_secs: None,
    },
    |_| None,
  )
  .await
  .unwrap();
}

async fn allow(c: &mut Client, question: &IndexedRecord, always: bool) {
  c.request(&Request::Answer {
    question: question.id.to_string(),
    allow: true,
    reason: None,
    always,
  })
  .await
  .unwrap();
}

/// An agent's transfer to a node in auto runs unless it replaces files and
/// the guard flags that; one that waits goes on as a job; in ask mode
/// "always" is offered, and holds.
#[tokio::test(flavor = "multi_thread")]
async fn an_agents_transfer_asks_only_what_the_target_nodes_mode_asks() {
  if !outside_any_sandbox() {
    return;
  }
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (alpha_data, beta_data) = (d.join("alpha"), d.join("beta"));
  let (model, seen) = serve_model().await;
  let (gemini, judged) = serve_decisions().await;

  config(&alpha_data, "alpha", free_port());
  with_mode(&alpha_data, "allow", "anthropic", &model);
  RecordRoot::init(
    &alpha_data.join("home"),
    "home".parse().unwrap(),
    Role::Home,
  )
  .unwrap();
  let alpha_node = restart(&alpha_data).await;
  let mut alpha = Client::connect(&alpha_data).await.unwrap();
  let Reply::Ticket(ticket) = alpha
    .request(&Request::Invite { ttl_secs: 300 })
    .await
    .unwrap()
  else {
    panic!("expected Ticket");
  };
  let beta_port = free_port();
  config(&beta_data, "beta", beta_port);
  with_mode(&beta_data, "auto", "gemini", &gemini);
  join(&beta_data, "beta", beta_port, &ticket.parse().unwrap()).await;
  let beta_node = restart(&beta_data).await;
  let mut beta = Client::connect(&beta_data).await.unwrap();
  let _ = alpha.request(&Request::Sync { peer: None }).await.unwrap();

  let questions = || records(&beta_data.join("home"), "question");
  let src = d.join("src.txt");
  let has = |p: &Path, text: &str| std::fs::read_to_string(p).is_ok_and(|t| t == text);

  // Auto, a new file: nothing asked, nothing judged.
  let dst = d.join("plain.txt");
  std::fs::write(&src, "one").unwrap();
  let to = format!("beta:{}", dst.display());
  agent_transfers(&mut alpha, &src, &to, false).await;
  until("the new file", || has(&dst, "one").then_some(())).await;
  assert!(judged.lock().unwrap().is_empty());

  // Auto, a file replaced: judged, and cleared.
  std::fs::write(&src, "two").unwrap();
  agent_transfers(&mut alpha, &src, &to, true).await;
  until("the replaced file", || has(&dst, "two").then_some(())).await;
  assert!(judged.lock().unwrap()[0].contains("replaces_existing_files"));
  assert!(questions().is_empty(), "nothing was asked");

  // Auto, flagged: asked, the user's alone; the call does not hold its
  // thread, which is told once the transfer is done.
  stitch_node::transfer::CALL_WAITS_MS.store(500, std::sync::atomic::Ordering::Relaxed);
  let precious = d.join("precious.txt");
  std::fs::write(&precious, "old").unwrap();
  let to = format!("beta:{}", precious.display());
  let mut talk = Client::connect(&alpha_data).await.unwrap();
  let chat = tokio::spawn({
    let input = json!({"from": src.display().to_string(), "to": to, "overwrite": true});
    async move { talks(&mut talk, input.to_string()).await }
  });
  let q = until("the guard's question", || questions().pop()).await;
  let command = q.fields["command"].as_str().unwrap();
  assert!(command.starts_with("⚠ Hazard guard 0.95"), "{command}");
  assert_eq!(q.fields["user_only"], true);
  assert!(q.fields.get("grant").is_none(), "no \"always\" for it");
  let said = |what: &str| seen.lock().unwrap().iter().any(|m| m.contains(what));
  until("the call to return", || {
    said("it goes on as job").then_some(())
  })
  .await;
  chat.await.unwrap();
  assert!(has(&precious, "old"), "its turn ended, the transfer waits");
  allow(&mut beta, &q, false).await;
  until("the allowed write", || has(&precious, "two").then_some(())).await;
  until("the thread to be told", || {
    said("is done after").then_some(())
  })
  .await;
  stitch_node::transfer::CALL_WAITS_MS.store(60_000, std::sync::atomic::Ordering::Relaxed);

  // Ask: "always" is offered, and the next one runs.
  beta
    .request(&Request::Mode {
      mode: Some("ask".into()),
      cwd: None,
    })
    .await
    .unwrap();
  let third = d.join("third.txt");
  let to = format!("beta:{}", third.display());
  agent_transfers(&mut alpha, &src, &to, false).await;
  let q = until("the question", || {
    questions().into_iter().find(|x| x.id != q.id)
  })
  .await;
  assert_eq!(q.fields["grant"], json!(["transfer:write"]));
  allow(&mut beta, &q, true).await;
  until("the third file", || has(&third, "two").then_some(())).await;
  let fourth = d.join("fourth.txt");
  let to = format!("beta:{}", fourth.display());
  agent_transfers(&mut alpha, &src, &to, false).await;
  until("the fourth file", || has(&fourth, "two").then_some(())).await;
  assert_eq!(questions().len(), 2);
  // Replacing files is granted apart.
  agent_transfers(&mut alpha, &src, &to, true).await;
  let q = until("the overwrite's question", || {
    (questions().len() == 3).then(|| {
      questions()
        .into_iter()
        .find(|q| q.fields["grant"] == json!(["transfer:write-overwrite"]))
        .unwrap()
    })
  })
  .await;
  allow(&mut beta, &q, false).await;

  alpha.request(&Request::Stop).await.unwrap();
  beta.request(&Request::Stop).await.unwrap();
  alpha_node.wait().await.unwrap();
  beta_node.wait().await.unwrap();
}
