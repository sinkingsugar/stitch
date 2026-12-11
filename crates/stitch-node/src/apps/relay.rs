//! The web gateway relay (design §2.24, "Through a web gateway"): the web
//! client served by a public gateway that holds no secret of the user's,
//! talking to a node end to end encrypted through a WebSocket room the
//! gateway only forwards.
//!
//! The browser's page (served by the gateway) makes an ephemeral P-256 key
//! and a 16-byte pre-shared key, asks the gateway for a room, and shows a
//! QR code of `stitch://web-relay?g=<gateway>&r=<room>&t=<node ticket>&
//! k=<psk>&pk=<browser key>`. One of the user's devices scans it, chooses
//! a node and approves (`Request::WebRelayConnect`, as the user alone), on
//! that node or through the peer network (`Question::WebRelayConnect`).
//! The node then dials the gateway itself (TLS, the Mozilla roots, a
//! public address only: never a name that resolves to this machine, the
//! LAN or the link), joins the room as the node, and runs the handshake:
//!
//! 1. node → browser, plaintext: `{"v":1,"pk":"<node's ephemeral key>"}`;
//! 2. both derive the keys: ECDH P-256, the 32-byte secret and the psk as
//!    HKDF-SHA256's input, salted with the SHA-256 of the transcript
//!    (`stitch-relay-v1|gateway|room|pk_B|pk_N`), `n2b` and `b2n` keys for
//!    AES-256-GCM;
//! 3. node → browser, frame 0: `{"ready":true,"node":…,"session":{…}}`;
//! 4. browser → node, frame 0: `{"ack":true}`; then the approver hears the
//!    session.
//!
//! The gateway sees only who talks to whom and how much: the psk never
//! reaches it (it is in the QR code, which only the user's device reads),
//! so a gateway that swaps the keys in the middle fails the first frame.
//! Each frame is `[u64 BE counter][ciphertext and tag]`, the nonce
//! `0000 || counter`, the AAD `stitch-relay-v1|<dir>|<room>|<counter>`;
//! counters start at 0 in each direction and must follow one another
//! exactly: anything replayed, reordered, short, too large or forged ends
//! the connection.
//!
//! After the handshake the decrypted text frames are the web client's own
//! protocol (`apps::ws`), served as a remote browser's (`Peer::RemoteWeb`,
//! the same refusals, read-only, revocation and expiry), plus the relay's
//! `blob_get`, `blob_put` and `logout`. The session is in the same table as
//! the remote host's (`RemoteAuth`): listed by `WebSessions`, revoked by
//! `WebSessionRevoke`.
//!
//! The types, the link, the crypto and the peer question are on every
//! target (a phone approves); dialing the gateway is desktop-only.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};

use super::remote::{WebSessionInfo, clamp_ttl};
use crate::api::{Reply, Request};
use crate::node::{Question, Shared};
use crate::{Error, Result};

/// The scheme and host of a relay QR code.
pub const RELAY_URL_PREFIX: &str = "stitch://web-relay";
/// The protocol's label, first in the transcript and in every frame's AAD.
pub const PROTOCOL: &[u8] = b"stitch-relay-v1|";
/// The largest plaintext of a frame, either way.
pub const MAX_PLAINTEXT: usize = 20 << 20;
/// The largest blob taken or given through the relay (its base64 frame
/// must also fit in `MAX_PLAINTEXT`).
pub const MAX_BLOB: usize = 14 << 20;
/// Connecting to the gateway (DNS, TCP, TLS), and the handshake, each.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A relay question to another node: its connect and handshake included.
const PEER_TIMEOUT: Duration = Duration::from_secs(40);
/// Everything a connect takes on the node that dials: resolving, TCP, TLS,
/// the room and the handshake (under `PEER_TIMEOUT`, so an approver asking
/// through a peer hears the node's own answer).
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(30);
/// Gateways dialed and handshakes run at once, on a node.
pub const MAX_DIALS: usize = 8;

const B64U: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// What a relay QR code says.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WebRelayLink {
  /// The gateway's host, with an optional `:port`.
  pub gateway: String,
  /// The room: 32 lowercase hex digits.
  pub room: String,
  /// The node's ticket into the room: 32 lowercase hex digits.
  pub ticket: String,
  /// The pre-shared key: 16 bytes, base64url without padding.
  pub psk: String,
  /// The browser's P-256 key, uncompressed (65 bytes), base64url.
  pub browser_pk: String,
}

impl WebRelayLink {
  /// A relay QR code's text, read and checked.
  pub fn parse(text: &str) -> std::result::Result<WebRelayLink, String> {
    let u = url::Url::parse(text.trim()).map_err(|_| "not a relay link".to_owned())?;
    if u.scheme() != "stitch" || u.host_str() != Some("web-relay") {
      return Err(format!("not a relay link ({RELAY_URL_PREFIX}?…)"));
    }
    let (mut g, mut r, mut t, mut k, mut pk) = (None, None, None, None, None);
    for (key, v) in u.query_pairs() {
      let slot = match key.as_ref() {
        "g" => &mut g,
        "r" => &mut r,
        "t" => &mut t,
        "k" => &mut k,
        "pk" => &mut pk,
        _ => continue,
      };
      if slot.replace(v.into_owned()).is_some() {
        return Err(format!("the relay link says `{key}` twice"));
      }
    }
    let need =
      |v: Option<String>, what: &str| v.ok_or_else(|| format!("the relay link has no {what}"));
    let link = WebRelayLink {
      gateway: need(g, "gateway (g)")?,
      room: need(r, "room (r)")?,
      ticket: need(t, "ticket (t)")?,
      psk: need(k, "key (k)")?,
      browser_pk: need(pk, "browser key (pk)")?,
    };
    link.check()?;
    Ok(link)
  }

