//! Byte-addressed files, the one thing this crate needs from a host.
//!
//! In the browser a [`Store`] is a file in the Origin Private File System,
//! read and written through a synchronous access handle. Natively, and in
//! tests, it is [`MemoryStore`]. Keeping the trait this small means all the
//! logic that decides *what* to read, write and flush lives in plain Rust
//! that `cargo test` can exercise, including a simulated reload.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

/// A storage failure, with the host's own description of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// A file that can be read and written at any byte offset.
pub trait Store {
    /// The file's length in bytes.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    fn size(&mut self) -> Result<u64, StoreError>;

    /// Reads `buf.len()` bytes at `offset`. Bytes past the end of the file
    /// read as zero, as in a sparse file, so a caller never has to know
    /// whether a region was ever written.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError>;

    /// Writes `data` at `offset`, growing the file (with zeros between) if
    /// the write starts or ends beyond its end.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails, for example when storage is full.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), StoreError>;

    /// Cuts the file to `len` bytes (or extends it with zeros).
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    fn truncate(&mut self, len: u64) -> Result<(), StoreError>;

    /// Makes every earlier write durable before it returns.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    fn flush(&mut self) -> Result<(), StoreError>;
}

/// A file held in memory. Clones share one backing buffer, so a test can
/// "reload the page" by building new objects over clones of the same stores.
#[derive(Clone, Debug, Default)]
pub struct MemoryStore {
    bytes: Arc<Mutex<Vec<u8>>>,
    /// What the last `flush` made durable, for tests of crash behaviour.
    durable: Arc<Mutex<Vec<u8>>>,
    /// Bytes passed to `write` so far, for tests of how much a call costs.
    written: Arc<Mutex<u64>>,
}

impl MemoryStore {
    /// An empty file.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A copy of the file as it would be after a crash: only what the last
    /// `flush` made durable. Writes since then are lost, which is the worst
    /// a volatile write cache can do.
    #[must_use]
    pub fn crashed(&self) -> Self {
        let durable = self
            .durable
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Self {
            bytes: Arc::new(Mutex::new(durable.clone())),
            durable: Arc::new(Mutex::new(durable)),
            written: Arc::default(),
        }
    }

    /// How many bytes have been written to this file (and its clones).
    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        *self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A copy of the current contents.
    #[must_use]
    pub fn contents(&self) -> Vec<u8> {
        self.bytes().clone()
    }
}

impl Store for MemoryStore {
    fn size(&mut self) -> Result<u64, StoreError> {
        Ok(self.bytes().len() as u64)
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        let bytes = self.bytes();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        buf.fill(0);
        if start < bytes.len() {
            let n = buf.len().min(bytes.len() - start);
            buf[..n].copy_from_slice(&bytes[start..start + n]);
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), StoreError> {
        let mut bytes = self.bytes();
        let start = usize::try_from(offset).map_err(|_| StoreError("offset too large".into()))?;
        let end = start + data.len();
        *self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += data.len() as u64;
        if bytes.len() < end {
            bytes.resize(end, 0);
        }
        bytes[start..end].copy_from_slice(data);
        Ok(())
    }

    fn truncate(&mut self, len: u64) -> Result<(), StoreError> {
        let len = usize::try_from(len).map_err(|_| StoreError("length too large".into()))?;
        self.bytes().resize(len, 0);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), StoreError> {
        let snapshot = self.bytes().clone();
        *self
            .durable
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_past_the_end_as_zeros_and_writes_extend() {
        let mut file = MemoryStore::new();
        file.write(10, b"abc").unwrap();
        assert_eq!(file.size().unwrap(), 13);
        let mut buf = [9u8; 16];
        file.read(8, &mut buf).unwrap();
        assert_eq!(&buf[..5], &[0, 0, b'a', b'b', b'c']);
        assert!(buf[5..].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_crash_keeps_only_what_was_flushed() {
        let mut file = MemoryStore::new();
        file.write(0, b"kept").unwrap();
        file.flush().unwrap();
        file.write(0, b"lost").unwrap();
        let mut after = file.crashed();
        let mut buf = [0u8; 4];
        after.read(0, &mut buf).unwrap();
        assert_eq!(&buf, b"kept");
    }
}
