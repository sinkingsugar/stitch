//! The user's models (design §2.7, "Models"), synced to every node: the
//! default model, the quick one (`spawn` with `model: "quick"`), and
//! settings by pattern (reserved, price, note), all records in the home
//! workspace. A project's `.stitch/settings.toml` may set its own default
//! and quick model (`[models]`), over the synced ones.
//!
//! ```text
//! stitch model default anthropic/claude-opus-5-5
//! stitch model quick anthropic/claude-sonnet-5-5
//! stitch model set 'anthropic/claude-fable-*' --reserved
//! ```
//!
//! A thread's model when none is named: the project's, else the node's
//! `default_model` (its `config.toml`, unset by default), else the synced
//! one, else the built-in one of the
//! first provider with credentials here (`BUILTIN`; subscriptions before
//! API keys, then anthropic, openai, gemini, grok, kimi, deepseek,
//! openrouter, antigravity; nothing
//! reserved), else `DEFAULT_MODEL`. The quick model likewise (the node's
//! `quick_model` over the synced one); when none is set, it is
//! the mid tier of the default's provider when the default is that
//! provider's own built-in one, else the default. One
//! set elsewhere that this node cannot run (an official endpoint with no
//! credentials here) gives way to the node's own, and the log says so.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stitch_records::{Author, Draft};
use stitch_store::Index;

use crate::node::Shared;
use crate::place::Place;
use crate::{Error, Result};

/// Settings of a pattern: `pattern`, then `price`, `note`, `reserved` as
/// set, or `removed = true`; the latest of a pattern stands.
pub const SETTING: &str = "model-setting";

/// A choice: `role` (`default` or `quick`), `model`, or `removed = true`;
/// the latest of a role stands.
pub const CHOICE: &str = "model-choice";

/// What `spawn`'s `model` takes besides `provider/model`.
pub const ALIASES: [&str; 2] = ["default", "quick"];

/// One pattern's settings: `*` matches any run of characters; where
/// several fit a model, the most specific (longest without its `*`) says
/// first, field by field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub price: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub note: Option<String>,
  /// An agent's spawn on it is refused unless the user named it in the
  /// thread or one above it (`weave`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reserved: Option<bool>,
}

/// The settings of the patterns that fit `model`, merged field by field,
/// the most specific pattern's first; `None` when none fits.
fn configured(config: &BTreeMap<String, ModelSettings>, model: &str) -> Option<ModelSettings> {
  let mut fits: Vec<(&String, &ModelSettings)> = config
    .iter()
    .filter(|(p, _)| crate::mcp::glob(p, model))
    .collect();
  fits.sort_by_key(|(p, _)| std::cmp::Reverse(p.replace('*', "").len()));
  let mut fits = fits.into_iter().map(|(_, s)| s);
  let mut out = fits.next()?.clone();
  for s in fits {
    out.price = out.price.or_else(|| s.price.clone());
    out.note = out.note.or_else(|| s.note.clone());
    out.reserved = out.reserved.or(s.reserved);
  }
  Some(out)
}

/// Whether the settings reserve `model`.
pub fn reserved(config: &BTreeMap<String, ModelSettings>, model: &str) -> bool {
  configured(config, model).is_some_and(|s| s.reserved == Some(true))
}

/// Words many models share, which name none of them.
const GENERIC: &[&str] = &[
  "claude",
  "gemini",
  "gpt",
  "grok",
  "kimi",
  "deepseek",
  "latest",
  "preview",
  "exp",
  "experimental",
  "chat",
  "pro",
  "flash",
  "lite",
  "mini",
  "nano",
  "customtools",
];

/// Whether `text` names `model`: its ID, its name without the provider, or
/// a word of its name that is its own (`fable` of `claude-fable-5-1`,
/// `astra` of `gpt-6-astra`), as a whole word, in any case.
pub fn mentions(text: &str, model: &str) -> bool {
  let text = text.to_lowercase();
  let model = model.to_lowercase();
  let name = model.split_once('/').map_or(model.as_str(), |(_, m)| m);
  if text.contains(name) {
    return true;
  }
  let words: Vec<&str> = text
    .split(|c: char| !c.is_alphanumeric())
    .filter(|w| !w.is_empty())
    .collect();
  name
    .split(['-', '.', '_'])
    .filter(|w| w.len() >= 3 && !w.chars().all(|c| c.is_ascii_digit()))
    .filter(|w| !GENERIC.contains(w))
    .any(|w| words.contains(&w))
}

/// Other words a user names a provider by (`agy`: Antigravity's CLI).
const PROVIDER_ALIASES: &[(&str, &str)] = &[("antigravity", "agy")];

/// Whether `text` names the provider `p`: `p/`, its name as a word when
/// that name is not also a word of models' names (`gemini`, `grok`: those
/// say nothing of the route), an alias of it, or `api` when it is a
/// metered one (not in `unmetered`: an API key's, not a plan's).
fn names_provider(text: &str, words: &[&str], p: &str, unmetered: &[String]) -> bool {
  let api = !unmetered.iter().any(|u| u.eq_ignore_ascii_case(p)) && words.contains(&"api");
  let p = p.to_lowercase();
  api
    || text.contains(&format!("{p}/"))
    || (!GENERIC.contains(&p.as_str()) && words.contains(&p.as_str()))
    || PROVIDER_ALIASES
      .iter()
      .any(|(of, alias)| *of == p && words.contains(alias))
}

/// Whether `text` asks for `model` itself (a reserved one), told apart from
/// the same model on other routes (`unmetered`: the plans' providers):
/// `others` are the providers that run a
/// model of the same name, unreserved (`antigravity` beside `gemini` for
/// `gemini-4-neon`). Its whole ID always asks for it; otherwise it must be
/// `mentions`ed, and where others run it too, its own provider named
/// (`gemini/`, `api`), not only another's: a bare "neon" or "antigravity
/// neon" leaves the API key's route reserved.
pub fn asks_for(text: &str, model: &str, others: &[String], unmetered: &[String]) -> bool {
  let lower = text.to_lowercase();
  if lower.contains(&model.to_lowercase()) {
    return true;
  }
  if !mentions(text, model) {
    return false;
  }
  if others.is_empty() {
    return true;
  }
  let words: Vec<&str> = lower
    .split(|c: char| !c.is_alphanumeric())
    .filter(|w| !w.is_empty())
    .collect();
  names_provider(&lower, &words, provider_of(model), unmetered)
}

/// The providers in `models` that run a model of `model`'s name besides
/// its own, unreserved by `settings`.
pub fn other_routes(
  settings: &BTreeMap<String, ModelSettings>,
  models: &[String],
  model: &str,
) -> Vec<String> {
  let leaf = |m: &str| m.rsplit('/').next().unwrap_or(m).to_lowercase();
  let name = leaf(model);
  let own = provider_of(model);
  let mut out: Vec<String> = models
    .iter()
    .filter(|m| provider_of(m) != own && leaf(m) == name && !reserved(settings, m))
    .map(|m| provider_of(m).to_owned())
    .collect();
  out.sort();
  out.dedup();
  out
}

/// How the refusal of a reserved model the user has not confirmed starts:
/// a client that finds it in an error asks the user, and sends the request
/// again with their yes (`RoomParticipantSpec::reserved_ok`).
pub const RESERVED_REFUSAL: &str = "reserved model: ";

/// A reserved model, for a picker to mark (`request`'s `reserved`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reserved {
  pub model: String,
  /// The same model on another provider, unreserved.
  pub instead: Option<String>,
  pub note: Option<String>,
}

impl Reserved {
  /// What the user is told of it.
  fn said(&self) -> String {
    let mut out = format!("{} is reserved in your model settings", self.model);
    if let Some(m) = &self.instead {
      out.push_str(&format!("; the same model runs unreserved as {m}"));
    }
    if let Some(n) = &self.note {
      out.push_str(&format!(" (your note: {n})"));
    }
    out
  }
}

/// `model` as the settings reserve it (`None`: they do not), with the
/// unreserved route to it among `models`.
pub fn reservation(
  settings: &BTreeMap<String, ModelSettings>,
  models: &[String],
  model: &str,
) -> Option<Reserved> {
  let set = configured(settings, model).filter(|s| s.reserved == Some(true))?;
  let leaf = |m: &str| m.rsplit('/').next().unwrap_or(m).to_lowercase();
  let routes = other_routes(settings, models, model);
  let instead = models
    .iter()
    .find(|m| leaf(m) == leaf(model) && routes.iter().any(|p| p == provider_of(m)))
    .cloned();
  Some(Reserved {
    model: model.to_owned(),
    instead,
    note: set.note,
  })
}

/// The refusal of models the user has not confirmed, all in one.
pub fn reserved_refusal(reserved: &[Reserved]) -> String {
  let said: Vec<String> = reserved.iter().map(Reserved::said).collect();
  format!(
    "{RESERVED_REFUSAL}{}. Only the user can say to use it.",
    said.join("; ")
  )
}

/// Models a provider lists beyond which `render` shows only those in use.
const LONG_CATALOG: usize = 100;