  /// The QR code's text.
  pub fn url(&self) -> String {
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    format!(
      "{RELAY_URL_PREFIX}?g={}&r={}&t={}&k={}&pk={}",
      enc(&self.gateway),
      enc(&self.room),
      enc(&self.ticket),
      enc(&self.psk),
      enc(&self.browser_pk)
    )
  }

  /// Every field's form.
  pub fn check(&self) -> std::result::Result<(), String> {
    check_gateway(&self.gateway)?;
    if !good_hex32(&self.room) {
      return Err("the relay's room is not 32 lowercase hex digits".into());
    }
    if !good_hex32(&self.ticket) {
      return Err("the relay's ticket is not 32 lowercase hex digits".into());
    }
    self.psk_bytes()?;
    self.browser_key()?;
    Ok(())
  }

  /// The pre-shared key's 16 bytes.
  pub fn psk_bytes(&self) -> std::result::Result<[u8; 16], String> {
    B64U
      .decode(self.psk.as_bytes())
      .ok()
      .and_then(|b| <[u8; 16]>::try_from(b).ok())
      .ok_or_else(|| "the relay's key is not 16 bytes of base64url".into())
  }

  /// The browser's public key: 65 bytes, uncompressed (`0x04 || X || Y`).
  pub fn browser_key(&self) -> std::result::Result<[u8; 65], String> {
    B64U
      .decode(self.browser_pk.as_bytes())
      .ok()
      .and_then(|b| <[u8; 65]>::try_from(b).ok())
      .filter(|b| b[0] == 0x04)
      .ok_or_else(|| "the browser's key is not an uncompressed P-256 key".into())
  }
}

/// 32 lowercase hex digits (16 bytes).
pub fn good_hex32(s: &str) -> bool {
  s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A gateway's host and port (443 by default), when it is a public HTTPS
/// host in its plain form: lowercase, no scheme, path, credentials or
/// spaces, a name of at least two labels (or an IPv4 address), never
/// `localhost` or a name under it.
pub fn check_gateway(g: &str) -> std::result::Result<(String, u16), String> {
  let bad = |why: &str| Err(format!("`{g}` is not a gateway's host: {why}"));
  if g.is_empty() {
    return bad("empty");
  }
  if g.len() > 260 {
    return bad("too long");
  }
  if g.contains("://") {
    return bad("no scheme");
  }
  if g.contains('/') || g.contains('\\') {
    return bad("no path");
  }
  if g.contains('@') {
    return bad("no credentials");
  }
  if g.chars().any(|c| c.is_whitespace() || c.is_control()) {
    return bad("no spaces");
  }
  let (host, port) = match g.rsplit_once(':') {
    Some((h, p)) => {
      // Digits only, no leading zero: one way to write each port.
      let port = Some(p)
        .filter(|p| !p.is_empty() && !p.starts_with('0') && p.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|p| p.parse::<u16>().ok());
      match port {
        Some(port) => (h, port),
        None => return bad("a port is 1 to 65535"),
      }
    }
    None => (g, 443),
  };
  if !host
    .bytes()
    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'))
  {
    return bad("lowercase letters, digits, dots and hyphens only");
  }
  if host == "localhost" || host.ends_with(".localhost") {
    return bad("not this machine");
  }
  let labels: Vec<&str> = host.split('.').collect();
  if labels.len() < 2 {
    return bad("a public name has a dot");
  }
  if labels
    .iter()
    .any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-'))
  {
    return bad("not a host name");
  }
  if host.len() > 253 {
    return bad("too long");
  }
  // An address is fine as such (it must still be public); a name that
  // only looks like one (`1.2.3`) is not.
  if labels.iter().all(|l| l.bytes().all(|b| b.is_ascii_digit()))
    && host.parse::<std::net::Ipv4Addr>().is_err()
  {
    return bad("not an address");
  }
  Ok((host.to_owned(), port))
}

/// Whether an address is on the public internet: never this machine, a
/// private, shared (CGNAT), link-local, documentation, benchmarking, AS112,
/// multicast, broadcast or reserved range (AS112's IPv6 sinks too), an IPv6 form of one (mapped,
/// compatible), nor an IPv6 transition range at all (NAT64, 6to4, Teredo:
/// where they lead is not the address's to say).
pub fn is_global(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(v4) => is_global_v4(v4),
    IpAddr::V6(v6) => {
      let s = v6.segments();
      let o = v6.octets();
      let embedded = |a: usize| std::net::Ipv4Addr::new(o[a], o[a + 1], o[a + 2], o[a + 3]);
      if v6.is_unspecified() || v6.is_loopback() {
        return false;
      }
      // ::ffff:a.b.c.d (mapped) and ::a.b.c.d (compatible, deprecated).
      if s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) {
        return s[5] == 0xffff && is_global_v4(embedded(12));
      }
      // 64:ff9b::/96 and 64:ff9b:1::/48 (NAT64), 2002::/16 (6to4): refused
      // whole, whatever IPv4 address they carry.
      if (s[0] == 0x64 && s[1] == 0xff9b) || s[0] == 0x2002 {
        return false;
      }
      // 2620:4f:8000::/48: AS112's IPv6 sinks.
      if s[0] == 0x2620 && s[1] == 0x004f && s[2] == 0x8000 {
        return false;
      }
      match s[0] {
        // fc00::/7 unique local, fe80::/10 link-local, fec0::/10 site-local.
        0xfc00..=0xfdff | 0xfe80..=0xffff => false,
        // 2001::/23 (2001::/32 Teredo, benchmarking, ORCHID…), 2001:db8::/32
        // (documentation).
        0x2001 if s[1] < 0x0200 || s[1] == 0x0db8 => false,
        // 100::/64 discard; 3fff::/20 documentation.
        0x0100 if s[1..4] == [0, 0, 0] => false,
        0x3fff if s[1] < 0x1000 => false,
        // Only the global unicast range is routed: 2000::/3.
        x => (0x2000..=0x3fff).contains(&x),
      }
    }
  }
}

