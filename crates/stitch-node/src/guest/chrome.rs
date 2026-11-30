//! The guest's host on desktops (design §2.32): headless Chrome, the
//! node's own (`web::chrome`: the executable the web tools find, or
//! `browser.chrome`), launched apart from theirs in a profile of its own
//! that stays (`<data>/guest/chrome`: the guests' disks are in its
//! storage, each guest's origin its own), never the user's browser nor its
//! extension. Each guest is a page of its own (`another`). The kernel needs
//! JSPI: Chrome 137 or newer, checked before the page loads and said when
//! it is too old or missing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use chromiumoxide::{Browser, Page};

use super::GuestHost;
use crate::config::BrowserSettings;
use crate::web::chrome::Chrome;

/// The first Chrome with JSPI on by default (WebAssembly's JavaScript
/// promise integration, which the kernel's worker needs).
pub const JSPI_CHROME: u32 = 137;

/// A page of the guest's Chrome: `load` opens one, `unload` closes it.
pub struct ChromeHost {
  chrome: Arc<Chrome>,
  rt: tokio::runtime::Handle,
  page: Mutex<Option<Loaded>>,
  /// The last page's close, awaited (5 s at most) before the next page
  /// loads: its worker's OPFS disk is released before a page of the same
  /// origin opens it again.
  closing: Mutex<Option<tokio::task::JoinHandle<()>>>,
  /// Pages loaded so far (tests).
  pub(crate) loads: AtomicU32,
}

struct Loaded {
  /// Kept running while a page is loaded.
  _browser: Arc<Browser>,
  page: Page,
}

/// The guests' Chrome profile: kept, their disks in its storage.
pub(crate) fn profile_dir(data: &Path) -> PathBuf {
  data.join("guest").join("chrome")
}

impl ChromeHost {
  /// The node's: a Chrome of its own, found as the web tools find theirs.
  pub fn new(data: &Path, settings: BrowserSettings, rt: tokio::runtime::Handle) -> ChromeHost {
    ChromeHost::with(
      Arc::new(Chrome::plain(data, settings, profile_dir(data))),
      rt,
    )
  }

  fn with(chrome: Arc<Chrome>, rt: tokio::runtime::Handle) -> ChromeHost {
    ChromeHost {
      chrome,
      rt,
      page: Mutex::new(None),
      closing: Mutex::new(None),
      loads: AtomicU32::new(0),
    }
  }

  /// Whether a page is loaded now.
  #[cfg(test)]
  pub(crate) fn loaded(&self) -> bool {
    self.page.lock().expect("page lock").is_some()
  }

  async fn open(&self, url: &str) -> Result<Loaded, String> {
    let browser = self.chrome.browser().await?;
    let v = browser.version().await.map_err(|e| e.to_string())?;
    if let Some(major) = major_of(&v.product)
      && major < JSPI_CHROME
    {
      return Err(too_old(&v.product, major));
    }
    // The default context, whose storage is the profile's (a browser
    // context of its own would be off the record: its disk gone with it).
    let page = browser.new_page(url).await.map_err(|e| e.to_string())?;
    Ok(Loaded {
      _browser: browser,
      page,
    })
  }
}

fn too_old(what: &str, major: u32) -> String {
  format!(
    "{what} is Chrome {major}; the Linux guest needs Chrome {JSPI_CHROME} or newer (JSPI): update \
     it, run `stitch browser install`, or name a newer one in config.toml's browser.chrome"
  )
}

impl GuestHost for ChromeHost {
  fn load(&self, url: &str) -> Result<(), String> {
    self.unload();
    if let Some(c) = self.closing.lock().expect("closing lock").take() {
      let _ = self
        .rt
        .block_on(tokio::time::timeout(std::time::Duration::from_secs(5), c));
    }
    let loaded = self.rt.block_on(self.open(url))?;
    *self.page.lock().expect("page lock") = Some(loaded);
    self.loads.fetch_add(1, Ordering::SeqCst);
    Ok(())
  }

