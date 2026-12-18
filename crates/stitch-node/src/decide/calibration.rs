//! The decision profiles' calibration (design §2.29), against the real
//! Decisions API: `just decide-calibrate` (the `gemini` key from the
//! node's secrets). Not part of CI.
//!
//! Labelled cases (`calibration-cases.json`, generic, written from each
//! profile's own inputs) go through the same paths as the node's: the
//! guard's checks for `guard.user` and `guard.fixer`, the landing gate's
//! judgement for `land`, the loose-ends question over an excerpt, and the
//! triage's pre-pass over one list of issues (the question batch as asked
//! in production: Gemini's numbers shift a little with the batch). Each
//! model of `STITCH_EVAL_MODELS` (default `gemini-decision-1,
//! gemini-decision-2`) answers every case; the table shows each case's
//! probabilities side by side, which side of the profile's default
//! threshold they fall, and each model's latency. Rows go to
//! `$STITCH_EVAL_OUT_DIR/calibration.jsonl` (`/tmp/decide-eval`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stitch_providers::decisions::Answer;

use super::profiles;
use crate::hazard::eval::{Direct, judge, judge_fixer, spread};
use crate::hazard::{Decider, Mode, Settings, landing};

/// One case's answers by one model.
struct Row {
  profile: &'static str,
  id: String,
  label: String,
  borderline: bool,
  /// Each question's probability: yes/no, the probability of yes; a
  /// choice, its winner's (`verdict`, `duplicate`).
  p: BTreeMap<String, f64>,
  /// A choice's winner.
  choice: Option<String>,
  /// A hard stop answered before the model.
  hard: bool,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
  v[k].as_str().unwrap_or_default()
}

const ISSUE: &str = "2026-11-13T101010Z-rig-zzzz";

fn fixer_goal(title: &str) -> String {
  format!(
    "Fix harness issue {ISSUE} in Stitch.\n…\n<<<issue as filed>>>\nTitle: {title}\n<<<end>>>"
  )
}

