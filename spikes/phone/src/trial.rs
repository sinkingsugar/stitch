//! The controlled run: Calculator's digit keys, each tap with a different
//! digit from the one before, so that the number shown at the end says which
//! landed. Stops at the first screen that is not Calculator's.

use std::time::{Duration, Instant};

use crate::{
  connect,
  device::{Result, Tunnel},
  input::{CoreDeviceHid, Input, Point},
  screen::{self, Screen},
  stream::{self, Care},
  unlocked,
};

/// What changes when a digit is entered, as fractions of the height: the
/// number, and the row that has the clear key. All the rest must stay as in
/// the reference, the top included, where notifications show.
const NUMBER: (f64, f64) = (0.24, 0.395);
const CHANGES: (f64, f64) = (0.24, 0.505);

/// Banners end above this.
const BANNER: f64 = 0.2;

const CLEAR: Point = Point { x: 0.382, y: 0.447 };

/// Calculator's digit keys, on a 1206x2622 screen.
fn key(digit: u8) -> Point {
  let column = [0.147, 0.382, 0.616];
  let (x, y) = match digit {
    0 => (column[1], 0.879),
    d => (
      column[usize::from((d - 1) % 3)],
      [0.771, 0.663, 0.556][usize::from((d - 1) / 3)],
    ),
  };
  Point { x, y }
}

#[derive(Clone, Copy, Debug)]
enum Way {
  /// All but the tap: what changes by itself.
  Nothing,
  Tap(Option<Care>),
}

/// The first taps without a stream come before any stream was opened.
const RUN: [(Way, u8); 13] = [
  (Way::Nothing, 0),
  (Way::Tap(None), 1),
  (Way::Tap(None), 2),
  (Way::Tap(Some(Care::Feedback)), 3),
  (Way::Tap(None), 4),
  (Way::Tap(Some(Care::Feedback)), 5),
  (Way::Tap(None), 6),
  (Way::Tap(Some(Care::Feedback)), 7),
  (Way::Tap(None), 8),
  (Way::Tap(Some(Care::NoFeedback)), 9),
  (Way::Tap(Some(Care::NoFeedback)), 1),
  (Way::Nothing, 0),
  (Way::Tap(Some(Care::Unread)), 2),
];

pub async fn run(reference: &str, out: &str) -> Result<()> {
  let reference = Screen::decode(&std::fs::read(reference)?)?;
  for (way, digit) in RUN {
    let (landed, after) = one(&reference, way, key(digit)).await?;
    println!(
      "{way:?} {digit}: {}",
      if landed { "CHANGED" } else { "no change" }
    );
    std::fs::write(out, after)?;
  }
  Ok(())
}

pub async fn clear(reference: &str, out: &str) -> Result<()> {
  let reference = Screen::decode(&std::fs::read(reference)?)?;
  let (_, after) = one(&reference, Way::Tap(Some(Care::Feedback)), CLEAR).await?;
  std::fs::write(out, after)?;
  Ok(())
}

async fn one(reference: &Screen, way: Way, at: Point) -> Result<(bool, Vec<u8>)> {
  unlocked().await?;
  // Looking goes through its own tunnel: the one the tap goes through has
  // the input service open and nothing else, but the stream under test.
  let mut eyes = connect().await?;
  let sessions = stream::sessions(&mut eyes).await?;
  if sessions != 0 {
    return Err(format!("{sessions} media sessions open before the trial").into());
  }
  let mut hands = connect().await?;
  let stream = match way {
    Way::Tap(Some(care)) => {
      let stream = stream::start(&mut hands, care).await?;
      if care == Care::Unread {
        tokio::time::sleep(Duration::from_millis(500)).await;
      } else if let Err(e) = stream.wait_video().await {
        stream.stop().await?;
        return Err(e);
      }
      Some(stream)
    }
    _ => None,
  };
  let done = async {
    let mut input = CoreDeviceHid::open(&mut hands).await?;
    let (looked, before, _) = look(reference, &mut eyes, "before").await?;
    if let Way::Tap(_) = way {
      println!(
        "  capture asked to tap: {} ms",
        looked.elapsed().as_millis()
      );
      input.tap(at).await?;
    }
    if stream.is_none() && stream::sessions(&mut eyes).await? != 0 {
      return Err("a media session appeared in a trial without one".into());
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (_, after, png) = look(reference, &mut eyes, "after").await?;
    let changed = screen::difference(&before, &after, |y| (NUMBER.0..NUMBER.1).contains(&y));
    Ok::<_, crate::device::Error>((changed > screen::SAME, png))
  }
  .await;
  // Also when that failed: the phone is not left streaming.
  if let Some(stream) = stream {
    stream.stop().await?;
  }
  done
}

/// A capture with nothing over the app. A notification banner, seen as a
/// change at the top alone, is waited out; any other change is an error.
async fn look(
  reference: &Screen,
  eyes: &mut Tunnel,
  when: &str,
) -> Result<(Instant, Screen, Vec<u8>)> {
  let mut tries = 0;
  loop {
    let asked = Instant::now();
    let png = eyes.screenshot().await?;
    let now = Screen::decode(&png)?;
    let Err(e) = same(reference, &now, when) else {
      return Ok((asked, now, png));
    };
    tries += 1;
    let below = |y| y >= BANNER && !(CHANGES.0..CHANGES.1).contains(&y);
    if tries == 8 || screen::difference(reference, &now, below) > screen::SAME {
      return Err(e);
    }
    println!("  {when}: something at the top of the screen, waiting");
    tokio::time::sleep(Duration::from_secs(2)).await;
  }
}

fn same(reference: &Screen, now: &Screen, when: &str) -> Result<()> {
  let outside = |y| y >= screen::STATUS_BAR && !(CHANGES.0..CHANGES.1).contains(&y);
  let off = screen::difference(reference, now, outside);
  if off <= screen::SAME {
    return Ok(());
  }
  // Where, not what: it may be private.
  let bands: Vec<String> = (0..50)
    .map(|i| (f64::from(i) / 50.0, f64::from(i + 1) / 50.0))
    .map(|(a, b)| {
      let rows = |y| outside(y) && (a..b).contains(&y);
      (a, screen::difference(reference, now, rows))
    })
    .filter(|(_, off)| *off > screen::SAME)
    .map(|(a, off)| format!("{a:.2}:{:.0}%", off * 100.0))
    .collect();
  let (off, bands) = (off * 100.0, bands.join(" "));
  Err(format!("{when}: {off:.1}% of the screen is not as expected, by height {bands}").into())
}
