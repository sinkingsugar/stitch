//! `stitch phone`: whether the user's iPhone can be used from here (design
//! §2.37), what is missing, and the steps that are this computer's. It talks
//! to the phone itself, with no node running.

use std::path::PathBuf;

use clap::Subcommand;
use stitch_phone::usb::{self, Usb};
use stitch_phone::{Engine, MIN_IOS};

#[derive(Subcommand)]
pub enum PhoneCommand {
  /// What a phone on USB still needs before Stitch can use it, and how to
  /// put it right. Changes nothing.
  Doctor,
  /// The iPhones on USB.
  List,
  /// Make the Developer Mode switch show in the phone's Settings (it stays
  /// off until you turn it on there).
  DeveloperMode,
  /// Install Apple's developer image on the phone, signed for it by Apple's
  /// server (it is sent the phone's hardware identifiers).
  Image {
    /// An unpacked iOS developer image (its `Restore` directory). Without
    /// it, Xcode's, on a Mac that has it.
    #[arg(long)]
    from: Option<PathBuf>,
  },
}

type Result<T> = std::result::Result<T, String>;

const NO_IMAGE: &str = "There is no developer image here. It is Apple's, so Stitch neither \
  includes nor downloads it. Either:
- on a Mac, install Xcode 27 or later and open it once; or
- copy /Library/Developer/DeveloperDiskImages/iOS_DDI/Restore from such a Mac, and run
  `stitch phone image --from <that directory>`.";

/// What a phone found ready does not say.
const UNTRIED: &str = "
This is new. On a real iPhone, on a Mac: reading its state, screenshots, opening an app and
taps have worked, in an experiment before these tools were built. Not tried yet: the tools
end to end, swipes, long presses, typing, buttons, handing the phone over, replugging the
cable, installing the developer image, setting up a new phone, and Linux. Check what an
agent says it did.";

const NO_USBMUXD: &str = "usbmuxd, which talks to iPhones over USB, is not running here.
On Linux, install it (the package is `usbmuxd`), then plug the phone in: it starts by itself.";

/// Whether all is well.
pub async fn run(command: &PhoneCommand) -> Result<bool> {
  if !usb::available() {
    println!("{NO_USBMUXD}");
    return Ok(false);
  }
  let engine = Engine::new(std::sync::Arc::new(Usb), None);
  match command {
    PhoneCommand::Doctor => doctor(&engine, true).await,
    PhoneCommand::List => doctor(&engine, false).await,
    PhoneCommand::DeveloperMode => {
      Usb.show_developer_mode(&one().await?).await?;
      println!(
        "On the phone: Settings, Privacy & Security, Developer Mode. Turn it on; the phone \
         restarts, and asks once more when you unlock it."
      );
      Ok(true)
    }
    PhoneCommand::Image { from } => {
      let udid = one().await?;
      let Some(dir) = from.clone().or_else(usb::xcode_image) else {
        println!("{NO_IMAGE}");
        return Ok(false);
      };
      println!("installing the developer image from {}", dir.display());
      let version = Usb.install_image(&udid, &dir).await?;
      println!("installed ({version})");
      Ok(true)
    }
  }
}

/// The phone, when there is only one.
async fn one() -> Result<String> {
  let mut all = stitch_phone::Backend::list(&Usb).await?;
  match all.len() {
    0 => Err("no iPhone is on USB: plug it in and unlock it".into()),
    1 => Ok(all.remove(0).udid),
    n => Err(format!("{n} phones are on USB: leave only one plugged in")),
  }
}

async fn doctor(engine: &Engine, whole: bool) -> Result<bool> {
  let phones = engine.list().await?;
  if phones.is_empty() {
    println!(
      "No iPhone is on USB. Plug it in with a cable that carries data, unlock it, and tap Trust \
       if it asks. It needs iOS {MIN_IOS} or later."
    );
    return Ok(false);
  }
  let mut ready = true;
  for p in phones {
    let missing = p.checks.iter().find(|c| !c.good);
    ready &= missing.is_none();
    if !whole {
      let state = missing.map_or("ready".to_owned(), |c| format!("{}: {}", c.what, c.said));
      println!("{}  {state}", p.id);
      continue;
    }
    println!("{}", p.id);
    for c in &p.checks {
      println!(
        "  {} {}: {}",
        if c.good { "ok " } else { "-- " },
        c.what,
        c.said
      );
      if let Some(fix) = &c.fix {
        println!("      {fix}");
      }
    }
    if missing.is_none() {
      println!("  ready: ask an agent to use your iPhone");
      println!("{UNTRIED}");
    }
  }
  Ok(ready)
}
