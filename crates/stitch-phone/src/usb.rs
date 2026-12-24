//! The real phone: found by the system's usbmuxd, which also keeps the
//! pairing record, and reached through CoreDevice's tunnel, its TCP/IP stack
//! in this process (no root, no network interface).

use std::path::{Path, PathBuf};
use std::time::Duration;

use idevice::amfi::AmfiClient;
use idevice::core_device::hid::{
  ButtonState, IndigoHidClient, TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
  UniversalHidServiceClient,
};
use idevice::core_device::{AppServiceClient, ImageFormat, ScreenCaptureServiceClient};
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::cryptexd::{Cryptex1Assets, CryptexdClient, install_ddi};
use idevice::lockdown::LockdownClient;
use idevice::provider::{IdeviceProvider, RsdProvider, UsbmuxdProvider};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::usbmuxd::{Connection, UsbmuxdAddr};
use idevice::{IdeviceService, ReadWrite, RsdService};

use crate::keys::{LEFT_SHIFT, key_of};
use crate::stream::{self, Stream};
use crate::{App, Backend, Check, Found, Fut, Input, Link, MIN_IOS, Point, Result};

const LABEL: &str = "stitch";
/// The developer image, among the cryptexes a phone has.
const IMAGE: &str = "com.apple.MobileAsset.DDI";
/// HID's Consumer page, which has the phone's buttons.
const CONSUMER: u64 = 0x0C;
/// An event sent to the key service sooner after it is opened is lost
/// (iphone-control's measurements).
const KEYS_SETTLE: Duration = Duration::from_millis(200);

/// Every step has a limit: a stalled cable gives an error, never a hang.
pub(crate) async fn limit<T, E: std::fmt::Display>(
  what: &str,
  secs: u64,
  step: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
  match tokio::time::timeout(Duration::from_secs(secs), step).await {
    Ok(Ok(v)) => Ok(v),
    Ok(Err(e)) => Err(format!("{what}: {e}")),
    Err(_) => Err(format!("{what}: no answer in {secs} s")),
  }
}

fn addr() -> Result<UsbmuxdAddr> {
  UsbmuxdAddr::from_env_var().map_err(|e| format!("USBMUXD_SOCKET_ADDRESS: {e}"))
}

/// Whether phones can be reached from this machine at all: macOS always has
/// usbmuxd; elsewhere it is a package, often running only while a phone is
/// plugged in.
pub fn available() -> bool {
  cfg!(target_os = "macos")
    || std::env::var_os("USBMUXD_SOCKET_ADDRESS").is_some()
    || Path::new(UsbmuxdAddr::SOCKET_FILE).exists()
}

#[derive(Default)]
pub struct Usb;

impl Usb {
  /// The phones on USB; a phone also seen over Wi-Fi is listed twice by
  /// usbmuxd.
  async fn providers(&self) -> Result<Vec<UsbmuxdProvider>> {
    let addr = addr()?;
    let mut mux = limit("usbmuxd", 5, addr.connect(1)).await?;
    let devices = limit("usbmuxd", 5, mux.get_devices()).await?;
    let usb = devices
      .into_iter()
      .filter(|d| d.connection_type == Connection::Usb);
    Ok(usb.map(|d| d.to_provider(addr.clone(), LABEL)).collect())
  }

  async fn provider(&self, udid: &str) -> Result<UsbmuxdProvider> {
    let all = self.providers().await?;
    let found = all.into_iter().find(|p| p.udid == udid);
    found.ok_or_else(|| "the phone was unplugged".into())
  }

  /// Installs Apple's developer image from an unpacked `Restore` directory,
  /// when there is none. Apple's server signs it for this phone, so this
  /// takes the network. The version installed.
  pub async fn install_image(&self, udid: &str, restore: &Path) -> Result<String> {
    let mut tunnel = Tunnel::open(&self.provider(udid).await?).await?;
    if let Some(v) = tunnel.image().await? {
      return Ok(v);
    }
    let assets = Cryptex1Assets::load(restore)
      .await
      .map_err(|e| format!("{}: {e}", restore.display()))?;
    let installing = install_ddi(&mut tunnel.adapter, &mut tunnel.rsd, &assets);
    Ok(limit("developer image", 300, installing).await?.version)
  }

