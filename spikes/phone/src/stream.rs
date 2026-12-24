//! The CoreDevice display stream, held open while input is sent.
//!
//! `start` is adapted from idevice v0.1.68, `tools/src/coredevice_stream.rs`,
//! and the RTCP schedule in `receive` from Derrors/iphone-control,
//! `crates/ictl-device/src/media.rs`. Both are MIT: see NOTICE.md.

use std::{
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
  },
  time::{Duration, Instant},
};

use idevice::{
  ReadWrite, RsdService,
  core_device::{
    CallInfoBlob, DisplayServiceClient, RtpPacket, build_frame_ack, build_liveness, build_rctl,
    build_screen_audio_offer, build_screen_video_offer, build_start_audio_parameters,
    build_start_video_parameters, is_rtcp,
  },
  tcp::handle::UdpSocketHandle,
};

use crate::device::{Result, Tunnel, limit};

/// What Device Hub sends; the device's own mask gives an invalid video
/// configuration (idevice's note).
const CLIENT_FEATURES: u64 = 140;
const PRIMARY_DISPLAY: i64 = 1;

/// How the stream is looked after, to test what input really needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Care {
  /// Opened, its packets never read, nothing sent back.
  Unread,
  /// Packets read and dropped, no RTCP.
  NoFeedback,
  /// Packets read, RTCP sent as Device Hub does.
  Feedback,
}

#[derive(Default)]
pub struct Counters {
  pub packets: AtomicU64,
  pub bytes: AtomicU64,
  /// RTP marker bits: one ends each frame.
  pub frames: AtomicU64,
  /// Milliseconds from the start to the last packet.
  pub last_ms: AtomicU64,
}

pub struct Stream {
  client: DisplayServiceClient<Box<dyn ReadWrite>>,
  pub counters: Arc<Counters>,
  receive: Option<tokio::task::JoinHandle<()>>,
  /// Kept bound when nobody reads them.
  _unread: Option<(UdpSocketHandle, UdpSocketHandle)>,
}

pub async fn display_service(
  tunnel: &mut Tunnel,
) -> Result<DisplayServiceClient<Box<dyn ReadWrite>>> {
  limit(
    "displayservice",
    10,
    DisplayServiceClient::connect_rsd(&mut tunnel.adapter, &mut tunnel.rsd),
  )
  .await
}

/// How many media sessions the phone has open, whoever opened them.
pub async fn sessions(tunnel: &mut Tunnel) -> Result<usize> {
  let mut client = display_service(tunnel).await?;
  let status = limit("status", 10, client.get_media_stream_server_status()).await?;
  let sessions = status.as_dictionary().and_then(|d| d.get("sessions"));
  let sessions = sessions.and_then(|s| s.as_array());
  Ok(sessions.ok_or("no list of media sessions")?.len())
}

/// Audio first (it sets the screen-sharing session up), then video in the
/// same session. When either fails, what did start is stopped.
pub async fn start(tunnel: &mut Tunnel, care: Care) -> Result<Stream> {
  let mut client = display_service(tunnel).await?;
  let audio = limit("bind audio", 5, tunnel.adapter.bind_udp(0)).await?;
  let video = limit("bind video", 5, tunnel.adapter.bind_udp(0)).await?;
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
  let session = uuid::Uuid::new_v4();
  let id = || uuid::Uuid::new_v4().to_string().to_uppercase();
  let ssrc = uuid::Uuid::new_v4().as_u128() as u32;
  let audio_params = build_start_audio_parameters(
    &host,
    audio.local_port(),
    &phone,
    50000,
    build_screen_audio_offer(&id(), &call)?,
    CLIENT_FEATURES,
    session,
  );
  let video_params = build_start_video_parameters(
    &host,
    video.local_port(),
    &phone,
    50001,
    build_screen_video_offer(&id(), &call, ssrc)?,
    CLIENT_FEATURES,
    PRIMARY_DISPLAY,
    session,
  );
  let started = async {
    limit("start audio", 10, client.start_media_stream(audio_params)).await?;
    limit("start video", 10, client.start_media_stream(video_params)).await
  }
  .await;
  if let Err(e) = started {
    let _ = limit("stop", 5, client.stop_media_stream()).await;
    return Err(e);
  }

  let counters = Arc::new(Counters::default());
  let (receive, unread) = if care == Care::Unread {
    (None, Some((audio, video)))
  } else {
    let task = receive(audio, video, ssrc, care == Care::Feedback, counters.clone());
    (Some(tokio::spawn(task)), None)
  };
  Ok(Stream {
    client,
    counters,
    receive,
    _unread: unread,
  })
}

/// Reads both sockets until they close. With `feedback`: an acknowledgement
/// per frame, an RCTL every 50 ms, a receiver report every second.
async fn receive(
  audio: UdpSocketHandle,
  video: UdpSocketHandle,
  ssrc: u32,
  feedback: bool,
  n: Arc<Counters>,
) {
  let begun = Instant::now();
  let mut port = 0;
  let (mut first, mut last) = (None, 0u16);
  let mut rctl = tokio::time::interval(Duration::from_millis(50));
  let mut report = tokio::time::interval(Duration::from_secs(1));
  loop {
    tokio::select! {
        got = audio.recv() => if got.is_err() { return },
        got = video.recv() => {
            let Ok(datagram) = got else { return };
            if is_rtcp(&datagram.data) { continue }
            let Some(p) = RtpPacket::parse(&datagram.data) else { continue };
            port = datagram.source_port;
            first.get_or_insert(p.sequence_number);
            last = p.sequence_number;
            n.packets.fetch_add(1, Relaxed);
            n.bytes.fetch_add(datagram.data.len() as u64, Relaxed);
            n.last_ms.store(begun.elapsed().as_millis() as u64, Relaxed);
            if p.marker {
                n.frames.fetch_add(1, Relaxed);
                if feedback {
                    let _ = video.send_to(port, build_frame_ack(ssrc, p.timestamp)).await;
                }
            }
        }
        _ = rctl.tick(), if feedback && port != 0 => {
            let clock = begun.elapsed().as_millis() as u16;
            let highest = last.wrapping_sub(first.unwrap_or(last));
            let frames = n.frames.load(Relaxed) as u16;
            let _ = video.send_to(port, build_rctl(ssrc, clock, frames, highest)).await;
        }
        _ = report.tick(), if feedback && port != 0 => {
            let _ = video.send_to(port, build_liveness(ssrc, "phone-spike", &[])).await;
        }
    }
  }
}

impl Stream {
  /// Waits until video arrives, and says how long that took.
  pub async fn wait_video(&self) -> Result<Duration> {
    let begun = Instant::now();
    while self.counters.frames.load(Relaxed) == 0 {
      if begun.elapsed() > Duration::from_secs(5) {
        return Err("the stream started but no frame came in 5 s".into());
      }
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(begun.elapsed())
  }

  pub async fn stop(mut self) -> Result<()> {
    let stopped = limit("stop the stream", 10, self.client.stop_media_stream()).await;
    if let Some(task) = self.receive.take() {
      task.abort();
    }
    stopped.map(drop)
  }
}

impl Drop for Stream {
  fn drop(&mut self) {
    if let Some(task) = &self.receive {
      task.abort();
    }
  }
}