fn is_global_v4(ip: std::net::Ipv4Addr) -> bool {
  let [a, b, c, _] = ip.octets();
  !(a == 0
    || a == 10
    || a == 127
    || (a == 100 && (64..128).contains(&b))
    || (a == 169 && b == 254)
    || (a == 172 && (16..32).contains(&b))
    || (a == 192 && b == 0 && c == 0)
    || (a == 192 && b == 0 && c == 2)
    || (a == 192 && b == 88 && c == 99)
    || (a == 192 && b == 168)
    // AS112: the sinks of reverse lookups for private ranges.
    || (a == 192 && b == 31 && c == 196)
    || (a == 192 && b == 52 && c == 193)
    || (a == 192 && b == 175 && c == 48)
    || (a == 198 && (18..20).contains(&b))
    || (a == 198 && b == 51 && c == 100)
    || (a == 203 && b == 0 && c == 113)
    || a >= 224)
}

/// The relay's cryptography: what the node and a browser compute alike
/// (the web client does it with WebCrypto, byte for byte).
pub mod crypto {
  use ring::{aead, agreement, digest, hkdf, rand};

  use super::{MAX_PLAINTEXT, PROTOCOL};

  /// Which way a frame goes.
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum Dir {
    /// Node to browser: `n2b`.
    NodeToBrowser,
    /// Browser to node: `b2n`.
    BrowserToNode,
  }

