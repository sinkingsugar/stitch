//! Direct file and directory transfers between Stitch nodes: push, pull,
//! overwrite guard, Unix file modes (`0600` & executable bits), empty
//! directories, symlink skipping, concurrent same-file pulls, and isolated
//! transient store cleanup (preserving durable `<data>/blobs`).

use std::path::Path;
use std::sync::Arc;

use stitch_net::{BlobPolicy, Discovery, Net, NodeState, Peers, Policy, Ticket, bind};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config};
use stitch_node::transfer::TransferResult;
use stitch_store::{BlobStore, Index, RecordRoot, Role};

fn free_port() -> u16 {
  std::net::UdpSocket::bind("127.0.0.1:0")
    .unwrap()
    .local_addr()
    .unwrap()
    .port()
}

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
  let endpoint = bind(key.clone(), Discovery::Local, Some(port))
    .await
    .unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("inviter holds home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind(key, Discovery::Local, Some(port)).await.unwrap();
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
  let alpha_node = stitch_node::start(&alpha_data).await.unwrap();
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
  let beta_node = stitch_node::start(&beta_data).await.unwrap();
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
