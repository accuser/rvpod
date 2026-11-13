//! Whether the guest's overlay is safe to restore a snapshot over.
//!
//! A snapshot holds the kernel's view of the disk as it was when the snapshot
//! was taken, and the overlay blocks the builder's boot had written. Its RAM
//! is only true of a disk that holds exactly those blocks. A user's overlay
//! from an earlier session holds their changes, which the snapshot knows
//! nothing about: restoring the snapshot over it would give a kernel that
//! believes in a disk that is not there, and would throw the user's changes
//! away. So a restore is allowed only over an overlay that is *pristine*:
//! empty, or holding nothing but what an earlier restore put there.
//!
//! The record is one byte in a file beside the overlay:
//!
//! - [`PRISTINE`] is written, and made durable, before a restore imports the
//!   snapshot's blocks. The overlay may then hold those blocks (or part of
//!   them, if the page died mid-import); either way every block in it is
//!   one the host put there.
//! - [`USED`] is written, and made durable, before the first guest write
//!   reaches the overlay ([`MarkUsed`]). From then on the overlay holds the
//!   user's data, for good.
//!
//! The two orders are the point: whatever a crash leaves behind, an overlay
//! is never taken for pristine while it holds a guest's write. An overlay with
//! no blocks is pristine whatever the byte says (a stale [`USED`] from before a
//! reset, or from a crash between the mark and the write, costs nothing), and a
//! non-empty overlay with no record is from before this record existed, so it
//! is a user's.

use rvpod_devices::virtio::{Disk, DiskError, Ready};
use rvpod_storage::{ChunkedDisk, Shared, Store, StoreError};

/// Written before a snapshot's blocks are imported: the overlay is the host's.
pub const PRISTINE: u8 = b'P';
/// Written before the guest's first write: the overlay is the user's.
pub const USED: u8 = b'U';

/// What the overlay holds, as far as a restore is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayState {
    /// No blocks at all.
    Empty,
    /// Blocks, all of them from a snapshot import (possibly part of one).
    Imported,
    /// Blocks a guest wrote, or blocks of unknown origin.
    Used,
}

/// The record file.
pub struct Marker {
    store: Box<dyn Store + Send>,
    byte: Option<u8>,
    /// The last failure to write it, for the page to report.
    error: Option<String>,
}

impl std::fmt::Debug for Marker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Marker")
            .field("byte", &self.byte)
            .finish_non_exhaustive()
    }
}

impl Marker {
    /// Reads the record.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn open(mut store: Box<dyn Store + Send>) -> Result<Self, StoreError> {
        let byte = if store.size()? >= 1 {
            let mut one = [0u8; 1];
            store.read(0, &mut one)?;
            Some(one[0])
        } else {
            None
        };
        Ok(Self {
            store,
            byte,
            error: None,
        })
    }

    /// The record as it stands.
    #[must_use]
    pub fn byte(&self) -> Option<u8> {
        self.byte
    }

    /// Writes `byte` and makes it durable, unless it is already the record.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails; the record is then unknown, and the
    /// caller must not go on to change the overlay.
    pub fn set(&mut self, byte: u8) -> Result<(), StoreError> {
        if self.byte == Some(byte) {
            return Ok(());
        }
        // Forgotten first: if the write fails half way, nothing is known.
        self.byte = None;
        let result = self
            .store
            .write(0, &[byte])
            .and_then(|()| self.store.flush());
        match result {
            Ok(()) => {
                self.byte = Some(byte);
                Ok(())
            }
            Err(e) => {
                self.error = Some(format!("cannot record the overlay's state: {e}"));
                Err(e)
            }
        }
    }

    /// What the overlay holds, given how many blocks it has.
    #[must_use]
    pub fn state(&self, overlay_blocks: u64) -> OverlayState {
        match (overlay_blocks, self.byte) {
            (0, _) => OverlayState::Empty,
            (_, Some(PRISTINE)) => OverlayState::Imported,
            _ => OverlayState::Used,
        }
    }

    /// The last write failure.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// The root disk as the device sees it: the first write the guest makes
/// records [`USED`] before it goes anywhere.
pub(crate) struct MarkUsed {
    pub disk: Shared<ChunkedDisk>,
    pub marker: Shared<Marker>,
    /// The record is [`USED`] already, so there is nothing left to check.
    pub marked: bool,
}

impl Disk for MarkUsed {
    fn size(&self) -> u64 {
        self.disk.size()
    }

    fn ensure(&mut self, offset: u64, len: u64, write: bool) -> Result<Ready, DiskError> {
        self.disk.ensure(offset, len, write)
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        self.disk.read(offset, buf)
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        if !self.marked {
            // A write that cannot be recorded is refused: the guest sees an
            // I/O error, and the page the marker's message.
            self.marker.lock().set(USED).map_err(|_| DiskError)?;
            self.marked = true;
        }
        self.disk.write(offset, data)
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.disk.flush()
    }
}

#[cfg(test)]
mod tests {
    use rvpod_storage::MemoryStore;

    use super::*;

    fn marker(store: &MemoryStore) -> Marker {
        Marker::open(Box::new(store.clone())).unwrap()
    }

    #[test]
    fn the_state_follows_the_record_and_the_blocks() {
        let store = MemoryStore::new();
        let mut m = marker(&store);
        assert_eq!(m.state(0), OverlayState::Empty);
        // Blocks with no record are from before there was one.
        assert_eq!(m.state(3), OverlayState::Used);
        m.set(PRISTINE).unwrap();
        assert_eq!(m.state(3), OverlayState::Imported);
        assert_eq!(m.state(0), OverlayState::Empty);
        m.set(USED).unwrap();
        assert_eq!(m.state(3), OverlayState::Used);
        // A stale USED on an overlay that has been emptied costs nothing.
        assert_eq!(m.state(0), OverlayState::Empty);
        // And it is what a reopen reads.
        assert_eq!(marker(&store).byte(), Some(USED));
    }

    #[test]
    fn a_record_that_was_not_made_durable_is_not_there() {
        let store = MemoryStore::new();
        let mut m = marker(&store);
        m.set(PRISTINE).unwrap();
        assert_eq!(marker(&store.crashed()).byte(), Some(PRISTINE));
        // Written, and not yet flushed: a crash loses it, which is why `set`
        // flushes before it returns.
        let raw = MemoryStore::new();
        let mut raw_store: Box<dyn Store + Send> = Box::new(raw.clone());
        raw_store.write(0, &[USED]).unwrap();
        assert_eq!(marker(&raw.crashed()).byte(), None);
    }
}
