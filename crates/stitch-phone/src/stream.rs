//! The phone's display stream, held open for the input that needs it. Its
//! pictures are not used.
//!
//! `start` is adapted from idevice v0.1.68, `tools/src/coredevice_stream.rs`,
//! and the RTCP schedule in `receive` from Derrors/iphone-control,
//! `crates/ictl-device/src/media.rs`. Both are MIT: see NOTICE.md.

use std::time::{Duration, Instant};

use idevice::ReadWrite;
use idevice::core_device::{
  CallInfoBlob, DisplayServiceClient, RtpPacket, build_frame_ack, build_liveness, build_rctl,
  build_screen_audio_offer, build_screen_video_offer, build_start_audio_parameters,
  build_start_video_parameters, is_rtcp,
};
use idevice::tcp::handle::UdpSocketHandle;
use tokio::sync::oneshot;

use crate::usb::{Tunnel, connect, limit};
use crate::{Mark, Result};

/// What Device Hub sends; the device's own mask gives an invalid video
/// configuration (idevice's note).
const CLIENT_FEATURES: u64 = 140;
const PRIMARY_DISPLAY: i64 = 1;

type Client = DisplayServiceClient<Box<dyn ReadWrite>>;

pub(crate) struct Stream {
  client: Client,
  receive: tokio::task::JoinHandle<()>,
}

/// Stops the stream a lost session left: the phone does not by itself. It
/// stops every stream the phone has open, so only after one of ours.
pub(crate) async fn stop_left(tunnel: &mut Tunnel) -> Result<()> {
  let mut client: Client = connect(tunnel, "display stream").await?;
  limit("display stream", 10, client.stop_media_stream()).await?;
  Ok(())
}

/// Audio first (it sets the screen-sharing session up), then video in the
/// same session; returns once pictures come. When any of it fails, what did
/// start is stopped.
pub(crate) async fn start(tunnel: &mut Tunnel, streaming: Mark<'_>) -> Result<Stream> {
  let mut client: Client = connect(tunnel, "display stream").await?;
  // Stopping ours stops every one: none is started beside another's.
  let status = limit(
    "display stream",
    10,
    client.get_media_stream_server_status(),
  )
  .await?;
  let sessions = status.as_dictionary().and_then(|d| d.get("sessions"));
  if sessions
    .and_then(|s| s.as_array())
    .is_none_or(|s| !s.is_empty())
  {
    return Err("another program is showing the phone's screen: ask the user to close it".into());
  }
  let audio = limit("display stream", 5, tunnel.adapter.bind_udp(0)).await?;
  let video = limit("display stream", 5, tunnel.adapter.bind_udp(0)).await?;
  let host = tunnel.adapter.host_ip().to_string();
  let phone = tunnel.adapter.peer_ip().to_string();

  // The values of an offer of Device Hub's that phones accept (idevice).
  let call = CallInfoBlob {
    call_id: 0,
    client_version: 1,
    device_type: "Mac17,7".into(),
    framework_version: "2205.3.1".into(),
    os_version: "25F71".into(),
    device_name: None,
    audio_device_uid: None,
  };
  let bad = |e: idevice::IdeviceError| format!("display stream: {e}");
  let session = uuid::Uuid::new_v4();
  let id = || uuid::Uuid::new_v4().to_string().to_uppercase();
  let ssrc = uuid::Uuid::new_v4().as_u128() as u32;
  let audio_params = build_start_audio_parameters(
    &host,
    audio.local_port(),
    &phone,
    50000,
    build_screen_audio_offer(&id(), &call).map_err(bad)?,
    CLIENT_FEATURES,
    session,
  );
  let video_params = build_start_video_parameters(
    &host,
    video.local_port(),
    &phone,
    50001,
    build_screen_video_offer(&id(), &call, ssrc).map_err(bad)?,
    CLIENT_FEATURES,
    PRIMARY_DISPLAY,
    session,
  );
  streaming(true)?;
  let (first, came) = oneshot::channel();
  let started = async {
    limit(
      "display stream",
      10,
      client.start_media_stream(audio_params),
    )
    .await?;
    limit(
      "display stream",
      10,
      client.start_media_stream(video_params),
    )
    .await?;
    let receive = tokio::spawn(receive(audio, video, ssrc, first));
    match limit("display stream", 5, came).await {
      Ok(()) => Ok(receive),
      Err(e) => {
        receive.abort();
        Err(e)
      }
    }
  }
  .await;
  match started {
    Ok(receive) => Ok(Stream { client, receive }),
    Err(e) => {
      let stopped = limit("display stream", 5, client.stop_media_stream()).await;
      if stopped.is_ok() {
        streaming(false)?;
      }
      Err(e)
    }
  }
}

/// Reads both sockets until they close, dropping what comes, and answers as
/// Device Hub does: an acknowledgement per picture, an RCTL every 50 ms, a
/// receiver report every second. `first` is told of the first picture.
async fn receive(
  audio: UdpSocketHandle,
  video: UdpSocketHandle,
  ssrc: u32,
  first: oneshot::Sender<()>,
) {
  let begun = Instant::now();
  let mut first = Some(first);
  let mut port = 0;
  let mut pictures = 0u16;
  let (mut from, mut last) = (None, 0u16);
  let mut rctl = tokio::time::interval(Duration::from_millis(50));
  let mut report = tokio::time::interval(Duration::from_secs(1));
  loop {
    tokio::select! {
      got = audio.recv() => if got.is_err() { return },
      got = video.recv() => {
        let Ok(datagram) = got else { return };
        if is_rtcp(&datagram.data) {
          continue;
        }
        let Some(p) = RtpPacket::parse(&datagram.data) else { continue };
        port = datagram.source_port;
        from.get_or_insert(p.sequence_number);
        last = p.sequence_number;
        // The last packet of a picture.
        if p.marker {
          pictures = pictures.wrapping_add(1);
          if let Some(first) = first.take() {
            let _ = first.send(());
          }
          let _ = video.send_to(port, build_frame_ack(ssrc, p.timestamp)).await;
        }
      }
      _ = rctl.tick(), if port != 0 => {
        let clock = begun.elapsed().as_millis() as u16;
        let highest = last.wrapping_sub(from.unwrap_or(last));
        let _ = video.send_to(port, build_rctl(ssrc, clock, pictures, highest)).await;
      }
      _ = report.tick(), if port != 0 => {
        let _ = video.send_to(port, build_liveness(ssrc, "stitch", &[])).await;
      }
    }
  }
}

impl Stream {
  pub async fn stop(mut self) -> Result<()> {
    limit("display stream", 10, self.client.stop_media_stream()).await?;
    Ok(())
  }
}

impl Drop for Stream {
  fn drop(&mut self) {
    self.receive.abort();
  }
}
