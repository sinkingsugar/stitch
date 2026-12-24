//! Hardware spike: does an injected tap land on an iPhone (iOS 27 or later)
//! with nothing installed on it for the purpose? See README.md.

mod device;
mod input;
mod relay;
mod screen;
mod stream;
mod trial;

use std::{
  path::Path,
  sync::atomic::Ordering::Relaxed,
  time::{Duration, Instant},
};

use device::{Result, Tunnel, limit};
use idevice::usbmuxd::UsbmuxdAddr;
use input::{CoreDeviceHid, Input, Point};
use screen::Screen;
use stream::Care;

const USAGE: &str = "phone-spike <command>
  doctor                      transport, pairing, version, Developer Mode, lock, image
  check-image <Restore dir>   the image files parse, the phone gives its identifiers
  mount <Restore dir>         install the developer image, when there is none
  shot <out.png>              a screenshot
  launch <bundle id>          open an app
  tap <x> <y> <care> <expected.png> <out.png>
                              a tap at fractions of the screen, sent only while
                              the screen is as in expected.png; care is none (no
                              stream), unread, nofeedback or feedback
  trial <reference.png> <out.png>
                              the controlled run on Calculator's digit keys
  clear <reference.png> <out.png>
                              Calculator's clear key
  hold <care> <seconds>       keep the stream open and count what comes
  status                      whether the phone has a media stream open
  recover <cut|stall>         break the link with the stream open, then open it again";

#[tokio::main]
async fn main() -> Result<()> {
  // Deprecated for having no post-quantum key exchange, which the phone's
  // lockdown does not offer either.
  #[allow(deprecated)]
  let _ = rustls::crypto::ring::default_provider().install_default();
  let args: Vec<String> = std::env::args().skip(1).collect();
  let args: Vec<&str> = args.iter().map(String::as_str).collect();
  match args[..] {
    ["doctor"] => doctor().await,
    ["check-image", dir] => connect().await?.check_install(Path::new(dir)).await,
    ["mount", dir] => connect().await?.install(Path::new(dir)).await,
    ["shot", out] => shot(&mut connect().await?, out).await,
    ["launch", bundle] => {
      unlocked().await?;
      connect().await?.launch(bundle).await
    }
    ["tap", x, y, how, expected, out] => {
      let at = Point {
        x: x.parse()?,
        y: y.parse()?,
      };
      unlocked().await?;
      tap(at, care(how)?, expected, out).await
    }
    ["trial", reference, out] => trial::run(reference, out).await,
    ["clear", reference, out] => trial::clear(reference, out).await,
    ["hold", how, secs] => hold(care(how)?.ok_or("needs a stream")?, secs.parse()?).await,
    ["status"] => status(&mut connect().await?).await,
    ["recover", how @ ("cut" | "stall")] => recover(how == "stall").await,
    _ => Err(USAGE.into()),
  }
}

fn care(name: &str) -> Result<Option<Care>> {
  Ok(match name {
    "none" => None,
    "unread" => Some(Care::Unread),
    "nofeedback" => Some(Care::NoFeedback),
    "feedback" => Some(Care::Feedback),
    _ => return Err(USAGE.into()),
  })
}

async fn connect() -> Result<Tunnel> {
  let begun = Instant::now();
  let provider = device::usb_provider(UsbmuxdAddr::from_env_var()?).await?;
  let tunnel = Tunnel::open(&provider).await?;
  println!("tunnel: open in {} ms", begun.elapsed().as_millis());
  Ok(tunnel)
}

/// Nothing is sent to a locked phone.
async fn unlocked() -> Result<()> {
  let provider = device::usb_provider(UsbmuxdAddr::from_env_var()?).await?;
  if device::state(&provider).await?.locked {
    return Err("the phone is locked: unlock it and try again".into());
  }
  Ok(())
}

async fn doctor() -> Result<()> {
  let addr = UsbmuxdAddr::from_env_var()?;
  device::list(addr.clone()).await?;
  let provider = device::usb_provider(addr).await?;
  let state = device::state(&provider).await?;
  println!("paired: yes (authenticated session)");
  println!("iOS: {}", state.version);
  println!("locked: {}", state.locked);
  println!(
    "developer mode: {}",
    device::developer_mode(&provider).await?
  );
  let mut tunnel = connect().await?;
  match tunnel.image().await? {
    Some(v) => println!("developer image: installed ({v})"),
    None => println!("developer image: none"),
  }
  for service in [
    "com.apple.coredevice.screencaptureservice",
    "com.apple.coredevice.displayservice",
    "com.apple.coredevice.hid.universalhidservice",
    "com.apple.coredevice.appservice",
  ] {
    let there = tunnel.rsd.services.contains_key(service);
    println!("{service}: {}", if there { "yes" } else { "no" });
  }
  Ok(())
}

async fn shot(tunnel: &mut Tunnel, out: &str) -> Result<()> {
  let begun = Instant::now();
  let png = tunnel.screenshot().await?;
  println!(
    "screenshot: {} bytes in {} ms",
    png.len(),
    begun.elapsed().as_millis()
  );
  std::fs::write(out, png)?;
  Ok(())
}

