//! EmbeddingGemma 2's tokenizer as llama.cpp runs it (`gemma4`: SPM-style
//! BPE over raw UTF-8), read from the GGUF's `tokenizer.ggml.*` keys.
//!
//! Port of llama-vocab.cpp's BPE path for `LLAMA_VOCAB_PRE_TYPE_GEMMA4`:
//! user-defined tokens split out first (control tokens are not parsed:
//! `parse_special = false`), spaces escaped to U+2581, the text split into
//! runs of newlines and runs of anything else, BPE merges by rank within each
//! run (lowest rank first, then leftmost), and pieces missing from the
//! vocabulary as `<0xXX>` byte tokens. BOS first and EOS last.

use std::collections::{BinaryHeap, HashMap};

use candle_core::quantized::gguf_file::{Content, Value};

use crate::{Error, Result};

const TYPE_UNKNOWN: i32 = 2;
const TYPE_CONTROL: i32 = 3;
const TYPE_USER_DEFINED: i32 = 4;

pub struct Tokenizer {
  tokens: Vec<String>,
  ids: HashMap<String, u32>,
  ranks: HashMap<(String, String), u32>,
  /// User-defined tokens, longest first: split out of raw text before BPE.
  user_defined: Vec<u32>,
  bos: u32,
  eos: u32,
}

fn meta<'a>(c: &'a Content, key: &str) -> Result<&'a Value> {
  c.metadata
    .get(key)
    .ok_or_else(|| Error::Load(format!("no {key} in the GGUF")))
}

