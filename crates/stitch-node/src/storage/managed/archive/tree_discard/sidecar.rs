//! Immutable operation-private manifest. The ledger contains only its identity,
//! digest and entry count. Publication order: file sync, parent sync, ledger.
use super::*;
use std::io::{BufReader, BufWriter};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::storage) struct Sidecar {
  nonce: u64,
  hash: String,
  count: usize,
}
impl Sidecar {
  fn name(&self) -> String {
    format!("discard-{:032x}.json", self.nonce)
  }
  pub(super) fn write(parent: &File, manifest: &Manifest) -> Result<Self> {
    if manifest.len() > LIMIT {
      return Err("manifest limit".into());
    }
    let info = Self {
      nonce: rand::random(),
      hash: hash(manifest)?,
      count: manifest.len(),
    };
    let f = File::from(at::openat(
      parent,
      info.name(),
      OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::WRONLY | OFlags::CLOEXEC,
      Mode::RUSR | Mode::WUSR,
    )?);
    let mut out = BufWriter::new(&f);
    serde_json::to_writer(&mut out, manifest)?;
    out.flush()?;
    f.sync_all()?;
    parent.sync_all()?;
    info.verify(parent)?;
    Ok(info)
  }
  pub(super) fn verify(&self, parent: &File) -> Result<Manifest> {
    let file = child(parent, &self.name(), OFlags::RDONLY)?;
    let m = file.metadata()?;
    if self.count > LIMIT
      || !m.is_file()
      || m.nlink() != 1
      || m.mode() & 0o077 != 0
      || m.len() > self.count as u64 * 8192 + 2
    {
      return Err("invalid private manifest".into());
    }
    let mut reader = BufReader::new(file);
    let mut h = blake3::Hasher::new();
    std::io::copy(&mut reader, &mut h)?;
    if h.finalize().to_hex().as_str() != self.hash {
      return Err("manifest checksum mismatch".into());
    }
    std::io::Seek::rewind(&mut reader)?;
    let manifest: Manifest = serde_json::from_reader(reader)?;
    if manifest.len() != self.count || hash(&manifest)? != self.hash {
      return Err("manifest changed or count mismatch".into());
    }
    Ok(manifest)
  }
  pub(super) fn retire(&self, parent: &File) {
    // Only after the ledger has durably dropped this exact operation.
    if let Err(e) = at::unlinkat(parent, self.name(), AtFlags::empty()) {
      eprintln!("storage: unused private manifest retained: {e}");
    }
  }
}
pub(super) fn hash(manifest: &Manifest) -> Result<String> {
  let mut h = blake3::Hasher::new();
  serde_json::to_writer(&mut h, manifest)?;
  Ok(h.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn large_manifest_is_external_bounded_and_authenticated() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let parent = File::open(tmp.path())?;
    let tree: Manifest = (0..60_001)
      .map(|ino| {
        (
          format!("objects/{ino}"),
          Entry {
            ino,
            kind: Kind::Directory,
          },
        )
      })
      .collect();
    let mut info = Sidecar::write(&parent, &tree)?;
    assert_eq!(info.verify(&parent)?, tree);
    assert!(serde_json::to_vec(&info)?.len() < 256);
    info.count += 1;
    assert!(info.verify(&parent).is_err());
    info.count -= 1;
    fs::write(tmp.path().join(info.name()), b"{}")?;
    assert!(info.verify(&parent).is_err());
    Ok(())
  }
}
