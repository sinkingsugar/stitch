//! `read_video`'s backend on Apple platforms (macOS, iOS, visionOS):
//! AVFoundation reads the video, so the app and a Mac need nothing
//! installed. Its metadata from the asset and its tracks, frames from an
//! `AVAssetImageGenerator` at the very times asked (no tolerance), scaled
//! to the same 640 px and written as JPEG by ImageIO, and the span's sound
//! from an `AVAssetReader` decoding to 16 kHz mono 16-bit PCM, wrapped as
//! WAV. What AVFoundation does not open (WebM, MKV; a codec this device
//! has no decoder for) is said so.
//!
//! Unsafe throughout: the objc2 bindings mark every Objective-C call so.
#![allow(unsafe_code)]

use std::path::Path;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
  AVAsset, AVAssetImageGenerator, AVAssetImageGeneratorResult, AVAssetReader, AVAssetReaderStatus,
  AVAssetReaderTrackOutput, AVAssetTrack, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
  AVURLAsset, NSValueAVFoundationExtensions,
};
use objc2_core_foundation::{CFDictionary, CFMutableData, CFNumber, CFString, CGSize};
use objc2_core_graphics::CGImage;
use objc2_core_media::{CMTime, CMTimeRange, kCMTimeZero};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString, NSURL, NSValue};
use objc2_image_io::{CGImageDestination, kCGImageDestinationLossyCompressionQuality};

use super::{Probe, SOUND_RATE};

/// How long AVFoundation may take to answer one request (a track list, a
/// frame) before the call gives up.
const WAIT: Duration = Duration::from_secs(60);
/// Times as AVFoundation takes them: microseconds.
const TIMESCALE: i32 = 1_000_000;
/// The JPEG quality, about ffmpeg's `-q:v 4`.
const QUALITY: f64 = 0.8;
/// `kAudioFormatLinearPCM`, 'lpcm'.
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");

/// A value made on one of AVFoundation's queues, handed to the thread
/// waiting for it.
struct Sent<T>(T);
// SAFETY: the value is moved whole to the one thread that waits for it and
// is used there alone; AVFoundation's objects are safe to use from another
// thread than the one that made them.
unsafe impl<T> Send for Sent<T> {}

/// An opened video: its asset, its first video track and its first sound
/// track, and what they say of it.
pub(super) struct Source {
  asset: Retained<AVURLAsset>,
  sound: Option<Retained<AVAssetTrack>>,
  pub probe: Probe,
}

/// What keeps a video from being described, for its line: as it is.
pub(super) fn unavailable(e: String) -> String {
  e
}

fn error_text(error: Option<&NSError>) -> String {
  let Some(e) = error else {
    return "unknown error".into();
  };
  let mut s = e.localizedDescription().to_string();
  if let Some(why) = e.localizedFailureReason() {
    s = format!("{s}: {why}");
  }
  s
}

fn time(seconds: f64) -> CMTime {
  unsafe { CMTime::with_seconds(seconds, TIMESCALE) }
}

fn unsupported(why: &str) -> String {
  format!(
    "not a video this device reads ({why}): read_video on Apple platforms takes what \
     AVFoundation plays (MP4, MOV, M4V with H.264, HEVC and the like), not WebM or MKV, nor a \
     codec this device has no decoder for (VP9; AV1 without its hardware decoder)"
  )
}

/// An asset's tracks of a kind, loaded (AVFoundation's asynchronous way,
/// waited for: this runs on a blocking thread).
fn tracks(asset: &AVAsset, kind: &AVMediaType) -> Result<Vec<Retained<AVAssetTrack>>, String> {
  let (tx, rx) = mpsc::channel::<Result<Sent<Vec<Retained<AVAssetTrack>>>, String>>();
  let done: RcBlock<dyn Fn(*mut NSArray<AVAssetTrack>, *mut NSError)> = RcBlock::new(
    move |found: *mut NSArray<AVAssetTrack>, error: *mut NSError| {
      // SAFETY: AVFoundation hands valid objects, or null, for the call.
      let r = match unsafe { found.as_ref() } {
        Some(found) => Ok(Sent(found.to_vec())),
        None => Err(error_text(unsafe { error.as_ref() })),
      };
      let _ = tx.send(r);
    },
  );
  unsafe { asset.loadTracksWithMediaType_completionHandler(kind, &done) };
  match rx.recv_timeout(WAIT) {
    Ok(r) => r.map(|s| s.0),
    Err(_) => Err("AVFoundation did not load the video's tracks in time".into()),
  }
}

