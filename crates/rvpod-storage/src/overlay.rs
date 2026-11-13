//! A disk's overlay as a value: what a snapshot saves and restores.
//!
//! A guest's writes never reach the base image; they land in a
//! copy-on-write overlay of 4 KiB blocks. The guest's RAM (its page cache
//! and filesystem state) describes the disk *as it was when the snapshot was
//! taken*, so a snapshot must carry the overlay with it, and name the base
//! image it applies to. [`OverlayDisk`] is how a host hands either to
//! `rvpod-snapshot` and takes them back.

use crate::manifest::{BLOCK, Digest};
use crate::store::StoreError;

/// The blocks a guest has written over a base image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayDelta {
    /// Block numbers (block `n` is bytes `n * 4096 ..` of the image), in
    /// ascending order, each once.
    pub blocks: Vec<u64>,
    /// The blocks' contents, one after another, in the same order.
    pub data: Vec<u8>,
}

impl OverlayDelta {
    /// Checks the delta is well formed for an image of `image_size` bytes.
    ///
    /// # Errors
    /// Says what is wrong: the data is not the right length, the blocks are
    /// not ascending, or one lies outside the image.
    pub fn check(&self, image_size: u64) -> Result<(), &'static str> {
        if self.data.len() as u64 != self.blocks.len() as u64 * BLOCK {
            return Err("the overlay's data does not match its block list");
        }
        if self.blocks.windows(2).any(|w| w[0] >= w[1]) {
            return Err("the overlay's blocks are not in ascending order");
        }
        if self
            .blocks
            .last()
            .is_some_and(|&last| (last + 1) * BLOCK > image_size)
        {
            return Err("an overlay block lies beyond the end of the image");
        }
        Ok(())
    }
}

/// A disk with a base image and an overlay, as a snapshot sees it.
pub trait OverlayDisk {
    /// The identity of the base image: the chunk manifest's id. The same
    /// image chunked the same way has the same id, whichever host holds it.
    fn base_id(&self) -> Digest;

    /// The image's size in bytes.
    fn image_size(&self) -> u64;

    /// The blocks written since the base, in block order.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    fn export_overlay(&mut self) -> Result<OverlayDelta, StoreError>;

    /// Makes the overlay exactly `delta`, discarding whatever it held.
    ///
    /// # Errors
    /// [`StoreError`] if the delta does not fit the image, or the host
    /// fails (the overlay is then in no usable state, and the caller must
    /// put the old one back or discard the disk).
    fn import_overlay(&mut self, delta: &OverlayDelta) -> Result<(), StoreError>;
}