  /// Makes the Developer Mode switch show in the phone's Settings. It does
  /// not turn it on.
  pub async fn show_developer_mode(&self, udid: &str) -> Result<()> {
    let provider = self.provider(udid).await?;
    let mut amfi = limit("developer mode", 5, AmfiClient::connect(&provider)).await?;
    limit(
      "developer mode",
      5,
      amfi.reveal_developer_mode_option_in_ui(),
    )
    .await
  }
}

/// The developer image Xcode keeps on this Mac, if it does.
pub fn xcode_image() -> Option<PathBuf> {
  let dir = Path::new("/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore");
  dir
    .join("BuildManifest.plist")
    .is_file()
    .then(|| dir.into())
}

/// A lockdown session, which only a paired computer gets.
async fn lockdown(provider: &UsbmuxdProvider) -> Result<LockdownClient> {
  let pairing = limit("pairing record", 5, provider.get_pairing_file()).await?;
  let mut client = limit("lockdown", 5, LockdownClient::connect(provider)).await?;
  limit("pairing", 5, client.start_session(&pairing)).await?;
  Ok(client)
}

/// A value lockdown gives, as text.
async fn value(client: &mut LockdownClient, key: &str) -> Result<String> {
  let v = limit(key, 5, client.get_value(Some(key), None)).await?;
  Ok(v.as_string().unwrap_or("?").to_owned())
}

async fn locked(provider: &UsbmuxdProvider) -> Result<bool> {
  let mut client = lockdown(provider).await?;
  let v = limit(
    "lock state",
    5,
    client.get_value(Some("PasswordProtected"), None),
  )
  .await?;
  v.as_boolean()
    .ok_or_else(|| "the phone does not say whether it is locked".into())
}

fn good(what: &'static str, said: impl Into<String>) -> Check {
  Check {
    what,
    good: true,
    said: said.into(),
    fix: None,
  }
}

fn missing(what: &'static str, said: impl Into<String>, fix: impl Into<String>) -> Check {
  Check {
    what,
    good: false,
    said: said.into(),
    fix: Some(fix.into()),
  }
}

/// `27` of `27.2.1`.
fn major(version: &str) -> Option<u32> {
  version.split('.').next()?.parse().ok()
}

/// Each step, until one the rest depends on is missing.
async fn checks(usb: &Usb, udid: &str) -> Vec<Check> {
  let mut out = Vec::new();
  let provider = match usb.provider(udid).await {
    Ok(p) => p,
    Err(e) => {
      out.push(missing(
        "USB",
        e,
        "plug the phone in with a cable that carries data",
      ));
      return out;
    }
  };
  let mut client = match lockdown(&provider).await {
    Ok(c) => c,
    Err(e) => {
      out.push(missing(
        "Pairing",
        format!("this computer is not paired with the phone ({e})"),
        "unlock the phone, unplug it and plug it in again, tap Trust and enter the passcode on it",
      ));
      return out;
    }
  };
  out.push(good("Pairing", "paired"));
  let class = value(&mut client, "DeviceClass").await;
  let version = value(&mut client, "ProductVersion").await;
  match (class, version) {
    (Ok(class), Ok(version)) => {
      if class != "iPhone" {
        out.push(missing(
          "Device",
          format!("{class}, not an iPhone"),
          "use an iPhone",
        ));
        return out;
      }
      if major(&version).is_none_or(|m| m < MIN_IOS) {
        out.push(missing(
          "iOS",
          format!("iOS {version}; {MIN_IOS} or later is needed"),
          "update it in Settings, General, Software Update",
        ));
        return out;
      }
      out.push(good("iOS", version));
    }
    (Err(e), _) | (_, Err(e)) => {
      out.push(missing(
        "iOS",
        e,
        "unplug the phone, plug it in and try again",
      ));
      return out;
    }
  }
  let mode = async {
    let mut amfi = limit("developer mode", 5, AmfiClient::connect(&provider)).await?;
    limit("developer mode", 5, amfi.get_developer_mode_status()).await
  };
  match mode.await {
    Ok(true) => out.push(good("Developer Mode", "on")),
    r => {
      out.push(missing(
        "Developer Mode",
        r.err().unwrap_or_else(|| "off".into()),
        "run `stitch phone developer-mode`, then on the phone turn it on in Settings, Privacy & \
         Security, Developer Mode; the phone restarts and asks once more",
      ));
      return out;
    }
  }
  let image = async { Tunnel::open(&provider).await?.image().await };
  match image.await {
    Ok(Some(v)) => out.push(good("Developer image", format!("installed ({v})"))),
    Ok(None) => out.push(missing(
      "Developer image",
      "not installed",
      "unlock the phone and run `stitch phone image`",
    )),
    Err(e) => out.push(missing(
      "Developer image",
      e,
      "unlock the phone and try again; if it stays, restart the phone",
    )),
  }
  match locked(&provider).await {
    Ok(false) => out.push(good("Unlocked", "yes")),
    Ok(true) => out.push(missing("Unlocked", "it is locked", "unlock the phone")),
    Err(e) => out.push(missing("Unlocked", e, "unlock the phone")),
  }
  out
}