/// `AVURLAssetPreferPreciseDurationAndTimingKey`'s value.
const PRECISE_KEY: &str = "AVURLAssetPreferPreciseDurationAndTimingKey";
/// `AVURLAssetOverrideMIMETypeKey`'s value (iOS 17, macOS 14; older
/// systems ignore it).
const MIME_KEY: &str = "AVURLAssetOutOfBandMIMETypeKey";

/// The container a file's first bytes declare, as a MIME type for
/// AVFoundation, which otherwise goes by the file's extension (and a stored
/// attachment, a blob, has none); `None` when they do not say. WebM and
/// Matroska are refused here, AVFoundation reading neither.
fn container(path: &Path) -> Result<Option<&'static str>, String> {
  use std::io::Read;
  let mut head = [0u8; 512];
  let mut n = 0;
  if let Ok(mut f) = std::fs::File::open(path) {
    while n < head.len() {
      match f.read(&mut head[n..]) {
        Ok(0) | Err(_) => break,
        Ok(k) => n += k,
      }
    }
  }
  Ok(match &head[..n] {
    [
      _,
      _,
      _,
      _,
      b'f',
      b't',
      b'y',
      b'p',
      b'q',
      b't',
      b' ',
      b' ',
      ..,
    ] => Some("video/quicktime"),
    [_, _, _, _, b'f', b't', b'y', b'p', b'3', b'g', ..] => Some("video/3gpp"),
    [_, _, _, _, b'f', b't', b'y', b'p', ..] => Some("video/mp4"),
    // A QuickTime movie of before `ftyp`.
    [_, _, _, _, b'm', b'o', b'o', b'v', ..]
    | [_, _, _, _, b'w', b'i', b'd', b'e', ..]
    | [_, _, _, _, b'm', b'd', b'a', b't', ..] => Some("video/quicktime"),
    [0x1A, 0x45, 0xDF, 0xA3, ..] => return Err(unsupported("WebM or Matroska")),
    h if h.len() > 188 && h[0] == 0x47 && h[188] == 0x47 => Some("video/mp2t"),
    _ => None,
  })
}

/// The video at `path`, opened and described.
pub(super) fn open(path: &Path) -> Result<Source, String> {
  if !path.is_file() {
    return Err(format!("no video file at {}", path.display()));
  }
  autoreleasepool(|_| {
    let url = NSURL::from_file_path(path).ok_or("not a file path AVFoundation takes")?;
    // Precise timing: the frames asked for are at exact times. The keys by
    // their values, not AVFoundation's symbols: a symbol newer than the
    // device's system would keep the whole app from loading.
    let mut keys = vec![NSString::from_str(PRECISE_KEY)];
    let mut values: Vec<Retained<AnyObject>> = vec![NSNumber::new_bool(true).into()];
    if let Some(kind) = container(path)? {
      keys.push(NSString::from_str(MIME_KEY));
      values.push(NSString::from_str(kind).into());
    }
    let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let options = NSDictionary::<NSString, AnyObject>::from_retained_objects(&keys, &values);
    let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, Some(&options)) };
    let (video_kind, sound_kind) = unsafe {
      (
        AVMediaTypeVideo.ok_or("AVFoundation has no video media type")?,
        AVMediaTypeAudio.ok_or("AVFoundation has no audio media type")?,
      )
    };
    let video = tracks(&asset, video_kind)
      .map_err(|e| unsupported(&e))?
      .into_iter()
      .next()
      .ok_or_else(|| unsupported("no video track AVFoundation reads in it"))?;
    if !unsafe { video.isDecodable() } {
      return Err(unsupported("no decoder here for its video codec"));
    }
    let sound = tracks(&asset, sound_kind)
      .unwrap_or_default()
      .into_iter()
      .find(|t| unsafe { t.isDecodable() });
    let seconds = unsafe { asset.duration().seconds() };
    let natural = unsafe { video.naturalSize() };
    let t = unsafe { video.preferredTransform() };
    // Upright, as the frames are drawn (a phone's portrait video is
    // stored sideways with a rotation).
    let width = (t.a * natural.width + t.c * natural.height).abs().round() as u32;
    let height = (t.b * natural.width + t.d * natural.height).abs().round() as u32;
    Ok(Source {
      probe: Probe {
        seconds: if seconds.is_finite() { seconds } else { 0.0 },
        width,
        height,
        sound: sound.is_some(),
      },
      asset,
      sound,
    })
  })
}

/// A frame as JPEG, by ImageIO.
fn jpeg(image: &CGImage) -> Result<Vec<u8>, String> {
  let data = CFMutableData::new(None, 0).ok_or("no memory for a JPEG")?;
  let kind = CFString::from_static_str("public.jpeg");
  let dest = unsafe { CGImageDestination::with_data(&data, &kind, 1, None) }
    .ok_or("ImageIO has no JPEG writer")?;
  let quality = CFNumber::new_f64(QUALITY);
  let key = unsafe { kCGImageDestinationLossyCompressionQuality };
  let props = CFDictionary::<CFString, CFNumber>::from_slices(&[key], &[&quality]);
  unsafe { dest.add_image(image, Some(props.as_opaque())) };
  match unsafe { dest.finalize() } {
    true => Ok(data.to_vec()),
    false => Err("ImageIO could not write the frame as JPEG".into()),
  }
}