  impl Dir {
    pub fn label(self) -> &'static [u8] {
      match self {
        Dir::NodeToBrowser => b"n2b",
        Dir::BrowserToNode => b"b2n",
      }
    }
  }

  /// The two directions' AES-256-GCM keys.
  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct SessionKeys {
    pub n2b: [u8; 32],
    pub b2n: [u8; 32],
  }

  /// What both ends hash: `stitch-relay-v1|<gateway>|<room>|pk_B||pk_N`.
  pub fn transcript(gateway: &str, room: &str, pk_b: &[u8], pk_n: &[u8]) -> Vec<u8> {
    let mut t = Vec::with_capacity(PROTOCOL.len() + gateway.len() + room.len() + 2 + 130);
    t.extend_from_slice(PROTOCOL);
    t.extend_from_slice(gateway.as_bytes());
    t.push(b'|');
    t.extend_from_slice(room.as_bytes());
    t.push(b'|');
    t.extend_from_slice(pk_b);
    t.extend_from_slice(pk_n);
    t
  }

  struct Len32;

  impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
      32
    }
  }

  /// The session's keys: HKDF-SHA256 of `shared || psk`, salted with the
  /// SHA-256 of the transcript, expanded with `n2b` and `b2n`.
  pub fn derive(
    shared: &[u8],
    psk: &[u8],
    gateway: &str,
    room: &str,
    pk_b: &[u8],
    pk_n: &[u8],
  ) -> SessionKeys {
    let salt = digest::digest(&digest::SHA256, &transcript(gateway, room, pk_b, pk_n));
    let mut ikm = Vec::with_capacity(shared.len() + psk.len());
    ikm.extend_from_slice(shared);
    ikm.extend_from_slice(psk);
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt.as_ref()).extract(&ikm);
    let expand = |info: &[u8]| {
      let mut k = [0u8; 32];
      prk
        .expand(&[info], Len32)
        .and_then(|okm| okm.fill(&mut k))
        .expect("HKDF-SHA256 gives 32 bytes");
      k
    };
    SessionKeys {
      n2b: expand(b"n2b"),
      b2n: expand(b"b2n"),
    }
  }

  /// An ephemeral P-256 key and its public half (uncompressed, 65 bytes).
  pub struct Ephemeral {
    secret: agreement::EphemeralPrivateKey,
    pub public: [u8; 65],
  }

  /// A new ephemeral key.
  pub fn ephemeral() -> Result<Ephemeral, ring::error::Unspecified> {
    let rng = rand::SystemRandom::new();
    let secret = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)?;
    let public = secret.compute_public_key()?;
    let public: [u8; 65] = public
      .as_ref()
      .try_into()
      .map_err(|_| ring::error::Unspecified)?;
    Ok(Ephemeral { secret, public })
  }

  /// The raw ECDH secret (32 bytes) with the peer's public key, which must
  /// be a point of the curve.
  pub fn agree(mine: Ephemeral, theirs: &[u8]) -> Result<[u8; 32], ring::error::Unspecified> {
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, theirs);
    agreement::agree_ephemeral(mine.secret, &peer, |k| <[u8; 32]>::try_from(k))
      .map_err(|_| ring::error::Unspecified)?
      .map_err(|_| ring::error::Unspecified)
  }

  /// A frame's AAD: `stitch-relay-v1|<dir>|<room>|<counter BE>`.
  pub fn aad(dir: Dir, room: &str, counter: u64) -> Vec<u8> {
    let mut a = Vec::with_capacity(PROTOCOL.len() + 3 + 1 + room.len() + 1 + 8);
    a.extend_from_slice(PROTOCOL);
    a.extend_from_slice(dir.label());
    a.push(b'|');
    a.extend_from_slice(room.as_bytes());
    a.push(b'|');
    a.extend_from_slice(&counter.to_be_bytes());
    a
  }

  fn nonce(counter: u64) -> aead::Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    aead::Nonce::assume_unique_for_key(n)
  }

  /// Why a frame was refused.
  #[derive(Clone, Debug, PartialEq, Eq)]
  pub enum FrameError {
    /// Shorter than a counter and a tag.
    Short,
    /// More than `MAX_PLAINTEXT`.
    TooLarge,
    /// Not the next counter: replayed, reordered or dropped.
    Counter { expected: u64, got: u64 },
    /// The tag did not verify: forged, or not this session's key.
    Tag,
    /// The counter ran out, or an earlier frame failed.
    Closed,
  }

  impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      match self {
        FrameError::Short => write!(f, "a relay frame too short"),
        FrameError::TooLarge => write!(f, "a relay frame too large"),
        FrameError::Counter { expected, got } => {
          write!(f, "relay frame {got} where {expected} was due")
        }
        FrameError::Tag => write!(f, "a relay frame that does not verify"),
        FrameError::Closed => write!(f, "the relay's channel is closed"),
      }
    }
  }

  impl std::error::Error for FrameError {}

  fn key(k: &[u8; 32]) -> aead::LessSafeKey {
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, k).expect("a 32-byte key"))
  }

  /// One direction's sending side: frames numbered from 0.
  pub struct Sealer {
    key: aead::LessSafeKey,
    dir: Dir,
    room: String,
    next: Option<u64>,
  }

  impl Sealer {
    pub fn new(k: &[u8; 32], dir: Dir, room: &str) -> Sealer {
      Sealer {
        key: key(k),
        dir,
        room: room.to_owned(),
        next: Some(0),
      }
    }

    /// The next frame of `plaintext`.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, FrameError> {
      if plaintext.len() > MAX_PLAINTEXT {
        return Err(FrameError::TooLarge);
      }
      let counter = self.next.ok_or(FrameError::Closed)?;
      let mut frame = Vec::with_capacity(8 + plaintext.len() + aead::AES_256_GCM.tag_len());
      frame.extend_from_slice(&counter.to_be_bytes());
      let mut body = plaintext.to_vec();
      self
        .key
        .seal_in_place_append_tag(
          nonce(counter),
          aead::Aad::from(aad(self.dir, &self.room, counter)),
          &mut body,
        )
        .map_err(|_| FrameError::Closed)?;
      frame.extend_from_slice(&body);
      self.next = counter.checked_add(1);
      Ok(frame)
    }
  }

  /// One direction's receiving side: frames must come numbered 0, 1, 2…
  /// exactly; the first that does not closes it for good.
  pub struct Opener {
    key: aead::LessSafeKey,
    dir: Dir,
    room: String,
    next: Option<u64>,
  }

  impl Opener {
    pub fn new(k: &[u8; 32], dir: Dir, room: &str) -> Opener {
      Opener {
        key: key(k),
        dir,
        room: room.to_owned(),
        next: Some(0),
      }
    }

    /// The plaintext of the next frame.
    pub fn open(&mut self, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
      let r = self.open_inner(frame);
      if r.is_err() {
        self.next = None;
      }
      r
    }

    fn open_inner(&mut self, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
      let expected = self.next.ok_or(FrameError::Closed)?;
      let tag = aead::AES_256_GCM.tag_len();
      if frame.len() < 8 + tag {
        return Err(FrameError::Short);
      }
      if frame.len() - 8 - tag > MAX_PLAINTEXT {
        return Err(FrameError::TooLarge);
      }
      let got = u64::from_be_bytes(frame[..8].try_into().expect("8 bytes"));
      if got != expected {
        return Err(FrameError::Counter { expected, got });
      }
      let mut body = frame[8..].to_vec();
      let n = self
        .key
        .open_in_place(
          nonce(got),
          aead::Aad::from(aad(self.dir, &self.room, got)),
          &mut body,
        )
        .map_err(|_| FrameError::Tag)?
        .len();
      body.truncate(n);
      self.next = expected.checked_add(1);
      Ok(body)
    }
  }
}

// ---------------------------------------------------------------------------
// The local API and the peer question (every target).

/// `Request::WebRelayConnect`, from a client of this node (the user's
/// alone: `node.rs` checks).
pub(crate) async fn request(s: &Arc<Shared>, req: Request) -> Result<Reply> {
  let Request::WebRelayConnect {
    node,
    gateway,
    room,
    ticket,
    browser_pk,
    psk,
    ttl_secs,
    label,
    read_only,
  } = req
  else {
    return Err(Error::Config("not a relay request".into()));
  };
  let link = WebRelayLink {
    gateway,
    room,
    ticket,
    psk,
    browser_pk,
  };
  link.check().map_err(Error::Config)?;
  if clamp_ttl(ttl_secs).is_none() {
    return Err(Error::Config("a session of no time".into()));
  }
  let q = Question::WebRelayConnect {
    gateway: link.gateway,
    room: link.room,
    ticket: link.ticket,
    browser_pk: link.browser_pk,
    psk: link.psk,
    ttl_secs,
    label,
    read_only,
  };
  let reply = if node.is_empty() || node == s.state().node.as_str() {
    let me = s.state().node.to_string();
    answer(s, &me, q).await
  } else {
    match tokio::time::timeout(PEER_TIMEOUT, crate::elsewhere::ask_peer(s, &node, &q)).await {
      Ok(r) => r.map_err(Error::Config)?,
      Err(_) => return Err(Error::Config(format!("{node} did not answer in time"))),
    }
  };
  match reply {
    Reply::Lines(l) => {
      let ok = l
        .first()
        .and_then(|l| serde_json::from_str::<WebSessionInfo>(l).ok())
        .is_some();
      if ok {
        Ok(Reply::Lines(l))
      } else {
        Err(Error::Protocol(format!(
          "{node}: an answer this build cannot read"
        )))
      }
    }
    Reply::Error(e) => Err(Error::Config(e)),
    other => Err(Error::Protocol(format!(
      "{node}: unexpected answer {other:?}"
    ))),
  }
}