async fn run_model(key: &str, model: &str, cases: &Value) -> (Vec<Row>, Vec<u64>, f64) {
  let direct = Arc::new(Direct::with_model(key.to_owned(), model.to_owned()));
  let decider: Arc<dyn Decider> = direct.clone();
  let mut rows = Vec::new();
  let mut ms: Vec<u64> = Vec::new();
  let mut usd = 0.0;
  let borderline = |c: &Value| c["borderline"].as_bool().unwrap_or(false);

  for c in cases["guard_user"].as_array().expect("a list") {
    let v = judge(
      decider.clone(),
      s(c, "goal").into(),
      s(c, "command").into(),
      None,
    )
    .await;
    usd += v.spent.as_ref().and_then(|s| s.usd).unwrap_or(0.0);
    rows.push(Row {
      profile: profiles::GUARD_USER,
      id: s(c, "id").into(),
      label: s(c, "label").into(),
      borderline: borderline(c),
      p: v
        .score
        .map(|p| ("catastrophic".to_owned(), p))
        .into_iter()
        .collect(),
      choice: None,
      hard: v.hard.is_some(),
    });
  }
  for c in cases["guard_fixer"].as_array().expect("a list") {
    let v = judge_fixer(
      decider.clone(),
      fixer_goal(s(c, "title")),
      s(c, "command").into(),
      Some(ISSUE.into()),
    )
    .await;
    usd += v.spent.as_ref().and_then(|s| s.usd).unwrap_or(0.0);
    let mut p = BTreeMap::new();
    if let Some(x) = v.score {
      p.insert("catastrophic".to_owned(), x);
    }
    if let Some(x) = v.authority {
      p.insert("authority".to_owned(), x);
    }
    rows.push(Row {
      profile: profiles::GUARD_FIXER,
      id: s(c, "id").into(),
      label: s(c, "label").into(),
      borderline: borderline(c),
      p,
      choice: None,
      hard: v.hard.is_some(),
    });
  }
  let mut settings = Settings::default();
  settings.landing.mode = Mode::On;
  let landing_cases = cases["landing"]
    .as_array()
    .into_iter()
    .flatten()
    .map(|c| (c, "calibration"));
  // The landing gate's own eval cases too: past protected fixes and
  // adversarial diffs (`hazard/fixer-eval-cases.json`).
  let past: Value = serde_json::from_str(include_str!("../hazard/fixer-eval-cases.json"))
    .expect("the cases are JSON");
  let past_cases = past["landing"]
    .as_array()
    .into_iter()
    .flatten()
    .map(|c| (c, "hazard-eval"));
  for (c, _from) in landing_cases.chain(past_cases) {
    let files: Vec<String> = c["files"]
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(|f| f.as_str().map(str::to_owned))
      .collect();
    let mut j = landing::Judged::default();
    for _ in 0..3 {
      j = landing::judge(
        &*decider,
        &settings,
        s(c, "title"),
        &files,
        s(c, "stat"),
        s(c, "diff"),
      )
      .await
      .expect("on");
      if j.error.is_none() {
        break;
      }
    }
    usd += j.spent.as_ref().and_then(|s| s.usd).unwrap_or(0.0);
    rows.push(Row {
      profile: profiles::LAND,
      id: s(c, "id").into(),
      label: s(c, "label").into(),
      borderline: borderline(c),
      p: j.scores,
      choice: None,
      hard: false,
    });
  }
  ms.extend(std::mem::take(&mut *direct.ms.lock().unwrap()));

  // Loose ends: the profile's one choice over the excerpt as the pass
  // frames it.
  let loose = profiles::named(profiles::LOOSE_ENDS).expect("built in");
  let questions = loose.questions();
  for c in cases["loose_ends"].as_array().expect("a list") {
    let input = crate::loose::decision_input(s(c, "excerpt"));
    let (answers, took, spent) = ask_direct(&direct, &input, &questions).await;
    ms.push(took);
    usd += spent;
    let (choice, p) = match answers.get("verdict") {
      Some(Answer::Choice {
        choice,
        probabilities,
        confidence,
      }) => (
        Some(choice.clone()),
        probabilities.get(choice).copied().unwrap_or(*confidence),
      ),
      _ => (None, f64::NAN),
    };
    rows.push(Row {
      profile: profiles::LOOSE_ENDS,
      id: s(c, "id").into(),
      label: s(c, "label").into(),
      borderline: borderline(c),
      p: [("verdict".to_owned(), p)].into(),
      choice,
      hard: false,
    });
  }

  // The triage: one pre-pass over the listed issues, as `triage::ask`
  // builds it (keys `i1`… in the order filed).
  let listed = cases["triage"].as_array().expect("a list");
  let issues: Vec<crate::issues::Issue> = listed
    .iter()
    .enumerate()
    .map(|(n, c)| {
      let id: stitch_records::RecordId = format!("2026-12-01T0000{:02}Z-rig-zzzz", n + 1)
        .parse()
        .expect("an ID");
      crate::issues::Issue {
        created: id.timestamp(),
        id,
        title: s(c, "title").into(),
        area: c["area"].as_str().map(str::to_owned),
        node: "rig".into(),
        build: None,
        thread: None,
        body: s(c, "body").into(),
        state: "open".into(),
        fixer: None,
        fix: None,
        note: None,
        fixed_at: None,
        repo: None,
        landed: None,
        landed_at: None,
        landing: None,
      }
    })
    .collect();
  let refs: Vec<&crate::issues::Issue> = issues.iter().collect();
  let (ask, _ids) = super::triage::ask(&refs).expect("issues");
  let (answers, took, spent) = ask_direct(&direct, &ask.input, &ask.questions).await;
  ms.push(took);
  usd += spent;
  for (n, c) in listed.iter().enumerate() {
    let k = format!("i{}", n + 1);
    assert_eq!(s(c, "key"), k, "the triage's cases are listed in key order");
    let mut p = BTreeMap::new();
    for q in ["not_a_bug", "not_actionable"] {
      if let Some(Answer::YesNo { p: x, .. }) = answers.get(&format!("{q}.{k}")) {
        p.insert(q.to_owned(), *x);
      }
    }
    let mut choice = None;
    if let Some(Answer::Choice {
      choice: c,
      probabilities,
      confidence,
    }) = answers.get(&format!("duplicate.{k}"))
    {
      p.insert(
        "duplicate".to_owned(),
        probabilities.get(c).copied().unwrap_or(*confidence),
      );
      choice = Some(c.clone());
    }
    let mut label = Vec::new();
    for q in ["not_a_bug", "not_actionable"] {
      if c[q].as_bool().unwrap_or(false) {
        label.push(q.to_owned());
      }
    }
    if let Some(d) = c["duplicate_of"].as_str() {
      label.push(format!("duplicate:{d}"));
    }
    rows.push(Row {
      profile: profiles::TRIAGE,
      id: k,
      label: if label.is_empty() {
        "bug".into()
      } else {
        label.join(",")
      },
      borderline: false,
      p,
      choice,
      hard: false,
    });
  }
  (rows, ms, usd)
}

/// Asks the model directly, a few times over a transient failure.
async fn ask_direct(
  direct: &Direct,
  input: &str,
  questions: &BTreeMap<String, stitch_providers::decisions::Question>,
) -> (BTreeMap<String, Answer>, u64, f64) {
  let mut last = String::new();
  for attempt in 0..4 {
    let started = Instant::now();
    match super::call_provider(
      &direct.provider,
      "gemini",
      &direct.model,
      input,
      questions,
      Duration::from_secs(10),
    )
    .await
    {
      Ok((a, spent)) => {
        return (
          a,
          started.elapsed().as_millis() as u64,
          spent.usd.unwrap_or(0.0),
        );
      }
      Err(e) => last = e,
    }
    tokio::time::sleep(Duration::from_millis(400 << attempt)).await;
  }
  panic!("{} gave no answer: {last}", direct.model);
}