impl Source {
  /// The frames at `times` exactly, scaled to fit `size` (width, height), JPEG, each
  /// with its time; those AVFoundation could not make left out.
  pub(super) fn frames(
    &self,
    _start: f64,
    _span: f64,
    _fps: f64,
    times: &[f64],
    (width, height): (u32, u32),
    _dir: &Path,
  ) -> Result<Vec<(f64, Vec<u8>)>, String> {
    autoreleasepool(|_| {
      let generator = unsafe { AVAssetImageGenerator::assetImageGeneratorWithAsset(&self.asset) };
      unsafe {
        generator.setAppliesPreferredTrackTransform(true);
        generator.setMaximumSize(CGSize::new(width as f64, height as f64));
        generator.setRequestedTimeToleranceBefore(kCMTimeZero);
        generator.setRequestedTimeToleranceAfter(kCMTimeZero);
      }
      let values: Vec<Retained<NSValue>> = times
        .iter()
        .map(|t| unsafe { NSValue::valueWithCMTime(time(*t)) })
        .collect();
      let requested = NSArray::from_retained_slice(&values);
      let (tx, rx) = mpsc::channel::<(f64, Result<Vec<u8>, String>)>();
      type Handler =
        dyn Fn(CMTime, *mut CGImage, CMTime, AVAssetImageGeneratorResult, *mut NSError);
      let done: RcBlock<Handler> = RcBlock::new(
        move |asked: CMTime,
              image: *mut CGImage,
              _actual: CMTime,
              result: AVAssetImageGeneratorResult,
              error: *mut NSError| {
          let at = unsafe { asked.seconds() };
          // SAFETY: the image and error are valid for the call, or null;
          // the image is encoded before the handler returns.
          let made = match unsafe { image.as_ref() } {
            Some(image) if result == AVAssetImageGeneratorResult::Succeeded => jpeg(image),
            _ => Err(error_text(unsafe { error.as_ref() })),
          };
          let _ = tx.send((at, made));
        },
      );
      unsafe {
        generator.generateCGImagesAsynchronouslyForTimes_completionHandler(
          &requested,
          RcBlock::as_ptr(&done),
        )
      };
      let mut made: Vec<Option<Vec<u8>>> = vec![None; times.len()];
      let mut failed = None;
      for _ in 0..times.len() {
        let Ok((at, frame)) = rx.recv_timeout(WAIT) else {
          unsafe { generator.cancelAllCGImageGeneration() };
          failed.get_or_insert_with(|| "AVFoundation did not make a frame in time".to_string());
          break;
        };
        // Its slot by the time asked (answered in time order, one each).
        let i = times
          .iter()
          .enumerate()
          .min_by(|a, b| (a.1 - at).abs().total_cmp(&(b.1 - at).abs()))
          .map(|(i, _)| i)
          .unwrap_or(0);
        match frame {
          Ok(bytes) => made[i] = Some(bytes),
          Err(e) => {
            failed.get_or_insert(e);
          }
        }
      }
      let frames: Vec<(f64, Vec<u8>)> = times
        .iter()
        .zip(made)
        .filter_map(|(t, f)| f.map(|f| (*t, f)))
        .collect();
      match (frames.is_empty(), failed) {
        (true, Some(e)) => Err(format!("AVFoundation made no frames: {e}")),
        _ => Ok(frames),
      }
    })
  }

  /// The span's sound, 16 kHz mono 16-bit, as a WAV file at `wav`.
  pub(super) fn sound(&self, start: f64, span: f64, wav: &Path) -> Result<(), String> {
    let pcm = autoreleasepool(|_| self.pcm(start, span))?;
    std::fs::write(wav, super::wav(&pcm, SOUND_RATE, 1)).map_err(|e| e.to_string())
  }