async fn status(tunnel: &mut Tunnel) -> Result<()> {
  let mut client = stream::display_service(tunnel).await?;
  let status = limit("status", 10, client.get_media_stream_server_status()).await?;
  // Only its shape: the configuration names addresses and sessions.
  match status.as_dictionary() {
    Some(d) => {
      for (key, value) in d {
        let shown = match value {
          v if v.as_boolean().is_some() => format!("{:?}", v.as_boolean().unwrap()),
          v if v.as_array().is_some() => {
            format!("{} entries", v.as_array().unwrap().len())
          }
          v if v.as_dictionary().is_some() => {
            format!("{} fields", v.as_dictionary().unwrap().len())
          }
          _ => "(a value)".into(),
        };
        println!("media stream server: {key} = {shown}");
      }
    }
    None => println!("media stream server: not a dictionary"),
  }
  Ok(())
}

fn report(stream: &stream::Stream) {
  let n = &stream.counters;
  println!(
    "stream: {} packets, {} KB, {} frames, last packet at {} ms",
    n.packets.load(Relaxed),
    n.bytes.load(Relaxed) / 1024,
    n.frames.load(Relaxed),
    n.last_ms.load(Relaxed)
  );
}

/// `expected` is a capture that was looked at: the tap goes out only while
/// the screen is still that one, so not into an app the user just opened.
/// What the screen shows instead is not saved.
async fn tap(at: Point, care: Option<Care>, expected: &str, out: &str) -> Result<()> {
  let expected = Screen::decode(&std::fs::read(expected)?)?;
  let mut tunnel = connect().await?;
  let stream = match care {
    Some(care) => {
      let begun = Instant::now();
      let stream = stream::start(&mut tunnel, care).await?;
      println!("stream: started in {} ms", begun.elapsed().as_millis());
      if care == Care::Unread {
        tokio::time::sleep(Duration::from_millis(500)).await;
      } else if let Err(e) = stream.wait_video().await {
        stream.stop().await?;
        return Err(e);
      }
      Some(stream)
    }
    None => None,
  };
  let sent = async {
    let mut input = CoreDeviceHid::open(&mut tunnel).await?;
    let before = Screen::decode(&tunnel.screenshot().await?)?;
    let off = screen::difference(&expected, &before, screen::below_status_bar);
    if off > screen::SAME {
      return Err(
        format!(
          "nothing sent: {:.1}% of the screen is not as expected (is someone using the phone?)",
          off * 100.0
        )
        .into(),
      );
    }
    input.tap(at).await?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after = tunnel.screenshot().await?;
    let changed = screen::difference(&before, &Screen::decode(&after)?, screen::below_status_bar);
    Ok::<_, device::Error>((changed, after))
  }
  .await;
  if let Some(stream) = stream {
    report(&stream);
    // Also when the tap failed: the phone is not left streaming.
    stream.stop().await?;
    println!("stream: stopped");
  }
  let (changed, after) = sent?;
  std::fs::write(out, after)?;
  println!(
    "tap ({care:?}): sent; {:.2}% of the screen changed, {}",
    changed * 100.0,
    if changed > screen::SAME {
      "look at the capture"
    } else {
      "so it did not land"
    }
  );
  Ok(())
}

async fn hold(care: Care, secs: u64) -> Result<()> {
  let mut tunnel = connect().await?;
  let stream = stream::start(&mut tunnel, care).await?;
  for _ in 0..secs.div_ceil(10) {
    tokio::time::sleep(Duration::from_secs(10)).await;
    report(&stream);
  }
  stream.stop().await?;
  println!("stream: stopped");
  status(&mut tunnel).await
}

/// Breaks the link under an open stream, sees how that shows, then opens a
/// new tunnel and stream. Sends no input.
async fn recover(stall: bool) -> Result<()> {
  let relay = relay::Relay::start().await?;
  let provider = device::usb_provider(relay.usbmuxd()).await?;
  let mut tunnel = Tunnel::open(&provider).await?;
  let old = stream::start(&mut tunnel, Care::Feedback).await?;
  println!(
    "first frame after {} ms",
    old.wait_video().await?.as_millis()
  );

  let broken = Instant::now();
  if stall {
    relay.stall(true);
  } else {
    relay.cut();
  }
  let seen = loop {
    let mut client = match stream::display_service(&mut tunnel).await {
      Ok(client) => client,
      Err(e) => break e,
    };
    if let Err(e) = limit("status", 5, client.get_media_stream_server_status()).await {
      break e;
    }
  };
  println!("noticed after {} ms: {seen}", broken.elapsed().as_millis());
  drop(old);
  drop(tunnel);
  relay.cut();
  relay.stall(false);

  let again = Instant::now();
  let provider = device::usb_provider(relay.usbmuxd()).await?;
  let mut tunnel = Tunnel::open(&provider).await?;
  println!("before the new stream:");
  status(&mut tunnel).await?;
  let new = stream::start(&mut tunnel, Care::Feedback).await?;
  new.wait_video().await?;
  println!("recovered in {} ms", again.elapsed().as_millis());
  report(&new);
  new.stop().await?;
  status(&mut tunnel).await
}