/// `Question::WebRelayConnect`, answered here for `approved_by`: dials the
/// gateway and runs the handshake; `Reply::Lines` with the session's
/// `WebSessionInfo` as JSON once the browser confirmed the keys. Boxed: the
/// session it starts serves requests through the node's handler, which
/// answers this question (a cycle of futures otherwise).
pub(crate) fn answer<'a>(
  s: &'a Arc<Shared>,
  approved_by: &'a str,
  q: Question,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Reply> + Send + 'a>> {
  Box::pin(answer_inner(s, approved_by, q))
}

async fn answer_inner(s: &Arc<Shared>, approved_by: &str, q: Question) -> Reply {
  #[cfg(mobile)]
  {
    let _ = (s, approved_by, q);
    Reply::Error(super::remote::NO_WEB_CLIENT.into())
  }
  #[cfg(not(mobile))]
  {
    let Question::WebRelayConnect {
      gateway,
      room,
      ticket,
      browser_pk,
      psk,
      ttl_secs,
      label,
      read_only,
    } = q
    else {
      return Reply::Error("not a relay question".into());
    };
    let link = WebRelayLink {
      gateway,
      room,
      ticket,
      psk,
      browser_pk,
    };
    let done = engine::connect_bounded(s, &link, ttl_secs, label, read_only, approved_by).await;
    match done
      .and_then(|info| serde_json::to_string(&info).map_err(|e| Error::Protocol(e.to_string())))
    {
      Ok(l) => Reply::Lines(vec![l]),
      Err(e) => Reply::Error(e.to_string()),
    }
  }
}

#[cfg(not(mobile))]
mod engine {
  use std::net::SocketAddr;
  use std::pin::Pin;
  use std::task::{Context, Poll};

  use futures_util::{Sink, SinkExt, Stream, StreamExt};
  use tokio_tungstenite::tungstenite::Error as WsError;
  use tokio_tungstenite::tungstenite::Message;
  use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

  use super::crypto::{self, Dir, Opener, Sealer};
  use super::*;

  /// A frame on the wire: a counter, a tag and the plaintext, with room.
  const MAX_WIRE: usize = MAX_PLAINTEXT + 8 + 16 + 1024;