impl Tokenizer {
  pub fn from_gguf(c: &Content) -> Result<Tokenizer> {
    let model = meta(c, "tokenizer.ggml.model")?.to_string()?;
    if model != "gemma4" {
      return Err(Error::Load(format!("tokenizer {model}, not gemma4")));
    }
    let tokens: Vec<String> = meta(c, "tokenizer.ggml.tokens")?
      .to_vec()?
      .iter()
      .map(|v| v.to_string().cloned())
      .collect::<std::result::Result<_, _>>()?;
    let types: Vec<i32> = meta(c, "tokenizer.ggml.token_type")?
      .to_vec()?
      .iter()
      .map(|v| v.to_i32())
      .collect::<std::result::Result<_, _>>()?;
    let mut ranks = HashMap::new();
    for (i, m) in meta(c, "tokenizer.ggml.merges")?
      .to_vec()?
      .iter()
      .enumerate()
    {
      let m = m.to_string()?;
      // As llama.cpp: the first space after the first byte separates.
      let sep = m.bytes().skip(1).position(|b| b == b' ').map(|p| p + 1);
      if let Some(sep) = sep {
        ranks
          .entry((m[..sep].to_string(), m[sep + 1..].to_string()))
          .or_insert(i as u32);
      } else {
        ranks
          .entry((String::new(), String::new()))
          .or_insert(i as u32);
      }
    }
    let mut ids = HashMap::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
      ids.entry(t.clone()).or_insert(i as u32);
    }
    let mut user_defined: Vec<u32> = types
      .iter()
      .enumerate()
      .filter(|(i, t)| **t == TYPE_USER_DEFINED && !tokens[*i].is_empty())
      .map(|(i, _)| i as u32)
      .collect();
    // llama.cpp sorts by length, longest first (std::sort: ties unordered).
    user_defined.sort_by_key(|&i| std::cmp::Reverse(tokens[i as usize].len()));
    let _ = (TYPE_UNKNOWN, TYPE_CONTROL);
    let bos = meta(c, "tokenizer.ggml.bos_token_id")?.to_u32()?;
    let eos = meta(c, "tokenizer.ggml.eos_token_id")?.to_u32()?;
    Ok(Tokenizer {
      tokens,
      ids,
      ranks,
      user_defined,
      bos,
      eos,
    })
  }

  pub fn token_id(&self, text: &str) -> Option<u32> {
    self.ids.get(text).copied()
  }

  pub fn piece(&self, id: u32) -> &str {
    &self.tokens[id as usize]
  }

  pub fn bos(&self) -> u32 {
    self.bos
  }

  pub fn eos(&self) -> u32 {
    self.eos
  }

  /// Tokens of `text`, with BOS and EOS when `add_special`. Control tokens
  /// in the text are not parsed (llama.cpp's `parse_special = false`).
  pub fn encode(&self, text: &str, add_special: bool) -> Vec<u32> {
    let mut out = Vec::new();
    if add_special {
      out.push(self.bos);
    }
    self.encode_into(text, &mut out);
    if add_special {
      out.push(self.eos);
    }
    out
  }

  /// Tokens of `text` appended to `out`, no BOS or EOS.
  pub fn encode_into(&self, text: &str, out: &mut Vec<u32>) {
    for frag in self.partition(text) {
      match frag {
        Frag::Token(t) => out.push(t),
        Frag::Text(s) => self.bpe_fragment(s, out),
      }
    }
  }

  fn partition<'a>(&self, text: &'a str) -> Vec<Frag<'a>> {
    let mut frags = vec![Frag::Text(text)];
    if text.is_empty() {
      return Vec::new();
    }
    for &id in &self.user_defined {
      let tok = self.tokens[id as usize].as_str();
      if !frags
        .iter()
        .any(|f| matches!(f, Frag::Text(s) if s.contains(tok)))
      {
        continue;
      }
      let mut next = Vec::with_capacity(frags.len() + 2);
      for f in frags {
        match f {
          Frag::Text(mut s) => {
            while let Some(at) = s.find(tok) {
              if at > 0 {
                next.push(Frag::Text(&s[..at]));
              }
              next.push(Frag::Token(id));
              s = &s[at + tok.len()..];
            }
            if !s.is_empty() {
              next.push(Frag::Text(s));
            }
          }
          t => next.push(t),
        }
      }
      frags = next;
    }
    frags
  }

  fn bpe_fragment(&self, text: &str, out: &mut Vec<u32>) {
    let escaped = text.replace(' ', "\u{2581}");
    // "[^\n]+|[\n]+"
    let bytes = escaped.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
      let nl = bytes[start] == b'\n';
      let mut end = start;
      while end < bytes.len() && (bytes[end] == b'\n') == nl {
        end += 1;
      }
      self.bpe_word(&escaped[start..end], nl, out);
      start = end;
    }
  }

  fn rank(&self, a: &str, b: &str) -> Option<u32> {
    // Avoids allocating for every lookup would need a borrowed key; the
    // spike keeps it simple.
    self.ranks.get(&(a.to_string(), b.to_string())).copied()
  }

  fn bpe_word(&self, word: &str, newlines: bool, out: &mut Vec<u32>) {
    if newlines && let Some(&t) = self.ids.get(word) {
      out.push(t);
      return;
    }
    // Symbols: (start, len) byte spans, linked.
    let mut sym: Vec<Sym> = Vec::new();
    for (i, c) in word.char_indices() {
      let n = sym.len() as i32;
      sym.push(Sym {
        start: i,
        len: c.len_utf8(),
        prev: n - 1,
        next: n + 1,
      });
    }
    if let Some(last) = sym.last_mut() {
      last.next = -1;
    }
    let mut heap = BinaryHeap::new();
    let push = |heap: &mut BinaryHeap<Bigram>, sym: &[Sym], l: i32, r: i32| {
      if l < 0 || r < 0 {
        return;
      }
      let (a, b) = (&sym[l as usize], &sym[r as usize]);
      let ls = &word[a.start..a.start + a.len];
      let rs = &word[b.start..b.start + b.len];
      if let Some(rank) = self.rank(ls, rs) {
        heap.push(Bigram {
          rank,
          left: l,
          right: r,
          len: a.len + b.len,
        });
      }
    };
    for i in 1..sym.len() as i32 {
      push(&mut heap, &sym, i - 1, i);
    }
    while let Some(bg) = heap.pop() {
      let (l, r) = (bg.left as usize, bg.right as usize);
      if sym[l].len == 0 || sym[r].len == 0 {
        continue;
      }
      // Outdated: the pair changed since it was queued.
      if sym[l].len + sym[r].len != bg.len || sym[l].next != bg.right {
        continue;
      }
      sym[l].len += sym[r].len;
      sym[r].len = 0;
      sym[l].next = sym[r].next;
      if sym[r].next >= 0 {
        let n = sym[r].next as usize;
        sym[n].prev = bg.left;
      }
      let (p, n) = (sym[l].prev, sym[l].next);
      push(&mut heap, &sym, p, bg.left);
      push(&mut heap, &sym, bg.left, n);
    }
    for s in sym.iter().filter(|s| s.len > 0) {
      let piece = &word[s.start..s.start + s.len];
      match self.ids.get(piece) {
        Some(&t) => out.push(t),
        None => {
          for b in piece.bytes() {
            if let Some(&t) = self.ids.get(&format!("<0x{b:02X}>")) {
              out.push(t);
            }
          }
        }
      }
    }
  }
}

enum Frag<'a> {
  Text(&'a str),
  Token(u32),
}

struct Sym {
  start: usize,
  len: usize,
  prev: i32,
  next: i32,
}

#[derive(PartialEq, Eq)]
struct Bigram {
  rank: u32,
  left: i32,
  right: i32,
  len: usize,
}

impl Ord for Bigram {
  // A max-heap: the lowest rank, then the leftmost, comes out first.
  fn cmp(&self, o: &Self) -> std::cmp::Ordering {
    o.rank.cmp(&self.rank).then(o.left.cmp(&self.left))
  }
}

impl PartialOrd for Bigram {
  fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
    Some(self.cmp(o))
  }
}
