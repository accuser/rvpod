//! The disks in a snapshot: which base image each was taken against, and the
//! blocks the guest had written over it.
//!
//! The guest's RAM holds its page cache and filesystem state for the disk as
//! it was at snapshot time, which is the base image plus everything the guest
//! wrote while booting (Alpine mounts its root read-write, so the superblock
//! and the journal change). So the snapshot records, per disk, the base
//! image's identity and the overlay delta. A restore recreates exactly that
//! overlay, and refuses a disk whose base is a different image.
//!
//! # Layout
//!
//! A `u32` count of disks, then for each, in slot order:
//!
//! | Field | Type |
//! | --- | --- |
//! | virtio slot | `u32` |
//! | base image identity (the chunk manifest's id) | 32 bytes |
//! | image size | `u64` |
//! | block size (4096) | `u32` |
//! | number of overlay blocks | `u32` |
//! | block numbers, ascending | `u32` each |
//! | compressed length | `u32` |
//! | one zstd frame of the blocks' contents, back to back | bytes |

use rvpod_state::{Reader, StateError, Writer};
use rvpod_storage::{BLOCK, OverlayDelta};

use crate::Error;
use crate::compress::{Compressor, decompress_exact};

/// One disk's record.
#[derive(Debug)]
pub(crate) struct Entry<'a> {
    pub slot: usize,
    pub base_id: [u8; 32],
    pub image_size: u64,
    pub blocks: Vec<u64>,
    pub frame: &'a [u8],
}

/// What a disk's record says, for reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskInfo {
    pub slot: usize,
    pub base_id: [u8; 32],
    pub image_size: u64,
    /// Blocks in the overlay delta.
    pub blocks: u64,
    /// Bytes of the delta once compressed.
    pub compressed: u64,
}

pub(crate) struct Disk<'a> {
    pub slot: usize,
    pub base_id: [u8; 32],
    pub image_size: u64,
    pub delta: &'a OverlayDelta,
}

pub(crate) fn encode(disks: &[Disk<'_>], compressor: &dyn Compressor) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(disks.len() as u32);
    for disk in disks {
        w.u32(disk.slot as u32);
        w.raw(&disk.base_id);
        w.u64(disk.image_size);
        w.u32(BLOCK as u32);
        w.u32(disk.delta.blocks.len() as u32);
        for &block in &disk.delta.blocks {
            w.u32(u32::try_from(block).expect("a block number under 2^32"));
        }
        let frame = if disk.delta.blocks.is_empty() {
            Vec::new()
        } else {
            compressor.compress(&disk.delta.data)
        };
        w.bytes(&frame);
    }
    w.into_vec()
}

pub(crate) fn parse(section: &[u8]) -> Result<Vec<Entry<'_>>, StateError> {
    let mut r = Reader::new(section);
    let n = r.count(4 + 32 + 8 + 4 + 4 + 4)?;
    let mut entries: Vec<Entry<'_>> = Vec::with_capacity(n);
    for _ in 0..n {
        let slot = r.u32()? as usize;
        let mut base_id = [0u8; 32];
        base_id.copy_from_slice(r.take(32)?);
        let image_size = r.u64()?;
        if u64::from(r.u32()?) != BLOCK {
            return Err(StateError::Invalid("an unsupported overlay block size"));
        }
        let count = r.count(4)?;
        let mut blocks = Vec::with_capacity(count);
        for _ in 0..count {
            blocks.push(u64::from(r.u32()?));
        }
        let frame = r.bytes()?;
        if blocks.windows(2).any(|w| w[0] >= w[1])
            || blocks.last().is_some_and(|&b| (b + 1) * BLOCK > image_size)
        {
            return Err(StateError::Invalid("overlay blocks out of order or range"));
        }
        if blocks.is_empty() != frame.is_empty() {
            return Err(StateError::Invalid("overlay blocks and data disagree"));
        }
        if entries.last().is_some_and(|e| e.slot >= slot) {
            return Err(StateError::Invalid("disks out of slot order"));
        }
        entries.push(Entry {
            slot,
            base_id,
            image_size,
            blocks,
            frame,
        });
    }
    r.finish()?;
    Ok(entries)
}

pub(crate) fn info(section: &[u8]) -> Result<Vec<DiskInfo>, StateError> {
    Ok(parse(section)?
        .iter()
        .map(|e| DiskInfo {
            slot: e.slot,
            base_id: e.base_id,
            image_size: e.image_size,
            blocks: e.blocks.len() as u64,
            compressed: e.frame.len() as u64,
        })
        .collect())
}

impl Entry<'_> {
    /// Decompresses the delta.
    pub(crate) fn delta(&self) -> Result<OverlayDelta, Error> {
        let len = self
            .blocks
            .len()
            .checked_mul(BLOCK as usize)
            .ok_or_else(|| Error::Decompress {
                what: "disk overlay",
                why: "too many blocks".to_owned(),
            })?;
        let mut data = vec![0u8; len];
        if !data.is_empty() {
            decompress_exact(self.frame, &mut data).map_err(|why| Error::Decompress {
                what: "disk overlay",
                why,
            })?;
        }
        Ok(OverlayDelta {
            blocks: self.blocks.clone(),
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::PureRust;

    #[test]
    fn a_delta_round_trips() {
        let delta = OverlayDelta {
            blocks: vec![2, 9],
            data: (0..2 * BLOCK as usize).map(|i| (i % 251) as u8).collect(),
        };
        let section = encode(
            &[Disk {
                slot: 0,
                base_id: [7; 32],
                image_size: 16 * BLOCK,
                delta: &delta,
            }],
            &PureRust,
        );
        let entries = parse(&section).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].base_id, [7; 32]);
        assert_eq!(entries[0].delta().unwrap(), delta);
        assert_eq!(info(&section).unwrap()[0].blocks, 2);
        assert!(parse(&section[..section.len() - 1]).is_err());
    }
}
