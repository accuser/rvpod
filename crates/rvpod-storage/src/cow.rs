//! A copy-on-write layer over a read-only disk, held in memory.
//!
//! The snapshot builder needs the guest to be able to write to its root disk
//! without touching the image on the host: the base must stay pristine so
//! the snapshot's disk identity stays true. [`CowDisk`] gives that for any
//! [`Disk`] (a plain image file natively, a [`MemoryDisk`] in tests): reads
//! see the guest's own writes, and the writes themselves are 4 KiB blocks in
//! memory that a snapshot saves as its overlay delta ([`OverlayDisk`]).
//!
//! [`MemoryDisk`]: rvpod_devices::virtio::MemoryDisk

use std::collections::BTreeMap;

use rvpod_devices::virtio::{Disk, DiskError};

use crate::manifest::{BLOCK, Digest};
use crate::overlay::{OverlayDelta, OverlayDisk};
use crate::store::StoreError;

const BLOCK_LEN: usize = BLOCK as usize;

/// A read-only base disk with the guest's writes held over it in memory.
pub struct CowDisk {
    base: Box<dyn Disk + Send>,
    id: Digest,
    size: u64,
    blocks: BTreeMap<u64, Box<[u8; BLOCK_LEN]>>,
}

impl std::fmt::Debug for CowDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CowDisk")
            .field("size", &self.size)
            .field("blocks", &self.blocks.len())
            .finish_non_exhaustive()
    }
}

impl CowDisk {
    /// Layers writes over `base`, whose identity is `id` (see
    /// [`OverlayDisk::base_id`]; for a plain image, the manifest id of
    /// [`chunk_image`](crate::chunk_image) over it). `base` is never
    /// written.
    #[must_use]
    pub fn new(base: Box<dyn Disk + Send>, id: Digest) -> Self {
        let size = base.size();
        Self {
            base,
            id,
            size,
            blocks: BTreeMap::new(),
        }
    }

    /// How many blocks the guest has written.
    #[must_use]
    pub fn blocks(&self) -> usize {
        self.blocks.len()
    }
}

impl Disk for CowDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        let end = offset.checked_add(buf.len() as u64).ok_or(DiskError)?;
        if end > self.size {
            return Err(DiskError);
        }
        if buf.is_empty() {
            return Ok(());
        }
        self.base.read(offset, buf)?;
        for (&block, bytes) in self.blocks.range(offset / BLOCK..=(end - 1) / BLOCK) {
            let start = block * BLOCK;
            let from = offset.max(start);
            let to = end.min(start + BLOCK);
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&bytes[(from - start) as usize..(to - start) as usize]);
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        let end = offset.checked_add(data.len() as u64).ok_or(DiskError)?;
        if end > self.size {
            return Err(DiskError);
        }
        if data.is_empty() {
            return Ok(());
        }
        for block in offset / BLOCK..=(end - 1) / BLOCK {
            let start = block * BLOCK;
            let from = offset.max(start);
            let to = end.min(start + BLOCK);
            if !self.blocks.contains_key(&block) {
                // A block the write only partly covers keeps what the base
                // has for the rest of it.
                let mut fresh = Box::new([0u8; BLOCK_LEN]);
                self.base.read(start, &mut fresh[..])?;
                self.blocks.insert(block, fresh);
            }
            if let Some(bytes) = self.blocks.get_mut(&block) {
                bytes[(from - start) as usize..(to - start) as usize]
                    .copy_from_slice(&data[(from - offset) as usize..(to - offset) as usize]);
            }
        }
        Ok(())
    }
}

impl OverlayDisk for CowDisk {
    fn base_id(&self) -> Digest {
        self.id
    }

    fn image_size(&self) -> u64 {
        self.size
    }

    fn export_overlay(&mut self) -> Result<OverlayDelta, StoreError> {
        let mut delta = OverlayDelta::default();
        for (&block, bytes) in &self.blocks {
            delta.blocks.push(block);
            delta.data.extend_from_slice(&bytes[..]);
        }
        Ok(delta)
    }

    fn import_overlay(&mut self, delta: &OverlayDelta) -> Result<(), StoreError> {
        delta
            .check(self.size)
            .map_err(|why| StoreError(why.to_owned()))?;
        self.blocks = delta
            .blocks
            .iter()
            .zip(delta.data.chunks_exact(BLOCK_LEN))
            .map(|(&block, bytes)| {
                let mut fresh = Box::new([0u8; BLOCK_LEN]);
                fresh.copy_from_slice(bytes);
                (block, fresh)
            })
            .collect();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rvpod_devices::virtio::MemoryDisk;

    use super::*;

    fn disk() -> CowDisk {
        let base: Vec<u8> = (0..8 * BLOCK_LEN)
            .map(|i| (i / BLOCK_LEN) as u8 + 1)
            .collect();
        CowDisk::new(Box::new(MemoryDisk(base)), [9; 32])
    }

    #[test]
    fn writes_are_seen_by_reads_and_never_reach_the_base() {
        let mut disk = disk();
        // A write across a block boundary, partly covering both blocks.
        disk.write(BLOCK - 4, &[0xaa; 8]).unwrap();
        let mut buf = [0u8; 16];
        disk.read(BLOCK - 8, &mut buf).unwrap();
        assert_eq!(
            buf,
            [
                1, 1, 1, 1, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 2, 2, 2, 2
            ]
        );
        assert_eq!(disk.blocks(), 2);
        // Untouched blocks come from the base.
        disk.read(5 * BLOCK, &mut buf).unwrap();
        assert_eq!(buf, [6; 16]);
        assert!(disk.write(8 * BLOCK, &[0]).is_err());
    }

    #[test]
    fn the_overlay_round_trips_and_is_replaced_wholesale() {
        let mut a = disk();
        a.write(3 * BLOCK, &[7; 4096]).unwrap();
        a.write(BLOCK + 5, &[8]).unwrap();
        let delta = a.export_overlay().unwrap();
        assert_eq!(delta.blocks, [1, 3]);
        assert_eq!(delta.check(a.image_size()), Ok(()));

        let mut b = disk();
        b.write(6 * BLOCK, &[1]).unwrap();
        b.import_overlay(&delta).unwrap();
        assert_eq!(b.export_overlay().unwrap(), delta, "block 6 is gone");
        let mut buf = [0u8; 1];
        b.read(BLOCK + 5, &mut buf).unwrap();
        assert_eq!(buf, [8]);
        b.read(6 * BLOCK, &mut buf).unwrap();
        assert_eq!(buf, [7]);

        let mut bad = delta.clone();
        bad.blocks = vec![3, 1];
        assert!(b.import_overlay(&bad).is_err());
        bad.blocks = vec![1, 8];
        assert!(b.import_overlay(&bad).is_err());
    }
}
