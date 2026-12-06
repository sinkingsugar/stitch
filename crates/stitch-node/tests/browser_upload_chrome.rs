//! Real-Chrome repro for issue 2026-11-09T091843Z-gamer-nag2: CDP
//! `DOM.setFileInputFiles` only records the path; Chrome reads the file when
//! the form is submitted. Needs Chromium:
//! `cargo test -p stitch-node --test browser_upload_chrome -- --ignored --nocapture`
//! (`CHROMIUM=/path` overrides /usr/bin/chromium).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

const PAGE: &str = "<html><body><form method=post enctype=multipart/form-data action=/submit>\
<input type=file name=f id=f><button id=go type=submit>go</button></form></body></html>";

type Posts = Arc<Mutex<Vec<Vec<u8>>>>;

/// A page at `/` and a recorder of POST bodies at `/submit`.
async fn serve() -> (u16, Posts) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  let posts: Posts = Default::default();
  let rec = posts.clone();
  tokio::spawn(async move {
    loop {
      let (mut s, _) = listener.accept().await.unwrap();
      let rec = rec.clone();
      tokio::spawn(async move {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
          if s.read(&mut b).await.unwrap_or(0) == 0 {
            return;
          }
          head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let len = head
          .lines()
          .find_map(|l| {
            l.to_lowercase()
              .strip_prefix("content-length:")
              .map(|v| v.trim().parse().unwrap_or(0))
          })
          .unwrap_or(0usize);
        let mut body = vec![0u8; len];
        if s.read_exact(&mut body).await.is_err() {
          return;
        }
        let out = if head.starts_with("POST /submit") {
          rec.lock().unwrap().push(body);
          "posted"
        } else if head.starts_with("GET / ") {
          PAGE
        } else {
          ""
        };
        let r = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
        let _ = s.write_all(r.as_bytes()).await;
      });
    }
  });
  (port, posts)
}

struct Cdp {
  ws: tokio_tungstenite::WebSocketStream<TcpStream>,
  id: u64,
  events: Vec<Value>,
  session: Option<String>,
}

impl Cdp {
  async fn call(&mut self, method: &str, params: Value) -> Value {
    self.id += 1;
    let id = self.id;
    let mut m = json!({"id": id, "method": method, "params": params});
    if let Some(s) = &self.session {
      m["sessionId"] = json!(s);
    }
    self.ws.send(Message::text(m.to_string())).await.unwrap();
    loop {
      let v = self.next().await.expect("cdp closed");
      if v["id"] == id {
        assert!(v.get("error").is_none(), "{method}: {v}");
        return v["result"].clone();
      }
      self.events.push(v);
    }
  }
  async fn next(&mut self) -> Option<Value> {
    loop {
      match self.ws.next().await? {
        Ok(Message::Text(t)) => return serde_json::from_str(t.as_str()).ok(),
        Ok(_) => continue,
        Err(_) => return None,
      }
    }
  }
  /// Collect events for `ms`.
  async fn settle(&mut self, ms: u64) {
    let end = tokio::time::Instant::now() + Duration::from_millis(ms);
    while let Ok(Some(v)) = tokio::time::timeout_at(end, self.next()).await {
      self.events.push(v);
    }
  }
  async fn eval(&mut self, js: &str) -> Value {
    let r = self
      .call(
        "Runtime.evaluate",
        json!({"expression": js, "returnByValue": true}),
      )
      .await;
    r["result"]["value"].clone()
  }
}

/// What one case observed.
#[derive(Debug)]
struct Seen {
  posts: Vec<Vec<u8>>,
  navigated: Vec<String>,
  errors: Vec<String>,
}

fn has(b: &[u8], needle: &[u8]) -> bool {
  b.windows(needle.len()).any(|w| w == needle)
}

