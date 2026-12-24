//! Input delivery, apart from everything else: what asks for a tap does not
//! know how the touch gets there, so another backend can take its place.

use idevice::{ReadWrite, RsdService, core_device::UniversalHidServiceClient};

use crate::device::{Result, Tunnel, limit};

/// A point as fractions (0 to 1) of the screen, from its top left.
#[derive(Clone, Copy, Debug)]
pub struct Point {
  pub x: f64,
  pub y: f64,
}

pub trait Input {
  /// `Ok` says the touch was sent, not that it landed: only a capture
  /// taken after it tells.
  async fn tap(&mut self, at: Point) -> Result<()>;
}

/// The touchscreen CoreDevice adds to the phone (iOS 27).
pub struct CoreDeviceHid {
  client: UniversalHidServiceClient<Box<dyn ReadWrite>>,
}

impl CoreDeviceHid {
  pub async fn open(tunnel: &mut Tunnel) -> Result<Self> {
    let mut client: UniversalHidServiceClient<Box<dyn ReadWrite>> = limit(
      "hid service",
      10,
      UniversalHidServiceClient::connect_rsd(&mut tunnel.adapter, &mut tunnel.rsd),
    )
    .await?;
    // Reports get no reply; this does, so the service is known to be up.
    limit("hid surfaces", 5, client.list_connected_services()).await?;
    Ok(Self { client })
  }
}

impl Input for CoreDeviceHid {
  async fn tap(&mut self, at: Point) -> Result<()> {
    let raw = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
    limit("tap", 5, self.client.tap(raw(at.x), raw(at.y))).await?;
    // One ordered connection: an answer here means the reports arrived.
    limit("tap arrival", 5, self.client.list_connected_services()).await?;
    Ok(())
  }
}
