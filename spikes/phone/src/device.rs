//! The device: usbmuxd, what state it is in, the tunnel, and the services
//! that need no display stream (screenshot, launch).

use std::{path::Path, time::Duration};

use idevice::{
  IdeviceService, ReadWrite, RsdService,
  amfi::AmfiClient,
  core_device::{AppServiceClient, ImageFormat, ScreenCaptureServiceClient},
  core_device_proxy::CoreDeviceProxy,
  cryptexd::{Cryptex1Assets, CryptexdClient, install_ddi, installed_ddi},
  lockdown::LockdownClient,
  provider::{IdeviceProvider, UsbmuxdProvider},
  rsd::RsdHandshake,
  tcp::handle::AdapterHandle,
  usbmuxd::{Connection, UsbmuxdAddr},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// Every step has a limit: a stalled link gives an error, never a hang.
pub async fn limit<T, E: Into<Error>>(
  what: &str,
  secs: u64,
  step: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
  match tokio::time::timeout(Duration::from_secs(secs), step).await {
    Ok(Ok(v)) => Ok(v),
    Ok(Err(e)) => Err(format!("{what}: {}", e.into()).into()),
    Err(_) => Err(format!("{what}: no answer in {secs} s").into()),
  }
}

/// The one USB device (Wi-Fi entries are skipped), through the usbmuxd at
/// `addr`. The UDID is never printed.
pub async fn usb_provider(addr: UsbmuxdAddr) -> Result<UsbmuxdProvider> {
  let mut mux = limit("usbmuxd", 5, addr.connect(1)).await?;
  let devices = limit("list devices", 5, mux.get_devices()).await?;
  let mut usb = devices
    .into_iter()
    .filter(|d| d.connection_type == Connection::Usb);
  let device = usb.next().ok_or("no device on USB")?;
  if usb.next().is_some() {
    return Err("more than one device on USB: unplug the others".into());
  }
  Ok(device.to_provider(addr, "phone-spike"))
}

/// Prints every device usbmuxd lists, by position and transport only.
pub async fn list(addr: UsbmuxdAddr) -> Result<()> {
  let mut mux = limit("usbmuxd", 5, addr.connect(1)).await?;
  let devices = limit("list devices", 5, mux.get_devices()).await?;
  for (i, d) in devices.iter().enumerate() {
    let transport = match &d.connection_type {
      Connection::Usb => "usb",
      Connection::Network(_) => "network",
      Connection::Unknown(_) => "unknown",
    };
    println!("device {i}: {transport}");
  }
  Ok(())
}

pub struct State {
  pub version: String,
  pub locked: bool,
}

/// An authenticated lockdown session is itself the proof of pairing.
pub async fn state(provider: &UsbmuxdProvider) -> Result<State> {
  let pairing = limit("pairing record", 5, provider.get_pairing_file()).await?;
  let mut lockdown = limit("lockdown", 5, LockdownClient::connect(provider)).await?;
  limit("lockdown session", 5, lockdown.start_session(&pairing)).await?;
  let version = limit(
    "version",
    5,
    lockdown.get_value(Some("ProductVersion"), None),
  )
  .await?;
  let locked = limit(
    "lock state",
    5,
    lockdown.get_value(Some("PasswordProtected"), None),
  )
  .await?;
  Ok(State {
    version: version.as_string().unwrap_or("?").to_owned(),
    locked: locked.as_boolean().ok_or("lock state is not a boolean")?,
  })
}

pub async fn developer_mode(provider: &UsbmuxdProvider) -> Result<bool> {
  let mut amfi = limit("amfi", 5, AmfiClient::connect(provider)).await?;
  limit("developer mode", 5, amfi.get_developer_mode_status()).await
}

/// The CoreDevice tunnel, its TCP/IP stack in this process: no root, no
/// network interface, nothing shared with Xcode's own tunnel.
pub struct Tunnel {
  pub adapter: AdapterHandle,
  pub rsd: RsdHandshake,
}

impl Tunnel {
  pub async fn open(provider: &UsbmuxdProvider) -> Result<Self> {
    let proxy = limit("CoreDeviceProxy", 10, CoreDeviceProxy::connect(provider)).await?;
    let port = proxy.tunnel_info().server_rsd_port;
    let mut adapter = proxy.create_software_tunnel()?.to_async_handle();
    let stream = limit("RSD connect", 10, adapter.connect(port)).await?;
    let rsd = limit("RSD handshake", 10, RsdHandshake::new(stream)).await?;
    Ok(Self { adapter, rsd })
  }

  /// The version of the installed developer image, if there is one.
  pub async fn image(&mut self) -> Result<Option<String>> {
    let found = limit(
      "cryptexd",
      10,
      installed_ddi(&mut self.adapter, &mut self.rsd),
    )
    .await?;
    Ok(found.map(|c| c.version))
  }

  /// What installing would need, short of doing it: the files parse, and
  /// the phone gives its identifiers. The nonce is neither read nor rolled.
  pub async fn check_install(&mut self, restore: &Path) -> Result<()> {
    let assets = Cryptex1Assets::load(restore).await?;
    println!("image files: ok, {} bytes", assets.image.len());
    let client: CryptexdClient<Box<dyn ReadWrite>> = limit(
      "cryptexd",
      10,
      CryptexdClient::connect_rsd(&mut self.adapter, &mut self.rsd),
    )
    .await?;
    let ids = limit("identifiers", 10, client.read_personalization_identifiers()).await?;
    println!("personalization identifiers: {} read, not shown", ids.len());
    Ok(())
  }

  /// Installs the image only when there is none. Apple's TSS signs it for
  /// this phone, so this needs the network.
  pub async fn install(&mut self, restore: &Path) -> Result<()> {
    if let Some(v) = self.image().await? {
      println!("developer image already installed ({v}): nothing done");
      return Ok(());
    }
    let assets = Cryptex1Assets::load(restore).await?;
    let done = limit(
      "install the image",
      300,
      install_ddi(&mut self.adapter, &mut self.rsd, &assets),
    )
    .await?;
    println!("developer image installed ({})", done.version);
    Ok(())
  }

  pub async fn screenshot(&mut self) -> Result<Vec<u8>> {
    let mut client: ScreenCaptureServiceClient<Box<dyn ReadWrite>> = limit(
      "screencaptureservice",
      10,
      ScreenCaptureServiceClient::connect_rsd(&mut self.adapter, &mut self.rsd),
    )
    .await?;
    limit(
      "screenshot",
      15,
      client.take_screenshot(None, ImageFormat::Png),
    )
    .await
  }

  pub async fn launch(&mut self, bundle: &str) -> Result<()> {
    let mut apps: AppServiceClient<Box<dyn ReadWrite>> = limit(
      "appservice",
      10,
      AppServiceClient::connect_rsd(&mut self.adapter, &mut self.rsd),
    )
    .await?;
    limit(
      "launch",
      15,
      apps.launch_application(bundle, &[], false, false, None, None, None),
    )
    .await?;
    Ok(())
  }
}