fn num(x: f64) -> String {
  let s = format!("{x:.2}");
  s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The providers whose calls cost nothing counted per token (an
/// Antigravity plan's, `Provider::metered`): a list price that matches one
/// of their models by name is not theirs, so `render` shows none.
pub(crate) fn unmetered(s: &Shared) -> Vec<String> {
  let mut names: Vec<String> = s.config.providers.keys().cloned().collect();
  for builtin in [crate::config::ANTIGRAVITY, crate::local::KIND] {
    if !names.iter().any(|n| n == builtin) {
      names.push(builtin.into());
    }
  }
  names.retain(|n| {
    s.config
      .provider_config(n)
      .is_some_and(|c| c.kind == crate::config::ANTIGRAVITY || c.kind == crate::local::KIND)
  });
  names
}

/// What `models` says: the default and quick models, then each model with
/// its price where known (none for the `unmetered` providers' unless set),
/// reserved ones marked; then why some providers listed none.
pub fn render(
  settings: &BTreeMap<String, ModelSettings>,
  models: &[String],
  problems: &[String],
  default: &str,
  quick: &str,
  unmetered: &[String],
) -> String {
  let mut out = format!("default: {default}\nquick: {quick} (spawn with model \"quick\")\n");
  if models.is_empty() {
    out.push_str("(none listed)\n");
  } else {
    out.push_str("Prices in USD per million tokens, input/output, where known.\n");
  }
  // A catalog as long as a router's (OpenRouter: hundreds) is listed by
  // the models in use (the default, quick, those with settings), the rest
  // counted.
  let mut count: BTreeMap<&str, usize> = BTreeMap::new();
  for m in models {
    *count.entry(provider_of(m)).or_default() += 1;
  }
  let is =
    |said: &str, m: &str| said == m || said.strip_prefix(m).is_some_and(|r| r.starts_with(' '));
  let mut left: BTreeMap<&str, usize> = BTreeMap::new();
  for m in models {
    let p = provider_of(m);
    if count[p] > LONG_CATALOG
      && !is(default, m)
      && !is(quick, m)
      && configured(settings, m).is_none()
    {
      *left.entry(p).or_default() += 1;
      continue;
    }
    let set = configured(settings, m).unwrap_or_default();
    let name = m.split_once('/').map_or(m.as_str(), |(_, n)| n);
    out.push_str(m);
    let metered = !unmetered.iter().any(|u| u == provider_of(m));
    let price = set.price.or_else(|| {
      metered
        .then(|| crate::pricing::list_price(name))
        .flatten()
        .map(|(i, o)| format!("{}/{}", num(i), num(o)))
    });
    if let Some(p) = price {
      out.push_str(&format!("  {p}"));
    }
    if set.reserved == Some(true) {
      out.push_str("  (reserved: only when the user asks for it by name)");
    }
    if let Some(n) = set.note {
      out.push_str(&format!("  ({n})"));
    }
    out.push('\n');
  }
  for (p, n) in left {
    out.push_str(&format!(
      "{p}: {n} more models, not listed here; any of its model IDs works as {p}/<id>\n"
    ));
  }
  for p in problems {
    out.push_str(&format!("not listed: {p}\n"));
  }
  out
}

// ---------------------------------------------------------------------
// The records.

/// The standing records of `kind`, oldest first, by `key` (removed ones
/// gone), with the node that wrote each.
fn standing(index: &Index, kind: &str, key: &str) -> BTreeMap<String, (Value, String)> {
  let mut records = index.records(Some(kind)).unwrap_or_default();
  records.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
  let mut out = BTreeMap::new();
  for r in records {
    let Some(k) = r.fields.get(key).and_then(Value::as_str).map(str::to_owned) else {
      continue;
    };
    if r.fields.get("removed").and_then(Value::as_bool) == Some(true) {
      out.remove(&k);
    } else {
      out.insert(k, (r.fields.clone(), r.node.clone()));
    }
  }
  out
}

fn settings_of(fields: &Value) -> ModelSettings {
  let s = |k: &str| fields.get(k).and_then(Value::as_str).map(str::to_owned);
  ModelSettings {
    price: s("price"),
    note: s("note"),
    reserved: fields.get("reserved").and_then(Value::as_bool),
  }
}

/// The user's model settings, as every node has them.
pub(crate) fn settings(s: &Shared) -> BTreeMap<String, ModelSettings> {
  standing(
    &s.state().index.lock().expect("index lock"),
    SETTING,
    "pattern",
  )
  .into_iter()
  .map(|(p, (f, _))| (p, settings_of(&f)))
  .collect()
}

/// The synced model of `role` (`default`, `quick`).
fn synced(s: &Shared, role: &str) -> Option<String> {
  standing(&s.state().index.lock().expect("index lock"), CHOICE, "role")
    .remove(role)
    .and_then(|(f, _)| f.get("model").and_then(Value::as_str).map(str::to_owned))
}

/// The model of `role` this node's `config.toml` sets (`default_model`,
/// `quick_model`).
fn node_own(s: &Shared, role: &str) -> Option<String> {
  match role {
    "quick" => s.config.quick_model.clone(),
    "utility" => s.config.utility_model.clone(),
    _ => s.config.default_model.clone(),
  }
}

/// The model of `role` set for `place`: the project's, else this node's
/// `config.toml`, else the synced one.
fn chosen(s: &Shared, place: Option<&Place>, role: &str) -> Option<String> {
  let own = place.and_then(|p| {
    let models = s.place_files(p).settings.models;
    match role {
      "quick" => models.quick,
      // The node's own housekeeping: no place sets it.
      "utility" => None,
      _ => models.default,
    }
  });
  own
    .or_else(|| node_own(s, role))
    .or_else(|| synced(s, role))
}

/// The built-in models of each official provider: (provider, default,
/// quick, light), in the order the providers are tried. Quick is the mid
/// tier, since spawned worker threads do real edits on it; light is the
/// cheapest tier, for the node's own housekeeping (`utility`). `None`: no
/// tier is known, so quick is the default, and utility is quick.
pub(crate) const BUILTIN: &[(&str, &str, Option<&str>, Option<&str>)] = &[
  (
    "anthropic",
    "claude-opus-5-6",
    Some("claude-sonnet-5-6"),
    Some("claude-haiku-5-5"),
  ),
  // The tiers of OpenAI's `-luna`, `-sol` and `-terra` are not told
  // anywhere in the code, so no quick one is named.
  ("openai", "gpt-5.6-sol", None, None),
  (
    "gemini",
    "gemini-3.1-pro-preview",
    Some("gemini-3.5-flash"),
    Some("gemini-3.5-flash-lite"),
  ),
  ("kimi", "kimi-k3.1-pro", Some("kimi-k2.7-code"), None),
  ("deepseek", "deepseek-v4-pro", Some("deepseek-flash"), None),
  // A router to every vendor's models: Claude's pair, by its IDs there.
  (
    "openrouter",
    "anthropic/claude-opus-5.6",
    Some("anthropic/claude-sonnet-5.6"),
    None,
  ),
  // The Google Antigravity plan through agy (design §2.8, Antigravity):
  // its largest Gemini, and Flash for quick.
  (
    "antigravity",
    "gemini-4-hydrogen",
    Some("gemini-3.8-flash"),
    None,
  ),
];

/// The provider's order when none is configured.
const ORDER: &[&str] = &[
  "anthropic",
  "openai",
  "gemini",
  "grok",
  "kimi",
  "deepseek",
  "openrouter",
  // A subscription, so before every API key; last among them: it runs
  // through another program (agy) rather than a native adapter.
  "antigravity",
];

/// The provider of `model` (`provider/model`).
fn provider_of(model: &str) -> &str {
  model.split_once('/').map_or(model, |(p, _)| p)
}

/// The built-in default for the providers with these `billing`s (name and
/// "subscription", "API key" or "none"): the first of subscriptions, else
/// of API keys, in `ORDER`, whose model `usable` accepts.
fn pick_default(billing: &[(&str, &str)], usable: &dyn Fn(&str) -> bool) -> Option<String> {
  for tier in ["subscription", "API key"] {
    for p in ORDER {
      let has = billing.iter().any(|(n, b)| n == p && *b == tier);
      let Some((_, d, ..)) = BUILTIN.iter().find(|(n, ..)| n == p) else {
        continue;
      };
      let model = format!("{p}/{d}");
      if has && usable(&model) {
        return Some(model);
      }
    }
  }
  None
}

/// The built-in quick model beside `default`: its provider's mid tier when
/// `default` is that provider's own table default, else the default itself
/// (a Haiku default keeps Haiku for quick). The flag says whether the table
/// gave it.
fn pick_quick(default: &str, usable: &dyn Fn(&str) -> bool) -> (String, bool) {
  let p = provider_of(default);
  if let Some((_, d, Some(q), _)) = BUILTIN.iter().find(|(n, ..)| *n == p)
    && default == format!("{p}/{d}")
  {
    let model = format!("{p}/{q}");
    if usable(&model) {
      return (model, true);
    }
  }
  (default.to_owned(), false)
}

/// The built-in utility model beside `default`: its provider's light tier
/// when `usable` accepts it, whatever that provider's model the default is
/// (housekeeping has no tier to keep up with, unlike `pick_quick`), else
/// `quick`. The flag says whether the table gave it.
fn pick_utility(default: &str, quick: &str, usable: &dyn Fn(&str) -> bool) -> (String, bool) {
  let p = provider_of(default);
  if let Some((.., Some(l))) = BUILTIN.iter().find(|(n, ..)| *n == p) {
    let model = format!("{p}/{l}");
    if usable(&model) {
      return (model, true);
    }
  }
  (quick.to_owned(), false)
}

/// Whether the built-in `model` may be picked: not reserved, and in the
/// provider's model list when this node already has one (none is asked
/// for here).
fn usable(s: &Shared, settings: &BTreeMap<String, ModelSettings>, model: &str) -> bool {
  if reserved(settings, model) {
    return false;
  }
  let (provider, name) = model.split_once('/').unwrap_or((model, ""));
  match s.models.try_lock() {
    Ok(cached) => cached
      .get(provider)
      .is_none_or(|(_, ids)| ids.iter().any(|i| i == name)),
    Err(_) => true,
  }
}

/// This node's own default and whether it is the built-in one: its
/// config's, else the first provider with credentials here (a sign-in
/// before a key), else `DEFAULT_MODEL`.
async fn node_default(s: &Shared) -> (String, bool) {
  if let Some(m) = &s.config.default_model {
    return (m.clone(), false);
  }
  let mut billing = Vec::new();
  for p in ORDER {
    billing.push((*p, s.config.billing(&s.data, p).await));
  }
  let settings = settings(s);
  match pick_default(&billing, &|m| usable(s, &settings, m)) {
    Some(m) => (m, true),
    None => (crate::config::DEFAULT_MODEL.into(), true),
  }
}

/// The quick model when none is set: see `pick_quick`; the flag says
/// whether it is built-in (its own, or the built-in default).
async fn quick_fallback(s: &Shared, default: &str, default_builtin: bool) -> (String, bool) {
  let settings = settings(s);
  let (m, table) = pick_quick(default, &|m| usable(s, &settings, m));
  (m, table || default_builtin)
}

/// The default model for `place`, as set (no check that this node runs
/// it), and whether it is the built-in one: for what is only said.
pub(crate) async fn default_said(s: &Shared, place: Option<&Place>) -> (String, bool) {
  match chosen(s, place, "default") {
    Some(m) => (m, false),
    None => node_default(s).await,
  }
}

/// The quick model for `place`, as set, else the built-in one beside the
/// default; and whether it is built-in.
pub(crate) async fn quick_said(s: &Shared, place: Option<&Place>) -> (String, bool) {
  match chosen(s, place, "quick") {
    Some(m) => (m, false),
    None => {
      let (d, builtin) = default_said(s, place).await;
      quick_fallback(s, &d, builtin).await
    }
  }
}

/// The utility model, as set, else the built-in one beside the
/// default (or the quick one); and whether it is built-in.
pub(crate) async fn utility_said(s: &Shared) -> (String, bool) {
  match chosen(s, None, "utility") {
    Some(m) => (m, false),
    None => {
      // The node's own, as `chosen` is: a place's default or quick model
      // does not move the housekeeping.
      let (d, _) = default_said(s, None).await;
      let quick = quick_said(s, None).await;
      let settings = settings(s);
      match pick_utility(&d, &quick.0, &|m| usable(s, &settings, m)) {
        (u, true) => (u, true),
        _ => quick,
      }
    }
  }
}

/// A model as shown: `(built-in)` after one nobody chose.
pub(crate) fn shown((model, builtin): &(String, bool)) -> String {
  if *builtin {
    format!("{model} (built-in)")
  } else {
    model.clone()
  }
}

/// Whether this node can run `model`: its provider is here, and an
/// official endpoint has credentials. (A custom endpoint may need none.)
async fn runnable(s: &Shared, model: &str) -> bool {
  let provider = provider_of(model);
  let Some(cfg) = s.config.provider_config(provider) else {
    return false;
  };
  // A built-in endpoint (kimi, deepseek, openrouter) is an official one.
  let custom = cfg.base_url.is_some() && s.config.providers.contains_key(provider);
  custom || s.config.billing(&s.data, provider).await != "none"
}

/// The model a thread in `place` runs on when none is named.
pub(crate) async fn default_model(s: &Shared, place: Option<&Place>) -> String {
  let mine = node_default(s).await.0;
  match chosen(s, place, "default") {
    Some(m) if m == mine || runnable(s, &m).await => m,
    Some(m) => {
      eprintln!("models: this node does not run the default {m}: {mine} instead");
      mine
    }
    None => mine,
  }
}

/// The quick model for `place`, else the built-in one beside the default.
pub(crate) async fn quick_model(s: &Shared, place: Option<&Place>) -> String {
  match chosen(s, place, "quick") {
    Some(m) if runnable(s, &m).await => return m,
    Some(m) => {
      eprintln!("models: this node does not run the quick model {m}: the default's instead")
    }
    None => {}
  }
  let d = default_model(s, place).await;
  quick_fallback(s, &d, false).await.0
}

/// The utility model: the one chosen, else the light tier of
/// the default's provider, else the quick model.
pub(crate) async fn utility_model(s: &Shared) -> String {
  match chosen(s, None, "utility") {
    Some(m) if runnable(s, &m).await => return m,
    Some(m) => {
      eprintln!("models: this node does not run the utility model {m}: the built-in one instead")
    }
    None => {}
  }
  let d = default_model(s, None).await;
  let quick = quick_model(s, None).await;
  let settings = settings(s);
  pick_utility(&d, &quick, &|m| usable(s, &settings, m)).0
}

/// A model as named (`None`, `default`, `quick`, or `provider/model`),
/// for a thread in `place`.
pub(crate) async fn named(s: &Shared, place: Option<&Place>, model: Option<&str>) -> String {
  match model {
    None | Some("default") => default_model(s, place).await,
    Some("quick") => quick_model(s, place).await,
    Some(m) => m.to_owned(),
  }
}

/// The model of the node's own housekeeping (a title, a digest, a memory
/// gist) for `place`: the caller's `configured` one (a role's name or
/// `provider/model`), else the utility model. Only here does `utility`
/// name a model: no thread is picked or spawned on it (`named`).
pub(crate) async fn housekeeping(
  s: &Shared,
  place: Option<&Place>,
  configured: Option<&str>,
) -> String {
  match configured {
    None | Some("utility") => utility_model(s).await,
    m => named(s, place, m).await,
  }
}

/// The model a turn of `thread` runs on here when none is picked for it
/// (design §2.7, "A thread's model"): the one chosen for it, else the one
/// it last ran on, when this node runs that model's provider (a thread
/// that ran on a provider this node lacks runs on its default here, said
/// in the log); `None`: the default.
pub(crate) async fn thread_own(s: &Shared, thread: &stitch_records::RecordId) -> Option<String> {
  let (chosen, last) = {
    let index = s.state().index.lock().expect("index lock");
    match crate::meta::chosen_model(&index, thread) {
      Some(m) => (Some(m), None),
      None => (None, crate::meta::last_ran_model(&index, thread)),
    }
  };
  if chosen.is_some() {
    return chosen;
  }
  let last = last?;
  if crate::mobile::small_model(&last) || runnable(s, &last).await {
    Some(last)
  } else {
    eprintln!("thread {thread}: it last ran on {last}, which this node does not run: its default");
    None
  }
}

/// Shared resolution for a chat and its clients. Only deliberate choices
/// are stored on a thread; merely displaying a default must never pin it,
/// but a thread that ran keeps the model it last ran on (`thread_own`).
pub(crate) async fn chat_model(
  s: &Shared,
  thread: Option<&stitch_records::RecordId>,
  place: &Place,
  model: Option<&str>,
) -> String {
  let inherited = match thread {
    Some(t) if model.is_none() => thread_own(s, t).await,
    _ => None,
  };
  match (model, inherited.as_deref()) {
    // No model of its own yet, or a role picked for it now: the next of
    // that role's pool, shown and not taken (the turn that starts draws
    // it). An alias a thread kept from before follows its role (`named`).
    (None, None) => peek(s, Some(place), "default", Lane::Interactive).await,
    (Some(role @ ("default" | "quick")), _) => peek(s, Some(place), role, Lane::Interactive).await,
    (m, own) => named(s, Some(place), m.or(own)).await,
  }
}

// ---------------------------------------------------------------------
// Pools (design §2.7, "Pools"): a role may hold several models, drawn in
// turn by new threads (`modelbag`).

pub(crate) use crate::modelbag::Lane;

/// The synced models of `role`: its `models` list, else its one `model`.
fn synced_pool(s: &Shared, role: &str) -> Vec<String> {
  let Some((f, _)) =
    standing(&s.state().index.lock().expect("index lock"), CHOICE, "role").remove(role)
  else {
    return Vec::new();
  };
  let list: Vec<String> = f
    .get("models")
    .and_then(Value::as_array)
    .map(|l| {
      l.iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
    })
    .unwrap_or_default();
  if list.is_empty() {
    f.get("model")
      .and_then(Value::as_str)
      .map(str::to_owned)
      .into_iter()
      .collect()
  } else {
    list
  }
}

/// The pool of `role` (`default` or `quick`) for `place`: the models a new
/// thread there draws from, those this node runs. One model unless the
/// synced choice lists several and neither the place nor this node's
/// `config.toml` sets its own (each sets one); never empty.
pub(crate) async fn pool(s: &Shared, place: Option<&Place>, role: &str) -> Vec<String> {
  let one = || async {
    vec![match role {
      "quick" => quick_model(s, place).await,
      _ => default_model(s, place).await,
    }]
  };
  let own = place.is_some_and(|p| {
    let models = s.place_files(p).settings.models;
    match role {
      "quick" => models.quick.is_some(),
      _ => models.default.is_some(),
    }
  });
  if own || node_own(s, role).is_some() {
    return one().await;
  }
  let listed = synced_pool(s, role);
  if listed.len() < 2 {
    return one().await;
  }
  // Those this node runs: signed in to the provider, and not missing
  // from a model list of it this node already holds (none is fetched for
  // this, and no list is no reason to skip: a new chat must not wait on
  // one, nor an outage empty the pool).
  let mut out: Vec<String> = Vec::new();
  for m in listed {
    if !out.contains(&m) && runnable(s, &m).await && !known_unlisted(s, &m) {
      out.push(m);
    }
  }
  if !out.is_empty() {
    return out;
  }
  // None of them runs here: this node's own default (its `config.toml`'s,
  // else the built-in one of a provider it is signed in to, which a held
  // list is checked for too), never the list's first again, which was
  // just found not to run; and the quick model beside it.
  let default = node_default(s).await.0;
  vec![match role {
    "quick" => quick_fallback(s, &default, false).await.0,
    _ => default,
  }]
}

/// Whether a model list this node holds of `model`'s provider lacks it.
fn known_unlisted(s: &Shared, model: &str) -> bool {
  let (provider, name) = model.split_once('/').unwrap_or((model, ""));
  match s.models.try_lock() {
    Ok(cached) => cached
      .get(provider)
      .is_some_and(|(_, ids)| !ids.is_empty() && !ids.iter().any(|i| i == name)),
    Err(_) => false,
  }
}

/// The model the next new thread of `lane` draws for `role` in `place`,
/// not taken: what a client shows before a chat starts.
pub(crate) async fn peek(s: &Shared, place: Option<&Place>, role: &str, lane: Lane) -> String {
  let pool = pool(s, place, role).await;
  if pool.len() < 2 {
    return pool.into_iter().next().unwrap_or_default();
  }
  crate::modelbag::with(&s.data, role, lane, |bag, pick| bag.peek(&pool, pick))
    .unwrap_or_else(|| pool[0].clone())
}

/// Draws the model of a new thread of `lane` for `role` in `place`.
pub(crate) async fn draw(s: &Shared, place: Option<&Place>, role: &str, lane: Lane) -> String {
  let pool = pool(s, place, role).await;
  if pool.len() < 2 {
    return pool.into_iter().next().unwrap_or_default();
  }
  crate::modelbag::with(&s.data, role, lane, |bag, pick| {
    bag.draw(&pool, &|_| true, pick)
  })
  .unwrap_or_else(|| pool[0].clone())
}

/// A model as an agent's or a schedule's new thread gets it: a role's
/// name (or none: the default) draws from its pool; else the model named.
pub(crate) async fn drawn(s: &Shared, place: Option<&Place>, model: Option<&str>) -> String {
  match model {
    None | Some("default") => draw(s, place, "default", Lane::Delegated).await,
    Some("quick") => draw(s, place, "quick", Lane::Delegated).await,
    Some(m) => m.to_owned(),
  }
}

/// A model the user's client picked for a thread with a message (a
/// `send`, an interjection): a role's name draws from its pool, as a new
/// chat on it would, and the model drawn is the thread's (never the name:
/// only a pick moves a thread, not its role changing); else the model.
pub(crate) async fn picked(s: &Shared, place: Option<&Place>, model: &str) -> String {
  match model {
    role @ ("default" | "quick") => draw(s, place, role, Lane::Interactive).await,
    m => m.to_owned(),
  }
}

/// Moves the user's bag of `role` on from the model shown (a reroll on a
/// chat not started); the one shown now.
pub(crate) async fn reroll(s: &Shared, place: Option<&Place>, role: &str) -> String {
  let pool = pool(s, place, role).await;
  if pool.len() < 2 {
    return pool.into_iter().next().unwrap_or_default();
  }
  crate::modelbag::with(&s.data, role, Lane::Interactive, |bag, pick| {
    bag.skip(&pool, pick);
    bag.peek(&pool, pick)
  })
  .unwrap_or_else(|| pool[0].clone())
}

/// A model's family, by its name whatever the provider that routes it
/// (`anthropic/claude-opus-5-5` and `openrouter/anthropic/claude-opus-5.5`
/// are both `claude`): the name's first word.
pub(crate) fn family(model: &str) -> &str {
  let name = model.rsplit('/').next().unwrap_or(model);
  name
    .split(|c: char| !c.is_ascii_alphabetic())
    .next()
    .unwrap_or(name)
}

/// What a spawn asking for `different` gets (an independent look): a
/// model of the default pool among `allowed` (the target node runs
/// it, the user's reservations let it), of another family than `own`, the
/// spawner's; else another model than `own` (`same-family`); else none,
/// the default there (`none-other`). With why it is less than asked.
pub(crate) async fn different(
  s: &Shared,
  place: Option<&Place>,
  own: &str,
  allowed: &[String],
) -> (Option<String>, Option<&'static str>) {
  let allowed = |m: &str| allowed.iter().any(|a| a == m);
  let pool = pool(s, place, "default").await;
  let take = |fits: &dyn Fn(&str) -> bool| {
    if pool.len() < 2 {
      return pool.first().filter(|m| fits(m)).cloned();
    }
    crate::modelbag::with(&s.data, "default", Lane::Delegated, |bag, pick| {
      bag.draw(&pool, fits, pick)
    })
  };
  if let Some(m) = take(&|m| allowed(m) && family(m) != family(own)) {
    return (Some(m), None);
  }
  if let Some(m) = take(&|m| allowed(m) && m != own) {
    return (Some(m), Some("same-family"));
  }
  (None, Some("none-other"))
}

/// Best-effort effective model for a peer that could not answer
/// `Question::EffectiveModel` (offline, or an older build): explicit pick,
/// thread choice, place settings, `peer_default` (from `Question::Runs` on an
/// older build), then synced choice — never this node's `config.toml`
/// `default_model`/`quick_model`.
pub(crate) fn remote_fallback(
  s: &Shared,
  thread: Option<&stitch_records::RecordId>,
  place: &Place,
  model: Option<&str>,
  peer_default: Option<&str>,
) -> String {
  let inherited =
    thread.and_then(|t| crate::meta::thread_model(&s.state().index.lock().expect("index lock"), t));
  let chosen_model = model.or(inherited.as_deref());
  let place_role = |role: &str| {
    let models = s.place_files(place).settings.models;
    match role {
      "quick" => models.quick,
      _ => models.default,
    }
  };
  let fallback_default = || {
    place_role("default")
      .or_else(|| peer_default.map(str::to_owned))
      .or_else(|| synced(s, "default"))
      .unwrap_or_else(|| crate::config::DEFAULT_MODEL.into())
  };
  match chosen_model {
    None | Some("default") => fallback_default(),
    Some("quick") => place_role("quick")
      .or_else(|| synced(s, "quick"))
      .unwrap_or_else(|| {
        let d = fallback_default();
        let settings = settings(s);
        pick_quick(&d, &|m| !reserved(&settings, m)).0
      }),
    Some(m) => m.to_owned(),
  }
}

// ---------------------------------------------------------------------
// The user's requests (`stitch model`).

/// What `Request::ModelSettings` takes: `action` `ls`; `set` or `rm` of a
/// pattern (`set` changes only the fields given: an empty `price` or
/// `note` clears it); `default` or `quick` (with `model`: sets it, with
/// `unset`: removes it, else says it).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
  pub action: String,
  #[serde(default)]
  pub pattern: Option<String>,
  #[serde(default)]
  pub price: Option<String>,
  #[serde(default)]
  pub note: Option<String>,
  #[serde(default)]
  pub reserved: Option<bool>,
  #[serde(default)]
  pub model: Option<String>,
  /// `default`, `quick`: more models, a pool with `model` (design §2.7).
  #[serde(default)]
  pub models: Vec<String>,
  /// `reroll`, `pool`: the role (default `default`).
  #[serde(default)]
  pub role: Option<String>,
  /// `reroll`, `pool`: the place (its name), else the one of `cwd`, as
  /// `Request::EffectiveModel` takes them; neither: no place's own.
  #[serde(default)]
  pub place: Option<String>,
  #[serde(default)]
  pub cwd: Option<String>,
  #[serde(default)]
  pub unset: bool,
  /// `ls`: the models of this node instead. `pool`, `reroll`: the node
  /// whose pool or bag it is (default: this one).
  #[serde(default)]
  pub node: Option<String>,
  /// `stats`: how far back to look (default 30).
  #[serde(default)]
  pub days: Option<u32>,
}

/// The other node a `pool` or `reroll` is for (`node`: the one the chat
/// will run on, as `Request::EffectiveModel` names it), asked there; none:
/// this one.
fn role_peer<'a>(s: &Shared, input: &'a Input) -> Option<&'a str> {
  input
    .node
    .as_deref()
    .filter(|n| !n.is_empty() && *n != "here" && *n != s.state().node.as_str())
}

