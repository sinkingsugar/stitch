//! Memory with the real EmbeddingGemma 2 (set `STITCH_EMBED_MODEL`, and
//! `STITCH_EMBED_PROJECTOR` for images; without them the test passes
//! saying so): what was said comes back to a paraphrased question, an
//! unrelated question brings nothing, and an image is recalled by words.

use std::path::PathBuf;

use stitch_memory::{
  AMBIENT_CENTERED_DISTANCE, AMBIENT_READS, At, Encoder, Fact, Fold, IMAGE_CENTERED_DISTANCE,
  IMAGE_SEARCH_RAW_DISTANCE, ModelFiles, ambient_ceiling, handle, pack,
};

fn observe(place: &str, v: &[f32]) -> Fact {
  Fact::Observe {
    place: place.into(),
    embedding: pack(v),
    demand: 0.0,
    own: false,
    supersedes: false,
  }
}

const SAID: &[&str] = &[
  "We decided the lead sheet export renders chords above the lyrics, one page per song, as a PDF.",
  "The aeroponic misting pump runs fifteen seconds every fifteen minutes; the reservoir is changed weekly.",
  "Stitch syncs records between nodes over iroh, reconciling ID ranges by fingerprint.",
  "My sister's birthday dinner is at the Thai place on Via Roma, Saturday at eight.",
  "The invoice for the October consulting work went out on the third, net thirty days.",
  "To rotate the server's TLS certificate, run the renew script and restart nginx.",
];

#[test]
fn what_was_said_comes_back_to_a_question() {
  let Some(model) = std::env::var_os("STITCH_EMBED_MODEL").map(PathBuf::from) else {
    eprintln!("STITCH_EMBED_MODEL not set: skipped");
    return;
  };
  let projector = std::env::var_os("STITCH_EMBED_PROJECTOR").map(PathBuf::from);
  let enc = Encoder::new(
    ModelFiles {
      model,
      projector: projector.clone(),
    },
    true,
    true,
    8192,
  );
  let mut fold = Fold::new();
  for (i, text) in SAID.iter().enumerate() {
    let v = enc.document(text).unwrap();
    fold.apply(
      &At::new(format!("r{i:03}"), 0, 0),
      &observe(&format!("home:t#m{i}"), &v),
    );
  }
  let ask = |q: &str| {
    let cue = enc.query(q).unwrap();
    fold.recall(&cue, &|_| true)
  };
  for (q, want) in [
    ("how did we set up the chord sheet PDF export?", 0),
    ("how often does the mister spray the plants?", 1),
    ("when is the birthday dinner and where?", 3),
    ("how do I renew the HTTPS certificate?", 5),
  ] {
    let hits = ask(q);
    assert_eq!(
      hits.first().map(|h| h.handle),
      Some(handle(&format!("home:t#m{want}"))),
      "{q}: {hits:?}"
    );
  }
  let nothing = ask("what is the boiling point of tungsten?");
  assert!(nothing.is_empty(), "unrelated: {nothing:?}");

  // Short reactive chaff sits near the cone center in raw cosine, but
  // centered query -> doc distance must reject it on unrelated queries.
  for (i, chaff) in ["Send pls", "Send it now", "yeah go ahead let's wrap"]
    .iter()
    .enumerate()
  {
    let v = enc.document(chaff).unwrap();
    fold.apply(
      &At::new(format!("r01{i}"), 0, 0),
      &observe(&format!("home:chaff#m{i}"), &v),
    );
  }
  let chaff_cue = enc.query("KrisFlyer miles balance").unwrap();
  let chaff_hits = fold.recall(&chaff_cue, &|_| true);
  assert!(
    chaff_hits.is_empty(),
    "unrelated query must not recall short reactive chaff: {chaff_hits:?}"
  );

  // Unasked, the user's message (embedded as it will be stored) is the
  // cue, under the ceiling its novelty sets: a close match is volunteered,
  // an unrelated message volunteers nothing.
  let unasked = |text: &str| {
    let cue = enc.document(text).unwrap();
    let novelty = fold.peek("home:u#m1", &cue, 0.0).novelty;
    let (ceiling, _) = ambient_ceiling(novelty);
    fold.cortex_centered(
      &cue,
      false,
      ceiling,
      AMBIENT_CENTERED_DISTANCE,
      AMBIENT_READS,
      &|_| true,
    )
  };
  let volunteered = unasked("remind me what we decided for the lead sheet chord export layout");
  eprintln!("volunteered: {volunteered:?}");
  assert_eq!(
    volunteered.first().map(|h| h.0),
    Some(handle("home:t#m0")),
    "{volunteered:?}"
  );
  let quiet = unasked("I'm thinking of repainting the kitchen a pale olive green next spring");
  assert!(quiet.is_empty(), "{quiet:?}");

  if projector.is_some() {
    let mut red = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
      256,
      256,
      image::Rgb([220, 20, 20]),
    ))
    .write_to(&mut red, image::ImageFormat::Png)
    .unwrap();
    let v = enc.image(red.get_ref()).unwrap();
    fold.apply(&At::new("r100", 0, 0), &observe("home:t#m9:a0", &v));
    let cue = enc.query("a plain red square").unwrap();
    let hits = fold.recall(&cue, &|_| true);
    eprintln!("red square: {hits:?}");
    assert_eq!(hits.first().map(|h| h.handle), Some(handle("home:t#m9:a0")));

    // After sleep decay removes the image from working memory, search_images
    // still finds it for a matching query and rejects an unrelated query.
    for day in 1..=40 {
      fold.apply(
        &At::new(format!("s{day:02}"), 0, day * 86_400),
        &Fact::Sleep,
      );
    }
    assert!(fold.resolve(handle("home:t#m9:a0")).is_none());
    let archived = fold.search_images(
      &cue,
      IMAGE_SEARCH_RAW_DISTANCE,
      IMAGE_CENTERED_DISTANCE,
      5,
      &|h| fold.image_eligible(h, None),
    );
    assert_eq!(
      archived.first().map(|(h, _)| *h),
      Some(handle("home:t#m9:a0")),
      "archived image must survive sleep decay: {archived:?}"
    );
    let unrelated = fold.search_images(
      &chaff_cue,
      IMAGE_SEARCH_RAW_DISTANCE,
      IMAGE_CENTERED_DISTANCE,
      5,
      &|h| fold.image_eligible(h, None),
    );
    assert!(
      unrelated.is_empty(),
      "unrelated query must not match archived image: {unrelated:?}"
    );
  }
}

