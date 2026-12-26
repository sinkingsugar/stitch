use super::*;
use std::fs;
use stitch_providers::Message;

fn request(text: &str) -> Request {
  Request::new(MODEL, vec![Message::user(vec![Content::Text(text.into())])])
}

#[test]
fn keeps_recent_exchanges_without_clipping_the_question() {
  let mut r = request(&"古".repeat(2000));
  r.system = Some("large agent prompt".repeat(2000));
  r.messages.push(Message {
    role: Role::Assistant,
    content: vec![Content::Text("orphan".into())],
    native: None,
  });
  r.messages.extend(request("last").messages);
  fit_host(&mut r, &Counter(4096)).unwrap();
  assert_eq!(prompt(&r), "User: last\n");
  assert_eq!(r.max_tokens, 1024);
  assert!(r.system.unwrap().len() < 200);
  let mut long = request(&"x".repeat(4096));
  assert!(fit_host(&mut long, &Counter(4096)).is_err());
  fit_host(&mut long, &Counter(8192)).unwrap();
  fit_host(&mut request(&"古".repeat(2000)), &Counter(8192)).unwrap();
  fit_host(&mut request(&"x".repeat(16000)), &Counter(32768)).unwrap();
}
struct Counter(u32);
impl Host for Counter {
  fn context_window(&self) -> u32 {
    self.0
  }
  fn count_tokens(&self, instructions: &str, text: &str) -> Option<u32> {
    assert!(!instructions.is_empty());
    Some(text.chars().map(|c| if c == '古' { 2 } else { 1 }).sum())
  }
  fn unavailable(&self) -> Option<String> {
    None
  }
  fn generate(&self, _: Request, _: mpsc::Sender<String>) -> Result<(), String> {
    unreachable!()
  }
}
#[test]
fn images_need_an_opt_in_and_fit_the_window() {
  let mut r = request("look");
  let image = Content::Image {
    media_type: "image/png".into(),
    data: b"\x89PNG\r\n\x1a\n".to_vec(),
  };
  r.messages[0].content.push(image.clone());
  assert!(compact(&mut r.clone(), 4096, (false, false)).is_err());
  compact(&mut r, 4096, (true, false)).unwrap();
  assert_eq!(r.messages[0].content[1], image);
  r.messages[0]
    .content
    .extend([image.clone(), image.clone(), image]);
  assert!(compact(&mut r, 4096, (true, false)).is_err());
  compact(&mut r, 8192, (true, false)).unwrap();
}
struct Fake;
impl Host for Fake {
  fn unavailable(&self) -> Option<String> {
    None
  }
  fn generate(&self, r: Request, stream: mpsc::Sender<String>) -> Result<(), String> {
    assert!(r.tools.is_empty());
    assert_eq!(prompt(&r), "User: hello\n");
    for token in ["one", " two"] {
      stream.blocking_send(token.into()).unwrap();
    }
    Ok(())
  }
}
#[tokio::test]
async fn discovered_without_restart_streams_and_never_substitutes() {
  let d = tempfile::tempdir().unwrap();
  let (p, _, _) = crate::config::Config::default()
    .resolve(d.path(), Some("apple/on-device"))
    .unwrap();
  assert!(p.models().await.unwrap().is_empty());
  assert!(p.stream(&request("hello"), &mut |_| {}).await.is_err());
  install(d.path(), Arc::new(Fake));
  assert_eq!(p.models().await.unwrap(), [MODEL]);
  let mut events = vec![];
  let response = p
    .stream(&request("hello"), &mut |e| events.push(e))
    .await
    .unwrap();
  assert_eq!(response.text(), "one two");
  assert_eq!(events.len(), 2);
  let mut bad = request("hello");
  bad.model = "other".into();
  assert!(p.stream(&bad, &mut |_| {}).await.is_err());
}
struct Pending(mpsc::Sender<bool>);
impl Host for Pending {
  fn unavailable(&self) -> Option<String> {
    None
  }
  fn generate(&self, _: Request, stream: mpsc::Sender<String>) -> Result<(), String> {
    self.0.blocking_send(false).unwrap();
    for _ in 0..200 {
      if stream.is_closed() {
        self.0.blocking_send(true).unwrap();
        return Err("cancelled".into());
      }
      std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("no cancellation")
  }
}
#[tokio::test]
async fn stopping_before_first_delta_notifies_the_host() {
  let d = tempfile::tempdir().unwrap();
  let p = provider(d.path());
  let (tx, mut rx) = mpsc::channel(2);
  install(d.path(), Arc::new(Pending(tx)));
  let task = tokio::spawn(async move { p.stream(&request("hello"), &mut |_| {}).await });
  assert_eq!(rx.recv().await, Some(false));
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
  assert_eq!(
    tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
      .await
      .unwrap(),
    Some(true)
  );
}
#[tokio::test]
async fn staged_header_is_checked_and_survives_container_relocation() {
  let d = tempfile::tempdir().unwrap();
  let first = d.path().join("first");
  let root = crate::local::files_dir(&first);
  fs::create_dir_all(&root).unwrap();
  let file = "abc123.gguf";
  let path = root.join(file);
  fs::write(&path, b"not gguf").unwrap();
  assert!(files::register(&first, "small", file, 4096).is_err());
  let mut b = b"GGUF".to_vec();
  b.extend(3u32.to_le_bytes());
  b.extend(1u64.to_le_bytes());
  b.extend(1u64.to_le_bytes());
  b.extend(20u64.to_le_bytes());
  b.extend(b"general.architecture");
  b.extend(8u32.to_le_bytes());
  b.extend(5u64.to_le_bytes());
  b.extend(b"llama");
  fs::write(&path, b).unwrap();
  assert!(files::register(&first, "../bad", file, 4096).is_err());
  assert!(files::register(&first, "small", "../abc123.gguf", 4096).is_err());
  #[cfg(unix)]
  {
    std::os::unix::fs::symlink(&path, root.join("abc.gguf")).unwrap();
    assert!(files::register(&first, "small", "abc.gguf", 4096).is_err());
  }
  let projector = "def456.gguf";
  let proj = root.join(projector);
  let mut header = fs::read(&path).unwrap();
  fs::write(&proj, &header).unwrap();
  assert!(files::register_pair(&first, "small", file, Some(projector), 4096).is_err());
  header.truncate(header.len() - 13);
  header.extend(4u64.to_le_bytes());
  header.extend(b"clip");
  header[16] = 3;
  for key in ["clip.has_audio_encoder", "clip.has_vision_encoder"] {
    header.extend((key.len() as u64).to_le_bytes());
    header.extend(key.as_bytes());
    header.extend(7u32.to_le_bytes());
    header.push(1);
  }
  fs::write(&proj, &header).unwrap();
  files::register_pair(&first, "small", file, Some(projector), 4096).unwrap();
  fs::copy(&path, root.join("aa.gguf")).unwrap();
  assert!(files::register_pair(&first, "shared", "aa.gguf", Some(projector), 4096).is_err());
  assert!(files::register(&first, "small", file, 8192).is_err());
  assert!(files::register(&first, "other", file, 8192).is_err());
  let next = d.path().join("next");
  fs::rename(first, &next).unwrap();
  let p = crate::local::provider(&next, None);
  assert_eq!(p.models().await.unwrap(), ["small"]);
  let info = files::list(&next).pop().unwrap();
  assert!(info.error.is_none());
  assert_eq!(info.context, 4096);
  assert!(info.audio && info.vision);
  assert_eq!(info.projector_bytes, header.len() as u64);
  assert!(info.bytes > info.projector_bytes);
  files::set_context(&next, "small", 131072).unwrap();
  let edited = files::list(&next).pop().unwrap();
  assert_eq!(edited.requested_context, 131072);
  assert_eq!(edited.projector_bytes, info.projector_bytes);
  assert!(files::set_context(&next, "small", 100).is_err());
  files::set_context(&next, "small", 0).unwrap();
  assert_eq!(files::list(&next).pop().unwrap().requested_context, 0);
  files::retry(&next, "small").unwrap();
  files::remove(&next, "small").unwrap();
  assert!(!crate::local::files_dir(&next).join(file).exists());
  assert!(!crate::local::files_dir(&next).join(projector).exists());
  assert!(p.models().await.unwrap().is_empty());
}