/// The place a `pool` or `reroll` is for: the one named, else the
/// directory's (so a client in a project's checkout rerolls what its chat
/// there draws from), else none.
fn role_place(s: &Shared, input: &Input) -> Result<Option<Place>> {
  Ok(
    match (
      input.place.as_deref().filter(|p| !p.is_empty()),
      input.cwd.as_deref().filter(|c| !c.is_empty()),
    ) {
      (Some(p), _) => Some(s.place_named(p)?.1),
      (None, Some(cwd)) => Some(s.place_of_dir(Some(cwd)).0),
      (None, None) => None,
    },
  )
}

/// Acts on the user's models; what to print.
pub(crate) async fn request(s: &Arc<Shared>, input: Input) -> Result<Vec<String>> {
  let pattern = || {
    input
      .pattern
      .clone()
      .filter(|p| !p.trim().is_empty())
      .ok_or_else(|| Error::Config("which models: a pattern (`anthropic/claude-fable-*`)".into()))
  };
  let index = || s.state().index.lock().expect("index lock");
  match input.action.as_str() {
    // Local models (design §2.36): end the engine now; lift a quarantine.
    "local-unload" => {
      crate::local::manager(&s.data).unload().await;
      Ok(vec![
        "The local engine is ended (nothing is loaded).".into(),
      ])
    }
    "local-retry" => {
      let name = input
        .model
        .clone()
        .ok_or_else(|| Error::Config("which local model".into()))?;
      Ok(vec![if crate::local::manager(&s.data).retry(&name) {
        format!("local/{name}: its quarantine is lifted; the next request loads it.")
      } else {
        format!("local/{name} was not quarantined.")
      }])
    }
    "ls" => {
      let (models, problems, default) = crate::node::models_of(s, input.node.as_deref()).await?;
      let quick = shown(&quick_said(s, None).await);
      let utility = shown(&utility_said(s).await);
      let here = input
        .node
        .as_deref()
        .is_none_or(|n| n == s.state().node.as_str());
      let default = match default_said(s, None).await {
        d @ (_, true) if here && d.0 == default => shown(&d),
        _ => default,
      };
      let mut out: Vec<String> = render(
        &settings(s),
        &models,
        &problems,
        &default,
        &quick,
        &unmetered(s),
      )
      .lines()
      .map(str::to_owned)
      .collect();
      let at = out
        .iter()
        .position(|l| l.starts_with("quick:"))
        .map_or(out.len(), |i| i + 1);
      if here {
        // Another node's is not asked for (nor is its quick model).
        out.insert(at, format!("utility: {utility}"));
        // A role with several models: what new threads here draw from.
        for (i, role) in ["quick", "default"].into_iter().enumerate() {
          let pool = pool(s, None, role).await;
          if pool.len() > 1 {
            out.insert(
              at - i,
              format!(
                "{role} pool: {} (each new thread draws one in turn)",
                pool.join(", ")
              ),
            );
          }
        }
        for role in ["default", "quick", "utility"] {
          if let Some(m) = node_own(s, role) {
            out.push(format!(
              "this node's {role}: {m} ({role}_model in config.toml, over every node's)"
            ));
          }
        }
      }
      let choices = standing(&index(), CHOICE, "role");
      let patterns = standing(&index(), SETTING, "pattern");
      out.push(String::new());
      if choices.is_empty() && patterns.is_empty() {
        out.push(
          "nothing set: stitch model default|quick|utility <provider/model>, stitch model set <pattern> \
           --reserved"
            .into(),
        );
      } else {
        out.push("set for every node:".into());
        for (role, (f, node)) in choices {
          let pool = synced_pool(s, &role).join(", ");
          let m = if pool.is_empty() {
            f.get("model").and_then(Value::as_str).unwrap_or("")
          } else {
            &pool
          };
          out.push(format!("  {role}: {m}  (set on {node})"));
        }
        for (p, (f, node)) in patterns {
          out.push(format!(
            "  {p}  {}  (set on {node})",
            said(&settings_of(&f))
          ));
        }
      }
      Ok(out)
    }
    "set" => {
      let pattern = pattern()?;
      let mut now = standing(&index(), SETTING, "pattern")
        .remove(&pattern)
        .map(|(f, _)| settings_of(&f))
        .unwrap_or_default();
      if let Some(p) = &input.price {
        now.price = Some(p.clone()).filter(|p| !p.is_empty());
      }
      if let Some(n) = &input.note {
        now.note = Some(n.clone()).filter(|n| !n.is_empty());
      }
      if let Some(r) = input.reserved {
        now.reserved = r.then_some(true);
      }
      publish_setting(s, &pattern, Some(&now))?;
      Ok(vec![format!("{pattern}: {}", said(&now))])
    }
    "rm" => {
      let pattern = pattern()?;
      if !standing(&index(), SETTING, "pattern").contains_key(&pattern) {
        return Err(Error::Config(format!("no model settings for `{pattern}`")));
      }
      publish_setting(s, &pattern, None)?;
      Ok(vec![format!("{pattern}: removed")])
    }
    role @ ("default" | "quick" | "utility") => {
      if input.unset {
        if synced(s, role).is_none() {
          return Err(Error::Config(format!("no {role} model set")));
        }
        publish_choice(s, role, None)?;
        return Ok(vec![format!(
          "{role}: unset (now {})",
          if role == "quick" {
            shown(&quick_said(s, None).await)
          } else if role == "utility" {
            shown(&utility_said(s).await)
          } else {
            shown(&default_said(s, None).await)
          }
        )]);
      }
      let mut asked: Vec<String> = Vec::new();
      for m in input.model.iter().chain(&input.models) {
        let m = m.trim();
        if !m.is_empty() && !asked.iter().any(|a| a == m) {
          asked.push(m.to_owned());
        }
      }
      match asked.first().map(|_| asked.join(", ")) {
        Some(m) => {
          if let Some(bad) = asked.iter().find(|m| !m.contains('/')) {
            return Err(Error::Config(format!(
              "`{bad}`: name a model as provider/model"
            )));
          }
          if asked.len() > 1 && role == "utility" {
            return Err(Error::Config(
              "the utility model is one model: no thread draws it".into(),
            ));
          }
          publish_choice(s, role, Some(&asked))?;
          let mut out = vec![if asked.len() > 1 {
            format!("{role}: {m} (every node; each new thread draws one in turn)")
          } else {
            format!("{role}: {m} (every node)")
          }];
          if let Some(own) = node_own(s, role) {
            out.push(format!(
              "this node keeps its own: {own} ({role}_model in config.toml)"
            ));
          }
          Ok(out)
        }
        None => Ok(vec![match (
          node_own(s, role),
          Some(synced_pool(s, role).join(", ")).filter(|p| !p.is_empty()),
        ) {
          (Some(own), every) => format!(
            "{role}: {own} (this node's config.toml; every node: {})",
            every.as_deref().unwrap_or("none set")
          ),
          (None, Some(m)) => format!("{role}: {m}"),
          (None, None) if role == "quick" => {
            format!("quick: none set ({})", shown(&quick_said(s, None).await))
          }
          (None, None) if role == "utility" => {
            format!("utility: none set ({})", shown(&utility_said(s).await))
          }
          (None, None) => format!(
            "default: none set (this node's, {})",
            shown(&node_default(s).await)
          ),
        }]),
      }
    }
    "stats" => {
      let days = input.days.unwrap_or(30);
      if days == 0 {
        return Err(Error::Config("days must be at least 1".into()));
      }
      let (rows, chats) = {
        let index = index();
        (stat_rows(&index, days)?, chat_rows(&index, days)?)
      };
      let mut out = stats_lines(&rows, days);
      out.extend(chats_lines(&chats, days));
      Ok(out)
    }
    // The reserved ones among a node's models, a JSON `Reserved` a line,
    // for a picker to mark.
    "reserved" => {
      let (models, _, _) = crate::node::models_of(s, input.node.as_deref()).await?;
      let settings = settings(s);
      Ok(
        models
          .iter()
          .filter_map(|m| reservation(&settings, &models, m))
          .map(|r| serde_json::to_string(&r).unwrap_or_default())
          .collect(),
      )
    }
    // The models a new thread of `role` draws from here (one: no drawing).
    "pool" => {
      let role = input.role.as_deref().unwrap_or("default");
      if !ALIASES.contains(&role) {
        return Err(Error::Config(format!("no role `{role}`: default or quick")));
      }
      if let Some(peer) = role_peer(s, &input) {
        return crate::elsewhere::model_role(s, peer, "pool", role, input.place.as_deref()).await;
      }
      let place = role_place(s, &input)?;
      Ok(pool(s, place.as_ref(), role).await)
    }
    // A chat not started is shown the next model of its role's pool:
    // moves on to another (the user's bag here), and says it.
    "reroll" => {
      let role = input.role.as_deref().unwrap_or("default");
      if !ALIASES.contains(&role) {
        return Err(Error::Config(format!("no role `{role}`: default or quick")));
      }
      if let Some(peer) = role_peer(s, &input) {
        return crate::elsewhere::model_role(s, peer, "reroll", role, input.place.as_deref()).await;
      }
      let place = role_place(s, &input)?;
      Ok(vec![reroll(s, place.as_ref(), role).await])
    }
    other => Err(Error::Config(format!(
      "no action `{other}`: ls, stats, set, rm, default, quick or utility"
    ))),
  }
}

