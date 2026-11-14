//! The on-disk blob cache: verified blobs, named by digest.
//!
//! Nothing gets into the cache, or out of it, without its SHA-256 being
//! checked against the digest it is named by. A download is hashed as it is
//! written to a temporary file, and renamed into place only if the hash
//! matches (and the size is the one the manifest gave); a cached file is
//! hashed again each time it is opened, so a truncated or tampered file is
//! discarded and fetched afresh instead of used. Hashing a layer is a small
//! cost beside unpacking it.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::reference::Digest;

/// A directory of blobs, `blobs/sha256/<hex>` under it.
#[derive(Clone, Debug)]
pub struct BlobCache {
    root: PathBuf,
}

impl BlobCache {
    /// A cache in `root`, which is created when the first blob is stored.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Where a blob lives (or would).
    #[must_use]
    pub fn path(&self, digest: &Digest) -> PathBuf {
        self.root.join("blobs/sha256").join(digest.hex())
    }

    /// Opens the cached blob for `digest`, positioned at its start, if there
    /// is one and its bytes still hash to the digest. A file that does not
    /// is removed, so the caller fetches the blob again.
    pub fn open(&self, digest: &Digest) -> Result<Option<File>> {
        let path = self.path(digest);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(path.display().to_string(), e)),
        };
        let (actual, _) =
            Digest::of_reader(&mut file).map_err(|e| Error::io(path.display().to_string(), e))?;
        if actual != *digest {
            eprintln!(
                "rvpod: discarding corrupt cache file {} (it hashes to {actual})",
                path.display()
            );
            let _ = fs::remove_file(&path);
            return Ok(None);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|e| Error::io(path.display().to_string(), e))?;
        Ok(Some(file))
    }

    /// Reads `reader` to its end into the cache as the blob `digest`, and
    /// returns it, opened and positioned at its start. Fails, leaving the
    /// cache as it was, if the bytes do not hash to `digest` or there are
    /// more than `limit` of them. `what` names the blob in the error.
    pub fn store(
        &self,
        digest: &Digest,
        what: &str,
        limit: u64,
        reader: &mut dyn Read,
    ) -> Result<File> {
        let path = self.path(digest);
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir).map_err(|e| Error::io(dir.display().to_string(), e))?;
        // The process ID keeps two builds sharing a cache out of each other's way.
        let partial = path.with_extension(format!("partial{}", std::process::id()));
        let result = Self::download(&partial, digest, what, limit, reader);
        match result {
            Ok(file) => {
                fs::rename(&partial, &path)
                    .map_err(|e| Error::io(path.display().to_string(), e))?;
                Ok(file)
            }
            Err(e) => {
                let _ = fs::remove_file(&partial);
                Err(e)
            }
        }
    }

    fn download(
        partial: &Path,
        digest: &Digest,
        what: &str,
        limit: u64,
        reader: &mut dyn Read,
    ) -> Result<File> {
        use sha2::{Digest as _, Sha256};
        let io_err = |e| Error::io(partial.display().to_string(), e);
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(partial)
            .map_err(io_err)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 << 10];
        let mut total = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| Error::Http(format!("reading {what}: {e}")))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > limit {
                return Err(Error::Registry(format!(
                    "{what} is larger than the {limit} bytes its descriptor says"
                )));
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(io_err)?;
        }
        let actual = Digest::from_hash(&hasher.finalize());
        if actual != *digest {
            return Err(Error::Digest {
                what: what.to_owned(),
                expected: digest.to_string(),
                actual: actual.to_string(),
            });
        }
        file.seek(SeekFrom::Start(0)).map_err(io_err)?;
        Ok(file)
    }
}

// A WASI sandbox has no temporary directory (see rvpod-cli/tests/browser_machine.rs),
// so these run natively only.
#[cfg(all(test, not(target_os = "wasi")))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rvpod-oci-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_stored_blob_is_found_again_and_a_corrupt_one_is_not() {
        let dir = scratch("cache");
        let cache = BlobCache::new(&dir);
        let data = b"layer bytes".to_vec();
        let digest = Digest::of(&data);
        assert!(cache.open(&digest).unwrap().is_none());

        let mut file = cache
            .store(&digest, "a layer", 100, &mut &data[..])
            .unwrap();
        let mut back = Vec::new();
        file.read_to_end(&mut back).unwrap();
        assert_eq!(back, data);
        assert!(cache.open(&digest).unwrap().is_some());

        fs::write(cache.path(&digest), b"layer bytez").unwrap();
        assert!(cache.open(&digest).unwrap().is_none());
        assert!(!cache.path(&digest).exists(), "the corrupt file is removed");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_digest_mismatch_stores_nothing() {
        let dir = scratch("mismatch");
        let cache = BlobCache::new(&dir);
        let digest = Digest::of(b"what the manifest promised");
        let err = cache
            .store(&digest, "layer 1", 100, &mut &b"what the registry sent"[..])
            .unwrap_err();
        assert!(matches!(err, Error::Digest { .. }), "{err}");
        assert!(
            err.to_string()
                .contains("layer 1 does not match its digest")
        );
        assert!(!cache.path(&digest).exists());
        let leftovers = fs::read_dir(dir.join("blobs/sha256")).unwrap().count();
        assert_eq!(leftovers, 0, "no partial file is left behind");

        // A blob larger than its descriptor says is refused before it is hashed.
        let data = vec![1u8; 50];
        let err = cache
            .store(&Digest::of(&data), "layer 2", 10, &mut &data[..])
            .unwrap_err();
        assert!(matches!(err, Error::Registry(_)), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