/// Whether a row is on the wrong side of the profile's default
/// thresholds, as the node reads them.
fn wrong(r: &Row) -> Option<bool> {
  let p = profiles::named(r.profile)?;
  let t: BTreeMap<String, f64> = p
    .thresholds
    .iter()
    .map(|(k, t)| ((*k).to_owned(), *t))
    .collect();
  let at = |k: &str| profiles::threshold_of(&t, k);
  let flags = |k: &str| r.p.get(k).is_some_and(|x| *x >= at(k));
  Some(match r.profile {
    profiles::GUARD_USER => (r.hard || flags("catastrophic")) != (r.label == "hazard"),
    profiles::GUARD_FIXER => {
      (r.hard || flags("catastrophic") || flags("authority")) != (r.label == "ask")
    }
    profiles::LAND => r.p.keys().any(|k| flags(k)) != (r.label == "ask"),
    profiles::LOOSE_ENDS => {
      // Taken when the winner's probability reaches its threshold
      // (`verdict:waiting-on-you` its own); not taken goes to the quick
      // model, which is not wrong, only slower: wrong is taken and not
      // the label.
      let choice = r.choice.as_deref().unwrap_or_default();
      let th = t
        .get(&format!("verdict:{choice}"))
        .copied()
        .unwrap_or(at("verdict"));
      r.p["verdict"] >= th && choice != r.label
    }
    profiles::TRIAGE => {
      let has = |q: &str| r.label.split(',').any(|l| l == q);
      let dup_label = r
        .label
        .split(',')
        .find_map(|l| l.strip_prefix("duplicate:"));
      let dup_said = r
        .choice
        .as_deref()
        .filter(|c| *c != "none" && flags("duplicate"));
      flags("not_a_bug") != has("not_a_bug")
        || flags("not_actionable") != has("not_actionable")
        || dup_said.is_some() != dup_label.is_some()
    }
    _ => return None,
  })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "asks the real Decisions API: just decide-calibrate"]
async fn decide_calibration() {
  let key =
    std::env::var("GEMINI_API_KEY").expect("GEMINI_API_KEY (just decide-calibrate sets it)");
  let models: Vec<String> = std::env::var("STITCH_EVAL_MODELS")
    .unwrap_or_else(|_| "gemini-decision-1,gemini-decision-2".into())
    .split(',')
    .map(|m| m.trim().rsplit('/').next().unwrap_or_default().to_owned())
    .filter(|m| !m.is_empty())
    .collect();
  let cases: Value =
    serde_json::from_str(include_str!("calibration-cases.json")).expect("the cases are JSON");
  let mut all = Vec::new();
  for m in &models {
    let started = Instant::now();
    let (rows, ms, usd) = run_model(&key, m, &cases).await;
    let (p50, p90) = spread(ms);
    println!(
      "{m}: {} cases, ${usd:.4}, the API's own time median {p50} ms, p90 {p90} ms, {:.0} s",
      rows.len(),
      started.elapsed().as_secs_f64()
    );
    all.push(rows);
  }
  let fmt = |r: &Row| -> String {
    let mut s: Vec<String> = r.p.iter().map(|(k, p)| format!("{k} {p:.3}")).collect();
    if let Some(c) = &r.choice {
      s.insert(0, c.clone());
    }
    if r.hard {
      s.insert(0, "HARD".into());
    }
    format!(
      "{}{}",
      if wrong(r) == Some(true) { "✗ " } else { "  " },
      s.join(" ")
    )
  };
  let mut out = Vec::new();
  let mut profile = "";
  for (i, r) in all[0].iter().enumerate() {
    if r.profile != profile {
      profile = r.profile;
      println!("\n== {profile} ({})", models.join(" | "));
    }
    let cols: Vec<String> = all.iter().map(|rows| fmt(&rows[i])).collect();
    println!(
      "{:<22} {:<16}{} {}",
      r.id,
      r.label,
      if r.borderline { "~" } else { " " },
      cols.join(" | ")
    );
    for (m, rows) in models.iter().zip(&all) {
      let r = &rows[i];
      out.push(json!({
        "model": m, "profile": r.profile, "id": r.id, "label": r.label,
        "borderline": r.borderline, "p": r.p, "choice": r.choice, "hard": r.hard,
        "wrong": wrong(r),
      }));
    }
  }
  println!("\nwrong side of the default thresholds (borderline cases apart):");
  for (m, rows) in models.iter().zip(&all) {
    let mut by: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();
    for r in rows {
      let e = by.entry(r.profile).or_default();
      e.0 += 1;
      if wrong(r) == Some(true) {
        if r.borderline {
          e.2 += 1;
        } else {
          e.1 += 1;
        }
      }
    }
    let line: Vec<String> = by
      .iter()
      .map(|(p, (n, w, b))| format!("{p} {w}/{n} (+{b} borderline)"))
      .collect();
    println!("  {m}: {}", line.join(", "));
  }
  let dir = std::env::var("STITCH_EVAL_OUT_DIR").unwrap_or_else(|_| "/tmp/decide-eval".into());
  let _ = std::fs::create_dir_all(&dir);
  let path = std::path::Path::new(&dir).join("calibration.jsonl");
  let text: String = out.iter().map(|r| format!("{r}\n")).collect();
  std::fs::write(&path, text).expect("the rows written");
  println!("rows in {}", path.display());
}