pub(crate) struct Tunnel {
  pub adapter: AdapterHandle,
  pub rsd: RsdHandshake,
}

impl Tunnel {
  async fn open(provider: &UsbmuxdProvider) -> Result<Self> {
    let proxy = limit("tunnel", 10, CoreDeviceProxy::connect(provider)).await?;
    let port = proxy.tunnel_info().server_rsd_port;
    let mut adapter = proxy
      .create_software_tunnel()
      .map_err(|e| format!("tunnel: {e}"))?
      .to_async_handle();
    let stream = limit("tunnel", 10, adapter.connect(port)).await?;
    let rsd = limit("tunnel services", 10, RsdHandshake::new(stream)).await?;
    Ok(Self { adapter, rsd })
  }

  async fn image(&mut self) -> Result<Option<String>> {
    let client: CryptexdClient<Io> = connect(self, "developer image").await?;
    let installed = limit("developer image", 10, client.copy_installed()).await?;
    let image = installed.into_iter().find(|c| c.identifier == IMAGE);
    Ok(image.map(|c| c.version))
  }
}

/// Whether the phone takes `input` only while its display stream is open.
/// Touches land without it (measured, design §2.37). Keys and buttons go
/// through another service, only known to work with it.
fn needs_stream(input: &Input) -> bool {
  matches!(input, Input::Text(_) | Input::Key(_) | Input::Button(_))
}

type Io = Box<dyn ReadWrite>;

struct Wire {
  provider: UsbmuxdProvider,
  tunnel: Tunnel,
  screen: Option<ScreenCaptureServiceClient<Io>>,
  touch: Option<UniversalHidServiceClient<Io>>,
  keys: Option<IndigoHidClient<Io>>,
  apps: Option<AppServiceClient<Io>>,
  stream: Option<Stream>,
}

impl Backend for Usb {
  fn list(&self) -> Fut<'_, Result<Vec<Found>>> {
    Box::pin(async {
      let all = self.providers().await?;
      Ok(all.into_iter().map(|p| Found { udid: p.udid }).collect())
    })
  }

  fn check<'a>(&'a self, udid: &'a str) -> Fut<'a, Vec<Check>> {
    Box::pin(checks(self, udid))
  }

  fn open<'a>(&'a self, udid: &'a str, stream_left: bool) -> Fut<'a, Result<Box<dyn Link>>> {
    Box::pin(async move {
      let provider = self.provider(udid).await?;
      let mut tunnel = Tunnel::open(&provider).await?;
      // Not there without the developer image.
      let screen = connect(&mut tunnel, "screenshots").await?;
      if stream_left {
        stream::stop_left(&mut tunnel).await?;
      }
      Ok(Box::new(Wire {
        provider,
        tunnel,
        screen: Some(screen),
        touch: None,
        keys: None,
        apps: None,
        stream: None,
      }) as Box<dyn Link>)
    })
  }
}

