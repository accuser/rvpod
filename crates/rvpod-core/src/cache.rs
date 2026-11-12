//! The decoded-instruction cache.
//!
//! A direct-mapped table from instruction address to its raw bits and
//! decoded form, so a hit skips both the fetch and the decode. Entries are
//! keyed by physical address (in phase 2 this becomes the translated
//! address).
//!
//! Correctness depends on invalidation: the hart invalidates the entries a
//! store overlaps, `FENCE.I` flushes everything, and the host must call
//! [`crate::Hart::flush_decode_cache`] after writing guest memory itself
//! (loading an image, restoring a snapshot, device DMA).

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::decode::{Decoded, Op};

const ENTRIES: usize = 4096;

/// An address no instruction can have (instructions are 2-byte aligned).
const EMPTY: u64 = 1;

#[derive(Clone, Copy)]
struct Entry {
    pc: u64,
    raw: u32,
    decoded: Decoded,
}

const EMPTY_ENTRY: Entry = Entry {
    pc: EMPTY,
    raw: 0,
    decoded: Decoded {
        op: Op::Illegal,
        len: 4,
    },
};

#[derive(Clone)]
pub(crate) struct DecodeCache {
    entries: Vec<Entry>,
}

impl fmt::Debug for DecodeCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let used = self.entries.iter().filter(|e| e.pc != EMPTY).count();
        write!(f, "DecodeCache {{ {used} of {ENTRIES} entries in use }}")
    }
}

impl DecodeCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: vec![EMPTY_ENTRY; ENTRIES],
        }
    }

    const fn index(pc: u64) -> usize {
        (pc >> 1) as usize & (ENTRIES - 1)
    }

    #[inline]
    pub(crate) fn get(&self, pc: u64) -> Option<(u32, Decoded)> {
        let entry = &self.entries[Self::index(pc)];
        (entry.pc == pc).then_some((entry.raw, entry.decoded))
    }

    #[inline]
    pub(crate) fn insert(&mut self, pc: u64, raw: u32, decoded: Decoded) {
        self.entries[Self::index(pc)] = Entry { pc, raw, decoded };
    }

    /// Drops every entry for an instruction that overlaps `[addr, addr + len)`.
    /// An instruction is at most 4 bytes, so it can start up to 2 bytes
    /// before the write.
    pub(crate) fn invalidate(&mut self, addr: u64, len: usize) {
        let end = addr.wrapping_add(len as u64);
        let mut pc = addr.saturating_sub(2) & !1;
        while pc < end {
            let entry = &mut self.entries[Self::index(pc)];
            if entry.pc == pc {
                entry.pc = EMPTY;
            }
            pc += 2;
        }
    }

    pub(crate) fn flush(&mut self) {
        self.entries.fill(EMPTY_ENTRY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOP: Decoded = Decoded {
        op: Op::Fence,
        len: 4,
    };

    #[test]
    fn stores_invalidate_overlapping_instructions() {
        let mut cache = DecodeCache::new();
        for pc in [0x100, 0x104, 0x108] {
            cache.insert(pc, 0x13, NOP);
        }
        // A byte store into the last byte of the instruction at 0x104.
        cache.invalidate(0x107, 1);
        assert!(cache.get(0x100).is_some());
        assert!(cache.get(0x104).is_none());
        assert!(cache.get(0x108).is_some());
        // A store that starts at the second half of 0x108's encoding.
        cache.invalidate(0x10a, 2);
        assert!(cache.get(0x108).is_none());
    }

    #[test]
    fn aliasing_entries_do_not_hit() {
        let mut cache = DecodeCache::new();
        cache.insert(0x100, 0x13, NOP);
        assert!(cache.get(0x100 + 2 * ENTRIES as u64).is_none());
    }
}