/// A spawned thread, for `stats`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StatRow {
  pub selection: String,
  pub model: String,
  pub parent_model: String,
  /// `None`: it never ran.
  pub work: Option<stitch_store::Work>,
}

/// The threads other threads spawned in the last `days` days.
fn stat_rows(index: &Index, days: u32) -> Result<Vec<StatRow>> {
  let since = jiff::Timestamp::now()
    .checked_sub(jiff::SignedDuration::from_hours(24 * i64::from(days)))
    .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
  let mut rows = Vec::new();
  for r in index.records(Some(stitch_records::kinds::THREAD))? {
    if r.created < since {
      continue;
    }
    // A room's participants are spawned by nobody's choice of model, and
    // a compacted continuation is its thread again.
    let field = |k: &str| {
      r.fields
        .get(k)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    };
    if r.fields.get("in_room").is_some() || r.fields.get("compacted").is_some() {
      continue;
    }
    let Some(parent) = index
      .edges_from(&r.id)?
      .into_iter()
      .find(|e| e.rel == "spawned-by")
    else {
      continue;
    };
    // What the spawn wrote, as it was then; a thread from before is read
    // from what it and its spawner run on now.
    let selection = match (field("selection"), field("selection_fallback")) {
      (Some(sel), Some(why)) => format!("{sel} (default: {why})"),
      (Some(sel), None) => sel.to_owned(),
      (None, _) => "(unrecorded)".to_owned(),
    };
    rows.push(StatRow {
      selection,
      model: field("model")
        .filter(|m| !ALIASES.contains(m))
        .map(str::to_owned)
        .or_else(|| crate::meta::thread_model(index, &r.id))
        .unwrap_or_else(|| "(none)".into()),
      parent_model: field("parent_model")
        .map(str::to_owned)
        .or_else(|| crate::meta::thread_model(index, &parent.dst.id))
        .unwrap_or_else(|| "(none)".into()),
      work: index.thread_work(&r.id)?,
    });
  }
  Ok(rows)
}