  static DIALS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_DIALS);

  /// `connect`, at most `MAX_DIALS` at once on the node, all of it within
  /// `CONNECT_DEADLINE` (the wait for a turn included). Dropped at the
  /// deadline, it leaves nothing behind (`establish` registers the session
  /// only once the browser confirmed).
  pub(crate) async fn connect_bounded(
    s: &Arc<Shared>,
    link: &WebRelayLink,
    ttl_secs: u64,
    label: Option<String>,
    read_only: bool,
    approved_by: &str,
  ) -> Result<WebSessionInfo> {
    let run = async {
      let _turn = DIALS
        .acquire()
        .await
        .map_err(|_| Error::Config("the relay's dialer is closed".into()))?;
      connect(s, link, ttl_secs, label, read_only, approved_by).await
    };
    tokio::time::timeout(CONNECT_DEADLINE, run)
      .await
      .unwrap_or_else(|_| {
        Err(Error::Config(format!(
          "the relay at {} did not connect within {} s",
          link.gateway,
          CONNECT_DEADLINE.as_secs()
        )))
      })
  }

  /// Dials the gateway: its address resolved once and checked public, TCP,
  /// TLS to its name, the WebSocket into the room as the node; then the
  /// handshake.
  pub(crate) async fn connect(
    s: &Arc<Shared>,
    link: &WebRelayLink,
    ttl_secs: u64,
    label: Option<String>,
    read_only: bool,
    approved_by: &str,
  ) -> Result<WebSessionInfo> {
    link.check().map_err(Error::Config)?;
    if clamp_ttl(ttl_secs).is_none() {
      return Err(Error::Config("a session of no time".into()));
    }
    let (host, port) = check_gateway(&link.gateway).map_err(Error::Config)?;
    let addrs = resolve_public(&host, port).await?;
    let tcp = dial(&addrs).await?;
    let name = rustls_pki_types::ServerName::try_from(host.clone())
      .map_err(|e| Error::Config(format!("{host}: {e}")))?;
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, tls_connector()?.connect(name, tcp))
      .await
      .map_err(|_| Error::Config(format!("{host}: TLS did not finish in time")))?
      .map_err(|e| Error::Config(format!("{host}: TLS: {e}")))?;
    let url = endpoint("wss", link);
    let (ws, _) = tokio::time::timeout(
      HANDSHAKE_TIMEOUT,
      tokio_tungstenite::client_async_with_config(url, tls, Some(ws_config())),
    )
    .await
    .map_err(|_| Error::Config(format!("{host}: the relay did not open in time")))?
    .map_err(|e| Error::Config(format!("{host}: the relay refused the node: {e}")))?;
    establish(s, ws, link, ttl_secs, label, read_only, approved_by).await
  }

  /// The room's WebSocket address for the node.
  pub(crate) fn endpoint(scheme: &str, link: &WebRelayLink) -> String {
    format!(
      "{scheme}://{}/api/ws/{}?role=node&ticket={}",
      link.gateway, link.room, link.ticket
    )
  }

  pub(crate) fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
      .max_message_size(Some(MAX_WIRE))
      .max_frame_size(Some(MAX_WIRE))
  }

  /// The gateway's addresses, resolved once: every one must be public (a
  /// name that resolves to this machine, the LAN or the link anywhere in
  /// its answer is refused whole), and they are dialed as they are, never
  /// resolved again.
  pub(crate) async fn resolve_public(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let found = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
      .await
      .map_err(|_| Error::Config(format!("{host}: no answer from DNS in time")))?
      .map_err(|e| Error::Config(format!("{host}: {e}")))?;
    let addrs: Vec<SocketAddr> = found.collect();
    if addrs.is_empty() {
      return Err(Error::Config(format!("{host}: no address")));
    }
    if let Some(a) = addrs.iter().find(|a| !is_global(a.ip())) {
      return Err(Error::Config(format!(
        "{host} is at {}, not a public address: a relay is never on this machine or its network",
        a.ip()
      )));
    }
    Ok(addrs)
  }

  async fn dial(addrs: &[SocketAddr]) -> Result<tokio::net::TcpStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let mut last = None;
    for a in addrs {
      match tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(a)).await {
        Ok(Ok(t)) => {
          let _ = t.set_nodelay(true);
          return Ok(t);
        }
        Ok(Err(e)) => last = Some(format!("{a}: {e}")),
        Err(_) => {
          last = Some(format!("{a}: no connection in time"));
          break;
        }
      }
    }
    Err(Error::Config(format!(
      "the relay could not be reached ({})",
      last.unwrap_or_default()
    )))
  }

  fn tls_connector() -> Result<tokio_rustls::TlsConnector> {
    let roots = rustls::RootCertStore {
      roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
      rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| Error::Config(format!("TLS: {e}")))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
  }

  /// The handshake over a WebSocket already in the room; the session's
  /// loop spawned once the browser confirmed the keys.
  pub(crate) async fn establish<T>(
    s: &Arc<Shared>,
    mut ws: T,
    link: &WebRelayLink,
    ttl_secs: u64,
    label: Option<String>,
    read_only: bool,
    approved_by: &str,
  ) -> Result<WebSessionInfo>
  where
    T: Stream<Item = std::result::Result<Message, WsError>>
      + Sink<Message, Error = WsError>
      + Unpin
      + Send
      + 'static,
  {
    link.check().map_err(Error::Config)?;
    let ttl = clamp_ttl(ttl_secs).ok_or_else(|| Error::Config("a session of no time".into()))?;
    let psk = link.psk_bytes().map_err(Error::Config)?;
    let pk_b = link.browser_key().map_err(Error::Config)?;
    let mine = crypto::ephemeral().map_err(|_| Error::Config("no key for the relay".into()))?;
    let pk_n = mine.public;
    let shared = crypto::agree(mine, &pk_b)
      .map_err(|_| Error::Config("the browser's key is not a P-256 point".into()))?;
    let keys = crypto::derive(&shared, &psk, &link.gateway, &link.room, &pk_b, &pk_n);
    let mut seal = Sealer::new(&keys.n2b, Dir::NodeToBrowser, &link.room);
    let mut open = Opener::new(&keys.b2n, Dir::BrowserToNode, &link.room);
    let me = s.state().node.to_string();
    // Prepared, not registered: a handshake that fails, or a caller that
    // gives up (dropping this future), leaves no session behind.
    let prepared =
      s.apps
        .remote
        .prepare_relay(&me, &link.gateway, ttl, label, read_only, approved_by)?;
    let info = prepared.info.clone();
    let shook = tokio::time::timeout(
      HANDSHAKE_TIMEOUT,
      handshake(&mut ws, &mut seal, &mut open, &pk_n, &me, &info),
    )
    .await
    .unwrap_or_else(|_| Err("the browser did not answer in time".into()))
    .and_then(|()| {
      s.apps
        .remote
        .commit_relay(prepared)
        .map_err(|e| e.to_string())
    });
    let current = match shook {
      Ok(c) => c,
      Err(why) => {
        let _ = tokio::time::timeout(Duration::from_secs(2), ws.close()).await;
        return Err(Error::Config(format!(
          "the relay's handshake failed: {why}"
        )));
      }
    };
    let (s, id, gateway) = (s.clone(), info.id.clone(), link.gateway.clone());
    let guard = current.guard();
    tokio::spawn(async move {
      super::super::ws::relay_session(&s, Sealed::new(ws, seal, open), guard, id, gateway).await;
    });
    Ok(info)
  }

  async fn handshake<T>(
    ws: &mut T,
    seal: &mut Sealer,
    open: &mut Opener,
    pk_n: &[u8; 65],
    me: &str,
    info: &WebSessionInfo,
  ) -> std::result::Result<(), String>
  where
    T:
      Stream<Item = std::result::Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
  {
    let hello = serde_json::json!({"v": 1, "pk": B64U.encode(pk_n)});
    ws.send(Message::text(hello.to_string()))
      .await
      .map_err(|e| format!("the relay closed: {e}"))?;
    let ready = serde_json::json!({
      "ready": true,
      "version": crate::VERSION,
      "node": me,
      "session": {
        "id": info.id,
        "label": info.label,
        "expires_at": info.expires_at,
        "read_only": info.read_only,
      },
    });
    let frame = seal
      .seal(ready.to_string().as_bytes())
      .map_err(|e| e.to_string())?;
    ws.send(Message::binary(frame))
      .await
      .map_err(|e| format!("the relay closed: {e}"))?;
    loop {
      match ws.next().await {
        Some(Ok(Message::Binary(b))) => {
          let plain = open.open(&b).map_err(|e| {
            format!("{e}: the browser does not hold this code's key (or someone is in the middle)")
          })?;
          let v: serde_json::Value =
            serde_json::from_slice(&plain).map_err(|_| "the browser's answer does not read")?;
          return if v["ack"] == true {
            Ok(())
          } else {
            Err("the browser did not confirm".into())
          };
        }
        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
        Some(Ok(Message::Text(_))) => return Err("plaintext where a sealed frame was due".into()),
        Some(Ok(Message::Close(_))) | None => return Err("the relay closed".into()),
        Some(Err(e)) => return Err(format!("the relay closed: {e}")),
      }
    }
  }

  /// A WebSocket whose text frames are sealed: what `apps::ws` reads and
  /// writes as text goes out and comes in as the relay's binary frames.
  /// A frame that does not open (forged, replayed, reordered, too large),
  /// or any plaintext from the relay, is an error: the session ends.
  pub(crate) struct Sealed<T> {
    inner: T,
    seal: Sealer,
    open: Opener,
  }

  impl<T> Sealed<T> {
    pub(crate) fn new(inner: T, seal: Sealer, open: Opener) -> Sealed<T> {
      Sealed { inner, seal, open }
    }
  }

  fn broken(why: impl std::fmt::Display) -> WsError {
    WsError::Io(std::io::Error::new(
      std::io::ErrorKind::InvalidData,
      why.to_string(),
    ))
  }

  impl<T> Stream for Sealed<T>
  where
    T: Stream<Item = std::result::Result<Message, WsError>> + Unpin,
  {
    type Item = std::result::Result<Message, WsError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
      loop {
        let m = match self.inner.poll_next_unpin(cx) {
          Poll::Pending => return Poll::Pending,
          Poll::Ready(m) => m,
        };
        let m = match m {
          None => return Poll::Ready(None),
          Some(Err(e)) => return Poll::Ready(Some(Err(e))),
          Some(Ok(m)) => m,
        };
        return Poll::Ready(Some(match m {
          Message::Binary(b) => match self.open.open(&b) {
            Ok(plain) => match String::from_utf8(plain) {
              Ok(t) => Ok(Message::text(t)),
              Err(_) => Err(broken("a relay frame that is not text")),
            },
            Err(e) => Err(broken(e)),
          },
          Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
          Message::Close(c) => Ok(Message::Close(c)),
          Message::Text(_) => Err(broken("plaintext on the relay after the handshake")),
        }));
      }
    }
  }

  impl<T> Sink<Message> for Sealed<T>
  where
    T: Sink<Message, Error = WsError> + Unpin,
  {
    type Error = WsError;

    fn poll_ready(
      mut self: Pin<&mut Self>,
      cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), WsError>> {
      self.inner.poll_ready_unpin(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> std::result::Result<(), WsError> {
      let m = match item {
        Message::Text(t) => Message::binary(self.seal.seal(t.as_bytes()).map_err(broken)?),
        Message::Close(c) => Message::Close(c),
        m @ (Message::Ping(_) | Message::Pong(_)) => m,
        Message::Binary(_) | Message::Frame(_) => {
          return Err(broken("only text goes through the relay"));
        }
      };
      self.inner.start_send_unpin(m)
    }

    fn poll_flush(
      mut self: Pin<&mut Self>,
      cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), WsError>> {
      self.inner.poll_flush_unpin(cx)
    }

    fn poll_close(
      mut self: Pin<&mut Self>,
      cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), WsError>> {
      self.inner.poll_close_unpin(cx)
    }
  }

  impl crate::NodeHandle {
    /// The relay's handshake and session over a WebSocket already in the
    /// room (`link` the QR code's text), approved by this node: for tests,
    /// which reach a relay of their own over plain `ws://` on the loopback.
    /// The node itself only ever dials a gateway over TLS, at a public
    /// address (`Request::WebRelayConnect`).
    #[doc(hidden)]
    pub async fn web_relay_over<T>(
      &self,
      ws: T,
      link: &str,
      ttl_secs: u64,
      label: Option<String>,
      read_only: bool,
    ) -> Result<WebSessionInfo>
    where
      T: Stream<Item = std::result::Result<Message, WsError>>
        + Sink<Message, Error = WsError>
        + Unpin
        + Send
        + 'static,
    {
      let link = WebRelayLink::parse(link).map_err(Error::Config)?;
      let s = self.shared();
      let me = s.state().node.to_string();
      establish(s, ws, &link, ttl_secs, label, read_only, &me).await
    }
  }

  #[cfg(test)]
  mod tests {
    use super::*;

    #[tokio::test]
    async fn names_of_this_machine_are_refused_before_any_connection() {
      for (h, p) in [
        ("127.0.0.1", 443),
        ("10.1.2.3", 443),
        ("::1", 443),
        ("169.254.169.254", 80),
      ] {
        let e = resolve_public(h, p).await.unwrap_err().to_string();
        assert!(e.contains("not a public address"), "{h}: {e}");
      }
      // A public literal resolves to itself, unchanged.
      let a = resolve_public("1.1.1.1", 443).await.unwrap();
      assert_eq!(a, vec!["1.1.1.1:443".parse().unwrap()]);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::crypto::*;
  use super::*;

  fn link() -> WebRelayLink {
    WebRelayLink {
      gateway: "relay.example.com".into(),
      room: "0123456789abcdef0123456789abcdef".into(),
      ticket: "fedcba9876543210fedcba9876543210".into(),
      psk: B64U.encode([7u8; 16]),
      browser_pk: B64U.encode(crypto::ephemeral().unwrap().public),
    }
  }

  #[test]
  fn links_round_trip_and_are_checked() {
    let l = link();
    assert_eq!(l.psk.len(), 22);
    assert_eq!(l.browser_pk.len(), 87);
    assert_eq!(WebRelayLink::parse(&l.url()), Ok(l.clone()));
    let mut port = l.clone();
    port.gateway = "relay.example.com:8443".into();
    assert_eq!(WebRelayLink::parse(&port.url()), Ok(port));
    assert!(WebRelayLink::parse(&l.url().replace("web-relay", "web-login")).is_err());
    assert!(
      WebRelayLink::parse(&format!("{}&r={}", l.url(), l.room)).is_err(),
      "twice"
    );
    let mut short = l.clone();
    short.psk = B64U.encode([1u8; 15]);
    assert!(short.check().is_err());
    let mut compressed = l.clone();
    compressed.browser_pk = B64U.encode([2u8; 65]);
    assert!(compressed.check().is_err());
    let mut upper = l;
    upper.room = upper.room.to_uppercase();
    assert!(upper.check().is_err());
  }

  #[test]
  fn gateways_are_public_https_hosts() {
    assert_eq!(
      check_gateway("relay.example.com"),
      Ok(("relay.example.com".into(), 443))
    );
    assert_eq!(
      check_gateway("relay.example.com:8443"),
      Ok(("relay.example.com".into(), 8443))
    );
    assert_eq!(
      check_gateway("203.0.113.9"),
      Ok(("203.0.113.9".into(), 443))
    );
    for bad in [
      "",
      "https://relay.example.com",
      "relay.example.com/x",
      "user@relay.example.com",
      "relay example.com",
      "Relay.Example.com",
      "localhost",
      "localhost:443",
      "app.localhost",
      "intranet",
      "relay.example.com:0",
      "relay.example.com:99999",
      "relay.example.com:08443",
      "relay.example.com:",
      "[::1]:443",
      "-x.example.com",
      "a..b",
      "1.2.3",
    ] {
      assert!(check_gateway(bad).is_err(), "{bad}");
    }
  }

  #[test]
  fn only_global_addresses_are_dialed() {
    for ok in [
      "1.1.1.1",
      "8.8.8.8",
      "2606:4700:4700::1111",
      "2a00:1450:4001::1",
    ] {
      assert!(is_global(ok.parse().unwrap()), "{ok}");
    }
    for bad in [
      "127.0.0.1",
      "127.8.8.8",
      "10.0.0.1",
      "172.16.0.1",
      "172.31.255.255",
      "192.168.1.1",
      "169.254.169.254",
      "100.64.0.1",
      "100.127.255.255",
      "0.0.0.0",
      "255.255.255.255",
      "224.0.0.1",
      "240.0.0.1",
      "192.0.2.1",
      "198.18.0.1",
      "::",
      "::1",
      "fe80::1",
      "fc00::1",
      "fd12:3456::1",
      "ff02::1",
      "::ffff:127.0.0.1",
      "::ffff:10.0.0.1",
      "::ffff:192.168.0.1",
      "::127.0.0.1",
      "64:ff9b::a00:1",
      "2002:7f00:1::",
      "2002:c0a8:101::",
      "2001:db8::1",
      "2001::1",
      "2001:0:4136:e378:8000:63bf:3fff:fdd2",
      "2002:0101:0101::1",
      "64:ff9b::101:101",
      "64:ff9b:1::1",
      "192.31.196.1",
      "192.52.193.1",
      "192.175.48.6",
      "2620:4f:8000::42",
    ] {
      assert!(!is_global(bad.parse().unwrap()), "{bad}");
    }
    assert!(is_global("::ffff:1.1.1.1".parse().unwrap()));
  }

  #[test]
  fn both_ends_derive_the_same_keys_and_frames_open_once_in_order() {
    let b = ephemeral().unwrap();
    let n = ephemeral().unwrap();
    let (pk_b, pk_n) = (b.public, n.public);
    let psk = [9u8; 16];
    let l = link();
    let kn = derive(
      &agree(n, &pk_b).unwrap(),
      &psk,
      &l.gateway,
      &l.room,
      &pk_b,
      &pk_n,
    );
    let kb = derive(
      &agree(b, &pk_n).unwrap(),
      &psk,
      &l.gateway,
      &l.room,
      &pk_b,
      &pk_n,
    );
    assert_eq!(kn, kb);
    assert_ne!(kn.n2b, kn.b2n);
    let mut seal = Sealer::new(&kn.n2b, Dir::NodeToBrowser, &l.room);
    let mut open = Opener::new(&kb.n2b, Dir::NodeToBrowser, &l.room);
    let f0 = seal.seal(b"zero").unwrap();
    let f1 = seal.seal(b"one").unwrap();
    assert_eq!(&f0[..8], &0u64.to_be_bytes());
    assert_eq!(&f1[..8], &1u64.to_be_bytes());
    assert_eq!(open.open(&f0).unwrap(), b"zero");
    assert_eq!(open.open(&f1).unwrap(), b"one");
    // A replay is refused, and the channel stays closed after.
    assert_eq!(
      open.open(&f1),
      Err(FrameError::Counter {
        expected: 2,
        got: 1
      })
    );
    let f2 = seal.seal(b"two").unwrap();
    assert_eq!(open.open(&f2), Err(FrameError::Closed));
    // The other direction's key, or another room, does not open it.
    let mut wrong_dir = Opener::new(&kb.n2b, Dir::BrowserToNode, &l.room);
    assert_eq!(wrong_dir.open(&f0), Err(FrameError::Tag));
    let mut wrong_room = Opener::new(
      &kb.n2b,
      Dir::NodeToBrowser,
      "ffffffffffffffffffffffffffffffff",
    );
    assert_eq!(wrong_room.open(&f0), Err(FrameError::Tag));
    let mut short = Opener::new(&kb.n2b, Dir::NodeToBrowser, &l.room);
    assert_eq!(short.open(&f0[..20]), Err(FrameError::Short));
  }
}