  /// The span's sound as 16 kHz mono 16-bit little-endian samples, each
  /// buffer placed by its time (a gap is silence), cut to the span.
  fn pcm(&self, start: f64, span: f64) -> Result<Vec<u8>, String> {
    let track = self.sound.as_ref().ok_or("the video has no sound")?;
    let reader =
      unsafe { AVAssetReader::assetReaderWithAsset_error(&self.asset) }.map_err(|e| {
        format!(
          "AVFoundation cannot read its sound: {}",
          error_text(Some(&e))
        )
      })?;
    let rate = SOUND_RATE as f64;
    let settings: [(&str, Retained<NSNumber>); 7] = [
      ("AVFormatIDKey", NSNumber::new_u32(LINEAR_PCM)),
      ("AVSampleRateKey", NSNumber::new_f64(rate)),
      ("AVNumberOfChannelsKey", NSNumber::new_u32(1)),
      ("AVLinearPCMBitDepthKey", NSNumber::new_u32(16)),
      ("AVLinearPCMIsFloatKey", NSNumber::new_bool(false)),
      ("AVLinearPCMIsBigEndianKey", NSNumber::new_bool(false)),
      ("AVLinearPCMIsNonInterleaved", NSNumber::new_bool(false)),
    ];
    let keys: Vec<Retained<NSString>> = settings
      .iter()
      .map(|(k, _)| NSString::from_str(k))
      .collect();
    let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let values: Vec<&AnyObject> = settings.iter().map(|(_, v)| -> &AnyObject { v }).collect();
    let settings = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &values);
    let output = unsafe {
      AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
        track,
        Some(&settings),
      )
    };
    unsafe { output.setAlwaysCopiesSampleData(false) };
    if !unsafe { reader.canAddOutput(&output) } {
      return Err("AVFoundation cannot decode the video's sound to PCM".into());
    }
    unsafe {
      reader.addOutput(&output);
      reader.setTimeRange(CMTimeRange {
        start: time(start),
        duration: time(span),
      });
    }
    if !unsafe { reader.startReading() } {
      return Err(format!(
        "AVFoundation cannot read its sound: {}",
        error_text(unsafe { reader.error() }.as_deref())
      ));
    }
    let want = (span * rate).round() as usize * 2;
    let mut pcm: Vec<u8> = Vec::with_capacity(want);
    while pcm.len() < want {
      let Some(buffer) = (unsafe { output.copyNextSampleBuffer() }) else {
        break;
      };
      let Some(data) = (unsafe { buffer.data_buffer() }) else {
        continue;
      };
      let len = unsafe { data.data_length() };
      let mut bytes = vec![0u8; len];
      let Some(to) = NonNull::new(bytes.as_mut_ptr().cast()) else {
        continue;
      };
      if unsafe { data.copy_data_bytes(0, len, to) } != 0 {
        continue;
      }
      let at = unsafe { buffer.presentation_time_stamp().seconds() };
      // Where its first sample goes, in bytes from the span's start.
      let from = match at.is_finite() {
        true => ((at - start) * rate).round() as i64 * 2,
        false => pcm.len() as i64,
      };
      let (from, bytes) = match from < 0 {
        true => (0, &bytes[(from.unsigned_abs() as usize).min(len)..]),
        false => (from as usize, &bytes[..]),
      };
      pcm.resize(from, 0);
      pcm.extend_from_slice(bytes);
    }
    if unsafe { reader.status() } == AVAssetReaderStatus::Failed {
      return Err(format!(
        "AVFoundation failed reading its sound: {}",
        error_text(unsafe { reader.error() }.as_deref())
      ));
    }
    if unsafe { reader.status() } == AVAssetReaderStatus::Reading {
      unsafe { reader.cancelReading() };
    }
    pcm.truncate(want);
    Ok(pcm)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The keys given by value are AVFoundation's.
  #[test]
  fn keys_are_avfoundations() {
    use objc2_av_foundation::{
      AVURLAssetOverrideMIMETypeKey, AVURLAssetPreferPreciseDurationAndTimingKey,
    };
    unsafe {
      assert_eq!(
        AVURLAssetPreferPreciseDurationAndTimingKey.to_string(),
        PRECISE_KEY
      );
      assert_eq!(AVURLAssetOverrideMIMETypeKey.to_string(), MIME_KEY);
    }
  }

  #[test]
  fn containers_by_their_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, bytes: &[u8]| {
      let p = dir.path().join(name);
      std::fs::write(&p, bytes).unwrap();
      p
    };
    let mp4 = file("a", b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2");
    assert_eq!(container(&mp4), Ok(Some("video/mp4")));
    let mov = file("b", b"\0\0\0\x14ftypqt  \0\0\x02\0qt  ");
    assert_eq!(container(&mov), Ok(Some("video/quicktime")));
    let webm = file("c", b"\x1A\x45\xDF\xA3\x9f\x42\x86\x81\x01webm");
    assert!(container(&webm).unwrap_err().contains("WebM or Matroska"));
    let text = file("d", b"not a video");
    assert_eq!(container(&text), Ok(None));
    // Refused before AVFoundation is asked, with what it takes.
    let e = open(&webm).err().unwrap();
    assert!(e.contains("not WebM or MKV"), "{e}");
  }
}