/// A phone's encoder (a 2048-token context, suspended in the background):
/// it refuses while suspended, works again once resumed, and encodes what
/// fits as a desktop's (8192) does, so the nodes' memories agree.
#[test]
fn a_phones_encoder_suspends_and_agrees() {
  let Some(model) = std::env::var_os("STITCH_EMBED_MODEL").map(PathBuf::from) else {
    eprintln!("STITCH_EMBED_MODEL not set: skipped");
    return;
  };
  let files = ModelFiles {
    model,
    projector: None,
  };
  let phone = Encoder::new(files.clone(), false, true, 2048);
  let desktop = Encoder::new(files, false, true, 8192);
  let before = phone.document(SAID[2]).unwrap();
  phone.suspend(true);
  assert!(phone.suspended());
  assert!(phone.document(SAID[2]).is_err());
  phone.suspend(false);
  let after = phone.document(SAID[2]).unwrap();
  assert_eq!(before, after);
  let wide = desktop.document(SAID[2]).unwrap();
  let cos: f32 = after.iter().zip(&wide).map(|(a, b)| a * b).sum();
  assert!(cos > 0.999, "phone and desktop differ: {cos}");
}

/// An app's quick trip to the background: suspended at once (refusing),
/// the model kept; the release meant for that suspension does nothing once
/// the app is back, and the model is not loaded again. A release for the
/// suspension still current frees it.
#[test]
fn a_release_after_a_quick_resume_keeps_the_model() {
  let Some(model) = std::env::var_os("STITCH_EMBED_MODEL").map(PathBuf::from) else {
    eprintln!("STITCH_EMBED_MODEL not set: skipped");
    return;
  };
  let enc = Encoder::new(
    ModelFiles {
      model,
      projector: None,
    },
    false,
    true,
    2048,
  );
  let before = enc.document(SAID[0]).unwrap();
  assert_eq!(enc.loaded(), (true, false));
  let away = enc.suspend(true);
  assert!(enc.document(SAID[0]).is_err(), "refused at once");
  assert_eq!(enc.loaded(), (true, false), "kept while suspended");
  enc.suspend(false);
  assert!(!enc.release(Some(away)), "back first: nothing freed");
  assert_eq!(enc.loaded(), (true, false));
  assert_eq!(enc.document(SAID[0]).unwrap(), before);
  // Away and back, then away again: the first release is stale.
  let first = enc.suspend(true);
  enc.suspend(false);
  let second = enc.suspend(true);
  assert!(!enc.release(Some(first)));
  assert_eq!(enc.loaded(), (true, false));
  assert!(enc.release(Some(second)), "still away: freed");
  assert_eq!(enc.loaded(), (false, false));
  assert!(!enc.release(None), "nothing left to free");
  enc.suspend(false);
  assert_eq!(
    enc.document(SAID[0]).unwrap(),
    before,
    "loaded again, the same"
  );
}

/// An encoder that embeds images loads the projector on its first image
/// only, and encodes text the same before and after.
#[test]
fn the_projector_loads_on_the_first_image() {
  let (Some(model), Some(projector)) = (
    std::env::var_os("STITCH_EMBED_MODEL").map(PathBuf::from),
    std::env::var_os("STITCH_EMBED_PROJECTOR").map(PathBuf::from),
  ) else {
    eprintln!("STITCH_EMBED_MODEL or STITCH_EMBED_PROJECTOR not set: skipped");
    return;
  };
  let files = ModelFiles {
    model,
    projector: Some(projector),
  };
  let enc = Encoder::new(files.clone(), true, true, 2048);
  let text_only = Encoder::new(files, false, true, 2048);
  assert!(enc.sees());
  let text = enc.document(SAID[1]).unwrap();
  let cue = enc.query("how often does the pump mist").unwrap();
  assert_eq!(enc.loaded(), (true, false), "text: no projector");
  assert_eq!(text, text_only.document(SAID[1]).unwrap());
  let png = {
    let img = image::RgbImage::from_pixel(64, 64, image::Rgb([220, 20, 20]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
      .write_to(&mut out, image::ImageFormat::Png)
      .unwrap();
    out.into_inner()
  };
  assert!(text_only.image(&png).is_err());
  enc.image(&png).unwrap();
  assert_eq!(enc.loaded(), (true, true), "the first image loads it");
  assert_eq!(enc.document(SAID[1]).unwrap(), text);
  assert_eq!(enc.query("how often does the pump mist").unwrap(), cue);
}