/// Connects to one of the tunnel's services: what idevice's `connect_rsd`
/// does, as a future that may move between threads.
pub(crate) fn connect<'a, T: RsdService + Send>(
  tunnel: &'a mut Tunnel,
  what: &'a str,
) -> Fut<'a, Result<T>> {
  Box::pin(async move {
    let name = T::rsd_service_name();
    let service = tunnel.rsd.services.get(name.as_ref());
    let port = service
      .ok_or_else(|| format!("{what}: the phone has no {name}"))?
      .port;
    let stream = limit(what, 10, tunnel.adapter.connect_to_service_port(port)).await?;
    limit(what, 10, T::from_stream(stream)).await
  })
}

/// Hands out a client, connected on first use.
macro_rules! client {
  ($self:ident . $field:ident, $what:literal) => {{
    if $self.$field.is_none() {
      $self.$field = Some(connect(&mut $self.tunnel, $what).await?);
    }
    $self.$field.as_mut().expect("just connected")
  }};
}

impl Wire {
  /// Returns once the phone has what was sent before: input gets no reply,
  /// this does, and a tunnel keeps its order.
  async fn arrived(&mut self) -> Result<()> {
    let touch = client!(self.touch, "touches");
    limit("touches", 5, touch.list_connected_services()).await?;
    Ok(())
  }

  async fn finger(&mut self, down: bool, p: Point) -> Result<()> {
    let touch = client!(self.touch, "touches");
    let raw = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let state = if down {
      TOUCHSCREEN_STATE_CONTACT
    } else {
      TOUCHSCREEN_STATE_RELEASE
    };
    let sending = touch.send_touchscreen(state, raw(p.x), raw(p.y), None);
    limit("touch", 5, sending).await
  }

  /// Down, along `path` with this long before each point after the first,
  /// and up; up also when that failed.
  async fn gesture(&mut self, path: &[Point], step: Duration) -> Result<()> {
    let mut at = path[0];
    let moved = async {
      for (i, p) in path.iter().enumerate() {
        if i > 0 {
          tokio::time::sleep(step).await;
        }
        at = *p;
        self.finger(true, *p).await?;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
      Ok(())
    }
    .await;
    let up = self.finger(false, at).await;
    moved.and(up)
  }

  async fn key(&mut self, usage: u64, shift: bool) -> Result<()> {
    let keys = self.keys.as_mut().ok_or("the key service is not open")?;
    let mut held = Vec::new();
    let pressed = async {
      for u in [shift.then_some(LEFT_SHIFT), Some(usage)]
        .into_iter()
        .flatten()
      {
        held.push(u);
        limit("key", 5, keys.send_keyboard(u, ButtonState::Down)).await?;
        tokio::time::sleep(Duration::from_millis(12)).await;
      }
      Ok(())
    }
    .await;
    // Up again also when that failed.
    let mut up = Ok(());
    for u in held.into_iter().rev() {
      up = up.and(limit("key", 5, keys.send_keyboard(u, ButtonState::Up)).await);
      tokio::time::sleep(Duration::from_millis(12)).await;
    }
    pressed.and(up)
  }
}

/// Points from one to the other, one every 16 ms.
fn line(from: Point, to: Point, ms: u64) -> Vec<Point> {
  let steps = (ms / 16).max(8);
  let at = |i: u64| {
    let t = i as f64 / steps as f64;
    Point {
      x: from.x + (to.x - from.x) * t,
      y: from.y + (to.y - from.y) * t,
    }
  };
  (0..=steps).map(at).collect()
}

impl Link for Wire {
  fn locked(&mut self) -> Fut<'_, Result<bool>> {
    Box::pin(locked(&self.provider))
  }