/// Output tokens as `1.2M`, `340k` or `512`.
fn tokens_said(n: u64) -> String {
  if n >= 1_000_000 {
    format!("{:.1}M", n as f64 / 1e6)
  } else if n >= 1000 {
    format!("{}k", (n as f64 / 1e3).round() as u64)
  } else {
    n.to_string()
  }
}

/// An elapsed time as `45s`, `2m` or `1h 05m`.
fn elapsed_said(ms: i64) -> String {
  let secs = (ms.max(0) / 1000) as u64;
  if secs < 60 {
    format!("{secs}s")
  } else if secs < 3600 {
    format!("{}m", secs / 60)
  } else {
    format!("{}h {:02}m", secs / 3600, secs % 3600 / 60)
  }
}

#[derive(Default)]
struct Tally {
  threads: usize,
  ran: usize,
  steps: u64,
  out: u64,
  usd: Option<f64>,
  elapsed: Vec<i64>,
}

impl Tally {
  fn add(&mut self, row: &StatRow) {
    self.threads += 1;
    if let Some(w) = &row.work {
      self.ran += 1;
      self.steps += w.steps;
      self.out += w.output_tokens;
      if let Some(u) = w.usd {
        *self.usd.get_or_insert(0.0) += u;
      }
      self.elapsed.push(w.last_at - w.first_at);
    }
  }

