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
//!
//! Nothing is cached about the record. A flag read once at start-up goes
//! stale the moment a restore writes [`PRISTINE`] over a leftover [`USED`],
//! and the guest's writes after it would then go unmarked and be thrown away
//! by the next load. So every guest write looks at the record as it is now:
//! one byte compare under an uncontended lock. A leftover [`USED`] on an empty
//! overlay is also cleared when the disk is attached ([`Marker::clear`]),
//! together with the overlay having been emptied (a new root disk, a damaged
//! overlay) or never written (a crash between the mark and the block).
//!
//! **The host phase.** After a restore the guest runs for a short while
//! before the user is handed it: the reseed. Whatever it writes then (a
//! journal commit) is the host's doing, not the user's, so in the host phase
//! writes leave the record at [`PRISTINE`]. If the reseed fails, the overlay
//! is still the host's to empty before the cold boot. The phase ends when the
//! reseed is answered ([`Marker::end_host_phase`]).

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
    /// A restored guest is being reseeded: its writes are the host's.
    host_phase: bool,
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
            host_phase: false,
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

    /// Forgets the record, durably. For a leftover [`USED`] on an overlay
    /// that has no blocks.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails; the record is then unknown.
    pub fn clear(&mut self) -> Result<(), StoreError> {
        self.byte = None;
        self.store.truncate(0)?;
        self.store.flush()
    }

    /// Starts the host phase: guest writes keep the record as it is.
    pub fn begin_host_phase(&mut self) {
        self.host_phase = true;
    }

    /// Ends the host phase: the next guest write records [`USED`].
    pub fn end_host_phase(&mut self) {
        self.host_phase = false;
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
    disk: Shared<ChunkedDisk>,
    marker: Shared<Marker>,
}

impl MarkUsed {
    pub(crate) fn new(disk: Shared<ChunkedDisk>, marker: Shared<Marker>) -> Self {
        Self { disk, marker }
    }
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
        {
            let mut marker = self.marker.lock();
            // A write that cannot be recorded is refused: the guest sees an
            // I/O error, and the page the marker's message.
            if !marker.host_phase && marker.byte() != Some(USED) {
                marker.set(USED).map_err(|_| DiskError)?;
            }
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