  fn unload(&self) {
    if let Some(l) = self.page.lock().expect("page lock").take() {
      let closing = self.rt.spawn(async move {
        let Loaded { _browser, page } = l;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), page.close()).await;
        drop(_browser);
      });
      *self.closing.lock().expect("closing lock") = Some(closing);
    }
  }

  fn another(&self) -> Option<Arc<dyn GuestHost>> {
    Some(Arc::new(ChromeHost::with(
      self.chrome.clone(),
      self.rt.clone(),
    )))
  }

  fn ready(&self) -> Result<(), String> {
    let exe = self
      .chrome
      .executable()
      .map_err(|e| format!("the Linux guest runs in headless Chrome: {e}"))?;
    match version_of(&exe) {
      Some((said, major)) if major < JSPI_CHROME => Err(too_old(&said, major)),
      Some(_) => Ok(()),
      // Unknown (it did not say): the page's load checks it again.
      None => Ok(()),
    }
  }

  fn forget(&self, origin: &str) {
    use chromiumoxide::cdp::browser_protocol::storage::ClearDataForOriginParams;
    let chrome = self.chrome.clone();
    let origin = origin.to_owned();
    let _ = self.rt.block_on(async move {
      let browser = chrome.browser().await?;
      browser
        .execute(ClearDataForOriginParams::new(origin, "all"))
        .await
        .map_err(|e| e.to_string())
        .map(|_| ())
    });
  }

  fn describe(&self) -> String {
    match self.chrome.executable() {
      Ok(exe) => match version_of(&exe) {
        Some((said, _)) => format!("headless Chrome: {said} ({})", exe.display()),
        None => format!("headless Chrome: {} (its version unknown)", exe.display()),
      },
      Err(e) => format!("headless Chrome: none ({e})"),
    }
  }
}

/// The major version in what a browser says of itself (`Google Chrome
/// 157.0.8103.78`, `HeadlessChrome/157.0.8103.78`).
pub(crate) fn major_of(s: &str) -> Option<u32> {
  s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
    .find(|t| t.contains('.') && t.starts_with(|c: char| c.is_ascii_digit()))
    .and_then(|t| t.split('.').next()?.parse().ok())
}

/// What `exe --version` says and its major version, by executable and
/// its modification time (asked once each).
fn version_of(exe: &Path) -> Option<(String, u32)> {
  type Seen = HashMap<(PathBuf, Option<std::time::SystemTime>), Option<(String, u32)>>;
  static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
  let key = (
    exe.to_owned(),
    std::fs::metadata(exe).and_then(|m| m.modified()).ok(),
  );
  if let Some(v) = SEEN
    .lock()
    .expect("versions lock")
    .get_or_insert_with(HashMap::new)
    .get(&key)
  {
    return v.clone();
  }
  let said = ask_version(exe);
  SEEN
    .lock()
    .expect("versions lock")
    .get_or_insert_with(HashMap::new)
    .insert(key, said.clone());
  said
}

/// Runs `exe --version`, five seconds at most.
fn ask_version(exe: &Path) -> Option<(String, u32)> {
  let mut child = std::process::Command::new(exe)
    .arg("--version")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .spawn()
    .ok()?;
  let started = std::time::Instant::now();
  loop {
    match child.try_wait() {
      Ok(Some(_)) => break,
      Ok(None) if started.elapsed() < std::time::Duration::from_secs(5) => {
        std::thread::sleep(std::time::Duration::from_millis(20));
      }
      _ => {
        let _ = child.kill();
        let _ = child.wait();
        return None;
      }
    }
  }
  let mut out = String::new();
  std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
  let said = out.trim().to_owned();
  let major = major_of(&said)?;
  Some((said, major))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_browser_s_version_is_read_from_what_it_says() {
    assert_eq!(major_of("Google Chrome 157.0.8103.78"), Some(157));
    assert_eq!(major_of("HeadlessChrome/136.0.7103.1"), Some(136));
    assert_eq!(
      major_of("Google Chrome for Testing 156.0.8078.4"),
      Some(156)
    );
    assert_eq!(major_of("no version"), None);
    assert!(too_old("Chromium 120.0.1", 120).contains("137"));
  }
}