  fn avg_steps(&self) -> String {
    match self.ran {
      0 => "no steps".into(),
      n => format!(
        "avg {} steps",
        (self.steps as f64 / n as f64).round() as u64
      ),
    }
  }

  fn cost(&self) -> String {
    self.usd.map_or(String::new(), |u| format!("  ${u:.2}"))
  }

  fn median(&self) -> Option<i64> {
    let mut e = self.elapsed.clone();
    e.sort_unstable();
    match e.len() {
      0 => None,
      n if n % 2 == 1 => Some(e[n / 2]),
      n => Some((e[n / 2 - 1] + e[n / 2]) / 2),
    }
  }
}

/// Most lines of the by-model section.
const STATS_LINES: usize = 30;

/// `stats`' lines for the spawned threads `rows`.
pub(crate) fn stats_lines(rows: &[StatRow], days: u32) -> Vec<String> {
  if rows.is_empty() {
    return vec![format!("no spawned threads in the last {days} days")];
  }
  let mut total = Tally::default();
  let mut by_selection: BTreeMap<&str, Tally> = BTreeMap::new();
  let mut by_model: BTreeMap<(&str, &str, &str), Tally> = BTreeMap::new();
  for r in rows {
    total.add(r);
    by_selection.entry(&r.selection).or_default().add(r);
    by_model
      .entry((&r.selection, &r.model, &r.parent_model))
      .or_default()
      .add(r);
  }
  let mut out = vec![format!(
    "spawned threads, last {days} days: {} ({} ran)",
    total.threads, total.ran
  )];
  let mut sel: Vec<_> = by_selection.into_iter().collect();
  sel.sort_by(|a, b| b.1.threads.cmp(&a.1.threads).then(a.0.cmp(b.0)));
  let width = sel.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
  let count = sel.iter().map(|(_, t)| t.threads.to_string().len()).max();
  let count = count.unwrap_or(0);
  out.push("by selection:".into());
  for (k, t) in &sel {
    let pct = if total.out == 0 {
      0
    } else {
      (t.out as f64 * 100.0 / total.out as f64).round() as u64
    };
    out.push(format!(
      "  {k:<width$}  {:>count$}  {}  {} out ({pct}%){}",
      t.threads,
      t.avg_steps(),
      tokens_said(t.out),
      t.cost()
    ));
  }
  let mut models: Vec<_> = by_model.into_iter().collect();
  models.sort_by(|a, b| b.1.threads.cmp(&a.1.threads).then(a.0.cmp(&b.0)));
  let w0 = models.iter().map(|(k, _)| k.0.len()).max().unwrap_or(0);
  let w1 = models.iter().map(|(k, _)| k.1.len()).max().unwrap_or(0);
  let w2 = models.iter().map(|(k, _)| k.2.len() + 7).max().unwrap_or(0);
  let count = models
    .iter()
    .map(|(_, t)| t.threads.to_string().len())
    .max()
    .unwrap_or(0);
  out.push("by selection and model (parent's model):".into());
  for ((sel, model, parent), t) in models.iter().take(STATS_LINES) {
    let from = format!("(from {parent})");
    let median = t
      .median()
      .map_or(String::new(), |m| format!("  median {}", elapsed_said(m)));
    out.push(format!(
      "  {sel:<w0$}  {model:<w1$}  {from:<w2$}  {:>count$}  {}  {} out{}{median}",
      t.threads,
      t.avg_steps(),
      tokens_said(t.out),
      t.cost()
    ));
  }
  if models.len() > STATS_LINES {
    out.push(format!("… {} more", models.len() - STATS_LINES));
  }
  out
}

/// The user's chats of the last `days` days that ran: those no thread
/// spawned (nor a schedule, a room or an app started). `selection` is
/// `drawn` when the chat's role drew its model (a new chat with none
/// picked, or the role picked; design §2.7 "Pools"), `picked` when the
/// user named one, `(unrecorded)` for a chat from before; the model is the
/// one it started on, whatever it was switched to later; its work is its
/// whole chain of compacted continuations'.
fn chat_rows(index: &Index, days: u32) -> Result<Vec<StatRow>> {
  let since = jiff::Timestamp::now()
    .checked_sub(jiff::SignedDuration::from_hours(24 * i64::from(days)))
    .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
  let threads = index.records(Some(stitch_records::kinds::THREAD))?;
  // A thread's compacted continuation, by the thread it continues.
  let mut next: BTreeMap<String, stitch_records::RecordId> = BTreeMap::new();
  for r in &threads {
    if r.fields.get("compacted").is_some()
      && let Some(e) = index
        .edges_from(&r.id)?
        .into_iter()
        .find(|e| e.rel == "continues")
    {
      next.insert(e.dst.id.to_string(), r.id.clone());
    }
  }
  let mut rows = Vec::new();
  for r in &threads {
    let started_by_other = ["compacted", "in_room", "detached", "app", "room"]
      .iter()
      .any(|k| r.fields.get(*k).is_some());
    if r.created < since
      || started_by_other
      || index
        .edges_from(&r.id)?
        .iter()
        .any(|e| matches!(e.rel.as_str(), "spawned-by" | "scheduled-by" | "continues"))
    {
      continue;
    }
    let mut work: Option<stitch_store::Work> = None;
    let mut at = r.id.clone();
    let mut seen = std::collections::BTreeSet::new();
    while seen.insert(at.to_string()) {
      if let Some(w) = index.thread_work(&at)? {
        work = Some(match work {
          None => w,
          Some(a) => stitch_store::Work {
            steps: a.steps + w.steps,
            output_tokens: a.output_tokens + w.output_tokens,
            usd: match (a.usd, w.usd) {
              (None, None) => None,
              (x, y) => Some(x.unwrap_or(0.0) + y.unwrap_or(0.0)),
            },
            first_at: a.first_at.min(w.first_at),
            last_at: a.last_at.max(w.last_at),
          },
        });
      }
      match next.get(at.as_str()) {
        Some(n) => at = n.clone(),
        None => break,
      }
    }
    if work.is_none() {
      continue;
    }
    // What the chat wrote as it started; one from before wrote nothing,
    // and is read by the model its first thread runs on now.
    let chosen = index.current_user_value(&r.id, "selection")?;
    let said = |k: &str| {
      chosen
        .as_ref()
        .and_then(|v| v.value.get(k))
        .and_then(Value::as_str)
        .map(str::to_owned)
    };
    rows.push(StatRow {
      selection: match said("how").as_deref() {
        Some("explicit") => "picked",
        Some(_) => "drawn",
        None => "(unrecorded)",
      }
      .to_owned(),
      model: said("model")
        .or_else(|| crate::meta::thread_model(index, &r.id))
        .unwrap_or_else(|| "(none)".into()),
      parent_model: String::new(),
      work,
    });
  }
  Ok(rows)
}

/// The chats' part of the stats: by how the model was chosen and model.
pub(crate) fn chats_lines(rows: &[StatRow], days: u32) -> Vec<String> {
  if rows.is_empty() {
    return vec![format!("no chats in the last {days} days")];
  }
  let mut by: BTreeMap<(&str, &str), Tally> = BTreeMap::new();
  for r in rows {
    by.entry((&r.selection, &r.model)).or_default().add(r);
  }
  let mut groups: Vec<_> = by.into_iter().collect();
  groups.sort_by(|a, b| b.1.threads.cmp(&a.1.threads).then(a.0.cmp(&b.0)));
  let w1 = groups.iter().map(|(k, _)| k.1.len()).max().unwrap_or(0);
  let count = groups
    .iter()
    .map(|(_, t)| t.threads.to_string().len())
    .max()
    .unwrap_or(0);
  let mut out = vec![format!(
    "chats, last {days} days: {} (by the model each started on; drawn: its role's pool chose it; picked: named by the user)",
    rows.len()
  )];
  for ((sel, model), t) in groups.iter().take(STATS_LINES) {
    let median = t
      .median()
      .map_or(String::new(), |m| format!("  median {}", elapsed_said(m)));
    out.push(format!(
      "  {sel:<12}  {model:<w1$}  {:>count$}  {}  {} out{}{median}",
      t.threads,
      t.avg_steps(),
      tokens_said(t.out),
      t.cost()
    ));
  }
  if groups.len() > STATS_LINES {
    out.push(format!("… {} more", groups.len() - STATS_LINES));
  }
  out
}

/// Settings as a line.
fn said(s: &ModelSettings) -> String {
  let mut out = Vec::new();
  if s.reserved == Some(true) {
    out.push("reserved".to_owned());
  }
  if let Some(p) = &s.price {
    out.push(format!("price {p}"));
  }
  if let Some(n) = &s.note {
    out.push(format!("note \"{n}\""));
  }
  if out.is_empty() {
    "(nothing)".into()
  } else {
    out.join(", ")
  }
}