  fn screenshot(&mut self) -> Fut<'_, Result<Vec<u8>>> {
    Box::pin(async {
      let screen = client!(self.screen, "screenshots");
      let taking = screen.take_screenshot(None, ImageFormat::Png);
      limit("screenshot", 15, taking).await
    })
  }

  fn ready<'a>(&'a mut self, input: &'a Input) -> Fut<'a, Result<()>> {
    Box::pin(async move {
      match input {
        Input::Launch(_) => {
          client!(self.apps, "apps");
        }
        Input::Tap(_) | Input::LongPress(..) | Input::Swipe(..) => self.arrived().await?,
        Input::Text(_) | Input::Key(_) | Input::Button(_) => {
          if needs_stream(input) && self.stream.is_none() {
            self.stream = Some(stream::start(&mut self.tunnel).await?);
          }
          if self.keys.is_none() {
            client!(self.keys, "keys");
            self.arrived().await?;
            tokio::time::sleep(KEYS_SETTLE).await;
          }
        }
      }
      Ok(())
    })
  }

  fn send<'a>(&'a mut self, input: &'a Input) -> Fut<'a, Result<()>> {
    Box::pin(async move {
      match input {
        Input::Tap(p) => self.gesture(&[*p], Duration::ZERO).await?,
        Input::LongPress(p, ms) => {
          // Said again while held: some apps take a single contact for a tap.
          let path = vec![*p; (*ms / 100).max(1) as usize + 1];
          self.gesture(&path, Duration::from_millis(100)).await?;
        }
        Input::Swipe(from, to, ms) => {
          let path = line(*from, *to, *ms);
          self.gesture(&path, Duration::from_millis(16)).await?;
        }
        Input::Text(text) => {
          for c in text.chars() {
            let (usage, shift) = key_of(c).ok_or_else(|| format!("no key types {c:?}"))?;
            self.key(usage, shift).await?;
          }
        }
        Input::Key(k) => self.key(k.usage(), false).await?,
        Input::Button(b) => {
          let keys = self.keys.as_mut().ok_or("the key service is not open")?;
          let usage = b.usage();
          let down = keys.send_button(CONSUMER, usage, ButtonState::Down);
          let down = limit("button", 5, down).await;
          tokio::time::sleep(Duration::from_millis(80)).await;
          let up = keys.send_button(CONSUMER, usage, ButtonState::Up);
          down.and(limit("button", 5, up).await)?;
        }
        Input::Launch(bundle) => {
          let apps = client!(self.apps, "apps");
          let opening =
            apps.launch_application(bundle.as_str(), &[], false, false, None, None, None);
          limit("launch", 15, opening).await?;
          return Ok(());
        }
      }
      self.arrived().await
    })
  }

  fn apps(&mut self) -> Fut<'_, Result<Vec<App>>> {
    Box::pin(async {
      let apps = client!(self.apps, "apps");
      let listed = limit("apps", 15, apps.list_apps(false, true, false, false, true)).await?;
      let app = |a: idevice::core_device::AppListEntry| App {
        name: a.name,
        bundle: a.bundle_identifier,
      };
      Ok(listed.into_iter().map(app).collect())
    })
  }

  fn streaming(&self) -> bool {
    self.stream.is_some()
  }

  fn close(mut self: Box<Self>) -> Fut<'static, ()> {
    Box::pin(async move {
      if let Some(stream) = self.stream.take() {
        let _ = stream.stop().await;
      }
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn versions_are_read_by_their_first_number() {
    assert_eq!(major("27.2.1"), Some(27));
    assert_eq!(major("28"), Some(28));
    assert_eq!(major("?"), None);
  }

  #[test]
  fn a_swipe_starts_and_ends_where_it_says() {
    let (a, b) = (Point { x: 0.9, y: 0.5 }, Point { x: 0.1, y: 0.4 });
    let path = line(a, b, 300);
    assert_eq!(path[0], a);
    let end = path.last().unwrap();
    assert!((end.x - b.x).abs() < 1e-9 && (end.y - b.y).abs() < 1e-9);
    assert_eq!(path.len(), 19);
    assert!(path.windows(2).all(|w| w[1].x < w[0].x));
  }
}