/// Load the form, set `#f` to the file `set` makes (given the original path),
/// run `then`, submit, and report what happened.
async fn case(
  cdp: &mut Cdp,
  port: u16,
  posts: &Posts,
  set: impl Fn(&std::path::Path) -> std::path::PathBuf,
  then: impl Fn(&std::path::Path, &std::path::Path),
) -> Seen {
  posts.lock().unwrap().clear();
  let dir = tempfile::tempdir().unwrap();
  let orig = dir.path().join("upload.txt");
  std::fs::write(&orig, "HELLO-UPLOAD-BYTES").unwrap();
  cdp
    .call(
      "Page.navigate",
      json!({"url": format!("http://127.0.0.1:{port}/")}),
    )
    .await;
  cdp.settle(800).await;
  let r = cdp
    .call(
      "Runtime.evaluate",
      json!({"expression": "document.getElementById('f')"}),
    )
    .await;
  let object_id = r["result"]["objectId"].as_str().expect("#f").to_string();
  let chosen = set(&orig);
  cdp
    .call(
      "DOM.setFileInputFiles",
      json!({"files": [chosen.to_str().unwrap()], "objectId": object_id}),
    )
    .await;
  then(&orig, &chosen);
  cdp.events.clear();
  cdp.eval("document.getElementById('go').click()").await;
  cdp.settle(2500).await;
  let mut navigated = vec![];
  let mut errors = vec![];
  for e in &cdp.events {
    if e["method"] == "Page.frameNavigated" {
      navigated.push(
        e["params"]["frame"]["url"]
          .as_str()
          .unwrap_or("")
          .to_string(),
      );
      if let Some(u) = e["params"]["frame"]["unreachableUrl"].as_str() {
        errors.push(format!("unreachable {u}"));
      }
    }
    if e["method"] == "Network.loadingFailed" {
      errors.push(e["params"]["errorText"].as_str().unwrap_or("").to_string());
    }
  }
  let seen = Seen {
    posts: posts.lock().unwrap().clone(),
    navigated,
    errors,
  };
  for p in &seen.posts {
    println!("POST body: {:?}", String::from_utf8_lossy(p));
  }
  println!("navigated {:?} errors {:?}", seen.navigated, seen.errors);
  seen
}

#[tokio::test]
#[ignore = "needs chromium"]
async fn set_file_input_files_reads_at_submit() {
  let (port, posts) = serve().await;
  let profile = tempfile::tempdir().unwrap();
  let bin = std::env::var("CHROMIUM").unwrap_or("/usr/bin/chromium".into());
  let mut child = tokio::process::Command::new(bin)
    .args([
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu",
      "--remote-debugging-port=0",
      "--no-first-run",
      "about:blank",
    ])
    .arg(format!("--user-data-dir={}", profile.path().display()))
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .expect("chromium");
  let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
  let url = tokio::time::timeout(Duration::from_secs(30), async {
    while let Some(l) = lines.next_line().await.unwrap() {
      if let Some(u) = l.split("listening on ").nth(1) {
        return u.trim().to_string();
      }
    }
    panic!("no DevTools line")
  })
  .await
  .unwrap();
  tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
  let addr = url
    .trim_start_matches("ws://")
    .split('/')
    .next()
    .unwrap()
    .to_string();
  let tcp = TcpStream::connect(&addr).await.unwrap();
  let (ws, _) = tokio_tungstenite::client_async(url.as_str(), tcp)
    .await
    .unwrap();
  let mut cdp = Cdp {
    ws,
    id: 0,
    events: vec![],
    session: None,
  };
  let t = cdp
    .call("Target.createTarget", json!({"url": "about:blank"}))
    .await;
  let a = cdp
    .call(
      "Target.attachToTarget",
      json!({"targetId": t["targetId"], "flatten": true}),
    )
    .await;
  cdp.session = Some(a["sessionId"].as_str().unwrap().to_string());
  for m in [
    "Page.enable",
    "Network.enable",
    "DOM.enable",
    "Runtime.enable",
  ] {
    cdp.call(m, json!({})).await;
  }

  // A: control, the file is there at submit.
  let a = case(&mut cdp, port, &posts, |p| p.to_path_buf(), |_, _| {}).await;
  assert_eq!(a.posts.len(), 1, "A: {a:?}");
  assert!(has(&a.posts[0], b"HELLO-UPLOAD-BYTES"), "A: bytes missing");

  // B: the file is deleted between setFileInputFiles and submit.
  let b = case(
    &mut cdp,
    port,
    &posts,
    |p| p.to_path_buf(),
    |orig, _| std::fs::remove_file(orig).unwrap(),
  )
  .await;
  let arrived_with_bytes = b.posts.iter().any(|p| has(p, b"HELLO-UPLOAD-BYTES"));
  assert!(
    !arrived_with_bytes,
    "B: bytes arrived although the file was deleted: {b:?}"
  );
  // Observed: no POST at all; the frame navigates to chrome-error:// with
  // net::ERR_FILE_NOT_FOUND for the /submit URL.
  assert!(b.posts.is_empty(), "B: {b:?}");
  assert!(
    b.navigated.iter().any(|u| u.starts_with("chrome-error://")),
    "B: {b:?}"
  );
  assert!(
    b.errors.iter().any(|e| e == "net::ERR_FILE_NOT_FOUND"),
    "B: {b:?}"
  );

  // C: a staged copy is set, the original deleted: the copy survives.
  let c = case(
    &mut cdp,
    port,
    &posts,
    |p| {
      let copy = p.with_file_name("staged.txt");
      std::fs::copy(p, &copy).unwrap();
      copy
    },
    |orig, _| std::fs::remove_file(orig).unwrap(),
  )
  .await;
  assert_eq!(c.posts.len(), 1, "C: {c:?}");
  assert!(has(&c.posts[0], b"HELLO-UPLOAD-BYTES"), "C: bytes missing");
}