fn publish(s: &Shared, draft: Draft) -> Result<()> {
  let state = s.state();
  let home = state
    .home()
    .ok_or_else(|| Error::Config("no home workspace here".into()))?;
  home.publish(&state.node, draft)?;
  state.index.lock().expect("index lock").refresh(&home)?;
  Ok(())
}

/// Writes a pattern's settings (`None`: removed) for every node.
fn publish_setting(s: &Shared, pattern: &str, settings: Option<&ModelSettings>) -> Result<()> {
  let mut draft =
    Draft::new(SETTING, Author::user(s.state().node.clone()))?.field("pattern", pattern)?;
  match settings {
    None => {
      draft = draft
        .field("removed", true)?
        .body(format!("# Model settings of {pattern} removed\n"));
    }
    Some(set) => {
      if let Some(p) = &set.price {
        draft = draft.field("price", p.as_str())?;
      }
      if let Some(n) = &set.note {
        draft = draft.field("note", n.as_str())?;
      }
      if let Some(r) = set.reserved {
        draft = draft.field("reserved", r)?;
      }
      draft = draft.body(format!("# Model settings of {pattern}: {}\n", said(set)));
    }
  }
  publish(s, draft)
}

/// Writes the model of `role` (`None`: removed) for every node.
fn publish_choice(s: &Shared, role: &str, model: Option<&[String]>) -> Result<()> {
  let mut draft = Draft::new(CHOICE, Author::user(s.state().node.clone()))?.field("role", role)?;
  draft = match model {
    // A pool: `models`, with `model` its first for a node that reads only
    // that (it then runs every thread on the first).
    Some(pool) if pool.len() > 1 => draft
      .field("model", pool[0].as_str())?
      .field("models", pool.to_vec())?
      .body(format!("# The {role} models: {}\n", pool.join(", "))),
    Some(pool) => {
      let m = pool.first().map(String::as_str).unwrap_or_default();
      draft
        .field("model", m)?
        .body(format!("# The {role} model: {m}\n"))
    }
    None => draft
      .field("removed", true)?
      .body(format!("# The {role} model unset\n")),
  };
  publish(s, draft)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(
    sel: &str,
    model: &str,
    parent: &str,
    work: Option<(u64, u64, Option<f64>, i64)>,
  ) -> StatRow {
    StatRow {
      selection: sel.into(),
      model: model.into(),
      parent_model: parent.into(),
      work: work.map(|(steps, out, usd, ms)| stitch_store::Work {
        steps,
        output_tokens: out,
        usd,
        first_at: 1000,
        last_at: 1000 + ms,
      }),
    }
  }

  #[test]
  fn tokens_and_times_are_said_short() {
    assert_eq!(tokens_said(512), "512");
    assert_eq!(tokens_said(999), "999");
    assert_eq!(tokens_said(340_000), "340k");
    assert_eq!(tokens_said(1_200_000), "1.2M");
    assert_eq!(elapsed_said(45_000), "45s");
    assert_eq!(elapsed_said(120_000), "2m");
    assert_eq!(elapsed_said(3_900_000), "1h 05m");
    assert_eq!(elapsed_said(-5), "0s");
  }

  #[test]
  fn no_spawned_thread_is_one_line() {
    assert_eq!(
      stats_lines(&[], 7),
      vec!["no spawned threads in the last 7 days"]
    );
  }

  #[test]
  fn stats_group_sort_and_share() {
    let rows = [
      row("quick", "s", "o", Some((4, 100_000, Some(1.0), 60_000))),
      row("quick", "s", "o", Some((6, 100_000, Some(0.5), 180_000))),
      row("quick", "s", "o", None),
      row(
        "inherit",
        "o",
        "o",
        Some((70, 800_000, Some(8.0), 3_900_000)),
      ),
      row("explicit", "h", "o", Some((2, 0, None, 1000))),
    ];
    let l = stats_lines(&rows, 30);
    assert_eq!(l[0], "spawned threads, last 30 days: 5 (4 ran)");
    assert_eq!(l[1], "by selection:");
    assert_eq!(l[2], "  quick     3  avg 5 steps  200k out (20%)  $1.50");
    assert_eq!(l[3], "  explicit  1  avg 2 steps  0 out (0%)");
    assert_eq!(l[4], "  inherit   1  avg 70 steps  800k out (80%)  $8.00");
    assert_eq!(l.len(), 9, "{l:#?}");
  }

  #[test]
  fn stats_by_model_show_the_parent_and_the_median() {
    let rows = [
      row("quick", "s", "o", Some((4, 100, None, 60_000))),
      row("quick", "s", "o", Some((6, 100, None, 180_000))),
      row("quick", "s", "x", None),
    ];
    let l = stats_lines(&rows, 30);
    assert_eq!(l[3], "by selection and model (parent's model):");
    assert_eq!(
      l[4],
      "  quick  s  (from o)  2  avg 5 steps  200 out  median 2m"
    );
    assert_eq!(l[5], "  quick  s  (from x)  1  no steps  0 out");
  }

  #[test]
  fn the_model_section_is_capped() {
    let rows: Vec<_> = (0..35)
      .map(|i| row("quick", &format!("m{i:02}"), "o", None))
      .collect();
    let l = stats_lines(&rows, 30);
    // header, 2 for selection, section title, 30 lines, the rest
    assert_eq!(l.len(), 1 + 2 + 1 + 30 + 1);
    assert_eq!(l.last().unwrap(), "… 5 more");
  }

  #[test]
  fn a_model_is_named_by_its_own_words() {
    assert!(mentions("ask Fable about it", "anthropic/claude-fable-5-1"));
    assert!(mentions("run it on gpt-6-astra", "openai/gpt-6-astra"));
    assert!(mentions("use astra.", "openai/gpt-6-astra"));
    assert!(mentions("try argon", "gemini/gemini-4-argon"));
    assert!(!mentions(
      "a fabled bug in the claude 5 code",
      "anthropic/claude-fable-5-1"
    ));
    assert!(!mentions("use gemini pro", "gemini/gemini-4-argon"));
    assert!(!mentions("gpt 6 please", "openai/gpt-6-astra"));
  }

  #[test]
  fn a_reserved_route_is_asked_for_by_its_provider_too() {
    let api = "gemini/gemini-4-neon";
    let models: Vec<String> = [
      "gemini/gemini-4-neon",
      "antigravity/gemini-4-neon",
      "gemini/gemini-4-argon",
      "antigravity/gemini-pro-orchestrator-argon",
    ]
    .map(String::from)
    .to_vec();
    let mut settings = BTreeMap::new();
    settings.insert(
      api.to_owned(),
      ModelSettings {
        reserved: Some(true),
        ..Default::default()
      },
    );
    let others = other_routes(&settings, &models, api);
    assert_eq!(others, vec!["antigravity".to_owned()]);
    let plans = vec!["antigravity".to_owned()];
    // Its ID, its provider, or the API key ask for it.
    assert!(asks_for(
      "spawn on gemini/gemini-4-neon",
      api,
      &others,
      &plans
    ));
    assert!(asks_for(
      "use neon through the API key",
      api,
      &others,
      &plans
    ));
    assert!(asks_for("neon via gemini/", api, &others, &plans));
    // A bare name, or another route's, does not.
    assert!(!asks_for("spawn it on neon", api, &others, &plans));
    assert!(!asks_for("use gemini neon", api, &others, &plans));
    assert!(!asks_for("antigravity neon please", api, &others, &plans));
    assert!(!asks_for("neon on agy", api, &others, &plans));
    // Nor does the API key ask for the plan's route, were it reserved.
    assert!(!asks_for(
      "neon with the api key",
      "antigravity/gemini-4-neon",
      &["gemini".to_owned()],
      &plans
    ));
    // With no other route, the name alone asks, as before.
    assert!(other_routes(&settings, &models, "gemini/gemini-4-argon").is_empty());
    assert!(asks_for("try argon", "gemini/gemini-4-argon", &[], &plans));
    // What the user is told, before they confirm it (a room's participant).
    let r = reservation(&settings, &models, api).unwrap();
    assert_eq!(r.instead.as_deref(), Some("antigravity/gemini-4-neon"));
    let said = reserved_refusal(&[r]);
    assert!(said.starts_with(RESERVED_REFUSAL), "{said}");
    assert!(said.contains("antigravity/gemini-4-neon"), "{said}");
    assert_eq!(
      reservation(&settings, &models, "antigravity/gemini-4-neon"),
      None
    );
    // A reserved other route is no alternative.
    settings.insert(
      "antigravity/*".to_owned(),
      ModelSettings {
        reserved: Some(true),
        ..Default::default()
      },
    );
    assert!(other_routes(&settings, &models, api).is_empty());
  }

  #[test]
  fn settings_merge_from_the_most_specific_pattern() {
    let mut config = BTreeMap::new();
    config.insert(
      "anthropic/claude-fable-*".into(),
      ModelSettings {
        reserved: Some(true),
        ..Default::default()
      },
    );
    config.insert(
      "anthropic/claude-fable-5-1".into(),
      ModelSettings {
        note: Some("newest".into()),
        ..Default::default()
      },
    );
    assert!(reserved(&config, "anthropic/claude-fable-5-1"));
    assert!(reserved(&config, "anthropic/claude-fable-5"));
    assert!(!reserved(&config, "anthropic/claude-opus-5-5"));
    let models = ["anthropic/claude-fable-5-1", "anthropic/claude-haiku-5-5"].map(String::from);
    let out = render(
      &config,
      &models,
      &[],
      "anthropic/claude-opus-5-5",
      "anthropic/claude-sonnet-5-5",
      &[],
    );
    assert!(out.starts_with(
      "default: anthropic/claude-opus-5-5\nquick: anthropic/claude-sonnet-5-5 (spawn with \
       model \"quick\")\n"
    ));
    assert!(out.contains(
      "\nanthropic/claude-fable-5-1  10/50  (reserved: only when the user asks for it by \
       name)  (newest)\n"
    ));
    assert!(out.contains("\nanthropic/claude-haiku-5-5  0.1/0.5\n"));
  }

  /// An unmetered provider's models (Antigravity's) carry no list price
  /// matched by their name, though the same model elsewhere does; one the
  /// user set is still shown.
  #[test]
  fn an_unmetered_providers_models_show_no_list_price() {
    let mut settings = BTreeMap::new();
    settings.insert(
      "antigravity/claude-sonnet-5-5".to_owned(),
      ModelSettings {
        price: Some("1/1".into()),
        ..Default::default()
      },
    );
    let models = [
      "anthropic/claude-opus-5-5",
      "antigravity/claude-opus-5-5",
      "antigravity/claude-sonnet-5-5",
    ]
    .map(String::from);
    let out = render(
      &settings,
      &models,
      &[],
      "anthropic/claude-opus-5-5",
      "anthropic/claude-sonnet-5-5",
      &["antigravity".into()],
    );
    assert!(out.contains("\nanthropic/claude-opus-5-5  4/20\n"), "{out}");
    assert!(out.contains("\nantigravity/claude-opus-5-5\n"), "{out}");
    assert!(
      out.contains("\nantigravity/claude-sonnet-5-5  1/1\n"),
      "{out}"
    );
  }

  #[test]
  fn a_routers_catalog_lists_the_models_in_use() {
    let mut models: Vec<String> = (0..150)
      .map(|i| format!("openrouter/vendor/model-{i}"))
      .collect();
    models.push("anthropic/claude-haiku-5-5".into());
    let mut settings = BTreeMap::new();
    settings.insert(
      "openrouter/vendor/model-7".to_owned(),
      ModelSettings {
        note: Some("cheap".into()),
        ..Default::default()
      },
    );
    let out = render(
      &settings,
      &models,
      &[],
      "openrouter/vendor/model-3 (built-in)",
      "openrouter/vendor/model-4",
      &[],
    );
    let listed: Vec<&str> = out
      .lines()
      .filter(|l| l.starts_with("openrouter/") || l.starts_with("anthropic/"))
      .collect();
    assert_eq!(
      listed,
      [
        "openrouter/vendor/model-3",
        "openrouter/vendor/model-4",
        "openrouter/vendor/model-7  (cheap)",
        "anthropic/claude-haiku-5-5  0.1/0.5",
      ]
    );
    assert!(out.contains(
      "\nopenrouter: 147 more models, not listed here; any of its model IDs works as \
       openrouter/<id>\n"
    ));
  }

  fn always(_: &str) -> bool {
    true
  }

  fn pick(billing: &[(&str, &str)]) -> (String, String) {
    let d = pick_default(billing, &always).unwrap_or_else(|| crate::config::DEFAULT_MODEL.into());
    let q = pick_quick(&d, &always).0;
    (d, q)
  }

  #[test]
  fn antigravity_is_the_last_subscription_and_before_any_key() {
    let pair = (
      "antigravity/gemini-4-hydrogen".to_owned(),
      "antigravity/gemini-3.8-flash".to_owned(),
    );
    assert_eq!(pick(&[("antigravity", "subscription")]), pair);
    assert_eq!(
      pick(&[("anthropic", "API key"), ("antigravity", "subscription")]),
      pair
    );
    let both = [("openai", "subscription"), ("antigravity", "subscription")];
    assert_eq!(pick(&both).0, "openai/gpt-5.6-sol");
    // A list already held without the model: skipped.
    let listed = |m: &str| m != "antigravity/gemini-4-hydrogen";
    let billing = [("antigravity", "subscription"), ("gemini", "API key")];
    assert_eq!(
      pick_default(&billing, &listed).unwrap(),
      "gemini/gemini-3.1-pro-preview"
    );
  }

  #[test]
  fn an_openai_key_alone_gives_the_openai_pair() {
    let (d, q) = pick(&[("openai", "API key")]);
    assert_eq!(
      (d.as_str(), q.as_str()),
      ("openai/gpt-5.6-sol", "openai/gpt-5.6-sol")
    );
  }

  #[test]
  fn subscriptions_come_before_keys_then_the_fixed_order() {
    let both = [("anthropic", "subscription"), ("openai", "subscription")];
    assert_eq!(pick(&both).0, "anthropic/claude-opus-5-6");
    assert_eq!(pick(&both).1, "anthropic/claude-sonnet-5-6");
    let mixed = [("anthropic", "API key"), ("openai", "subscription")];
    assert_eq!(pick(&mixed).0, "openai/gpt-5.6-sol");
    let keys = [("deepseek", "API key"), ("gemini", "API key")];
    assert_eq!(
      pick(&keys),
      (
        "gemini/gemini-3.1-pro-preview".into(),
        "gemini/gemini-3.5-flash".into()
      )
    );
    // OpenRouter last, with Claude's pair by its IDs there.
    let keys = [("openrouter", "API key"), ("deepseek", "API key")];
    assert_eq!(pick(&keys).0, "deepseek/deepseek-v4-pro");
    assert_eq!(
      pick(&[("openrouter", "API key")]),
      (
        "openrouter/anthropic/claude-opus-5.6".into(),
        "openrouter/anthropic/claude-sonnet-5.6".into()
      )
    );
  }

  #[test]
  fn a_reserved_or_unlisted_model_is_skipped() {
    let mut settings = BTreeMap::new();
    settings.insert(
      "anthropic/claude-opus-*".to_owned(),
      ModelSettings {
        reserved: Some(true),
        ..Default::default()
      },
    );
    let ok = |m: &str| !reserved(&settings, m);
    let billing = [("anthropic", "subscription"), ("openai", "API key")];
    assert_eq!(pick_default(&billing, &ok).unwrap(), "openai/gpt-5.6-sol");
    let (q, table) = pick_quick("anthropic/claude-opus-5-6", &|m| {
      m != "anthropic/claude-sonnet-5-6"
    });
    assert_eq!((q.as_str(), table), ("anthropic/claude-opus-5-6", false));
  }

  #[test]
  fn a_gemini_key_alone_picks_models_the_real_gemini_list_has() {
    // Gemini's list (2026-11-03): no `gemini-3.1-pro`, no `gemini-3-flash`.
    let listed = [
      "gemini-3.1-pro-preview",
      "gemini-3-flash-preview",
      "gemini-3.5-flash",
      "gemini-3.6-flash",
      "gemini-pro-latest",
      "gemini-flash-latest",
    ];
    let in_list = |m: &str| {
      m.strip_prefix("gemini/")
        .is_some_and(|id| listed.contains(&id))
    };
    let d = pick_default(&[("gemini", "API key")], &in_list).unwrap();
    assert_eq!(d, "gemini/gemini-3.1-pro-preview");
    assert_eq!(
      pick_quick(&d, &in_list),
      ("gemini/gemini-3.5-flash".into(), true)
    );
  }

  #[test]
  fn nothing_configured_is_the_built_in_default() {
    assert_eq!(
      pick(&[("anthropic", "none")]).0,
      crate::config::DEFAULT_MODEL
    );
    assert_eq!(pick(&[]).0, crate::config::DEFAULT_MODEL);
  }

  #[test]
  fn an_explicit_default_gets_its_providers_quick() {
    let (q, table) = pick_quick("deepseek/deepseek-v4-pro", &always);
    assert_eq!((q.as_str(), table), ("deepseek/deepseek-flash", true));
    assert_eq!(pick_quick("ollama/x", &always).0, "ollama/x");
    // Only a provider's own table default gets the table quick.
    for other in ["anthropic/claude-haiku-5-5", "anthropic/claude-opus-5-5"] {
      assert_eq!(pick_quick(other, &always), (other.to_owned(), false));
    }
    assert_eq!(
      pick_quick("anthropic/claude-opus-5-6", &always).0,
      "anthropic/claude-sonnet-5-6"
    );
  }

  #[test]
  fn a_models_family_is_its_names_first_word() {
    assert_eq!(family("anthropic/claude-opus-5-6"), "claude");
    assert_eq!(family("openrouter/anthropic/claude-opus-5.6"), "claude");
    assert_eq!(family("antigravity/gemini-4-neon"), "gemini");
    assert_eq!(family("gemini/gemini-3.1-pro-preview"), "gemini");
    assert_eq!(family("openai/gpt-6.3-astra"), "gpt");
    assert_eq!(family("ollama/x"), "x");
  }

  #[test]
  fn the_utility_model_is_the_light_tier_else_quick() {
    let quick = "anthropic/claude-sonnet-5-5";
    assert_eq!(
      pick_utility("anthropic/claude-opus-5-5", quick, &always),
      ("anthropic/claude-haiku-5-5".to_owned(), true)
    );
    // A provider with no light tier.
    let q = "deepseek/deepseek-flash";
    assert_eq!(
      pick_utility("deepseek/deepseek-v4-pro", q, &always),
      (q.to_owned(), false)
    );
    // Any default of a provider with a light tier gets it.
    assert_eq!(
      pick_utility("anthropic/claude-sonnet-5-5", quick, &always),
      ("anthropic/claude-haiku-5-5".to_owned(), true)
    );
    // A provider the table does not know.
    assert_eq!(
      pick_utility("ollama/x", "ollama/x", &always),
      ("ollama/x".to_owned(), false)
    );
    // A light tier the provider's list lacks or the user reserved.
    assert_eq!(
      pick_utility("anthropic/claude-opus-5-5", quick, &|m| m
        != "anthropic/claude-haiku-5-5"),
      (quick.to_owned(), false)
    );
  }
}
