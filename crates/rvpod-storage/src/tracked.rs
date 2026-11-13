//! A data file plus a persisted record of which of its units hold valid data.
//!
//! Both the chunk cache (one unit per chunk) and the copy-on-write overlay
//! (one unit per 4 KiB block) are this.
//!
//! # Dense layout
//!
//! Units are stored in the order they first arrive: the first unit written
//! goes to slot 0 of the data file, the next new one to slot 1, and so on.
//! The file is as long as the data it holds, never as long as the image. The
//! first design put unit `i` at byte `i * unit`, a sparse file, and that is
//! wrong for browsers: the three engines (Chromium, Firefox and Safari's) all count a sparse file
//! at its full length against the origin's storage quota (measured with
//! `navigator.storage.estimate()`: a few MiB of fetched chunks cost 539 MiB
//! in Chromium and 275 MiB in Firefox, because the cache and the overlay each
//! had a write near the end of a 256 MiB image). With slots, the cost is
//! what was written.
//!
//! # The map
//!
//! The map file is a header and then one 8-byte entry per slot: which unit
//! the slot holds, and a check value over the unit and the slot. The entries
//! are an append-only log. They are read back in order until one fails its
//! check, so a half-written tail (the last write was torn) just ends the log:
//! the units after it are lost, and they were never flushed. Nothing else in
//! the file can be half-trusted, which is why each entry carries its own
//! check instead of the log relying on a length that may not have reached
//! storage.
//!
//! # Consistency
//!
//! A unit's entry is appended only after its data has been written, and the
//! entries reach storage only after the data has been flushed
//! ([`Tracked::persist`]). So whatever a crash leaves behind, no persisted
//! entry refers to data that was never made durable. Entries are only ever
//! appended, and a slot is never reused, so a torn log is always a valid
//! shorter one. What a crash can lose is what was written since the last
//! persist, as a disk's volatile write cache can lose what was never
//! flushed.
//!
//! The header names the unit size, the image size and a key (the manifest's
//! identity). A file that is not trusted is emptied and started afresh, and
//! [`Tracked::open`] says why ([`Start`]): it is for another base image, or
//! it is damaged. The two are different things to tell a user, so they are
//! told apart.

use crate::store::{Store, StoreError};

const MAGIC: &[u8; 8] = b"RVPODMAP";
const VERSION: u32 = 2;
const HEADER_LEN: usize = 56;
const ENTRY_LEN: usize = 8;
/// A unit with no slot.
const ABSENT: u32 = u32::MAX;

/// What [`Tracked::open`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// An earlier session's files, intact and for this image.
    Resumed,
    /// There were none: first use.
    Created,
    /// The files belong to another base image (same format, different
    /// key). They were discarded.
    NewImage,
    /// The map is unreadable: wrong size, bad magic, another format, or
    /// entries that cannot be ours. Whatever it held was discarded.
    Damaged,
}

/// The check value of the entry that says slot `slot` holds `unit`. The top
/// bit is always set, so a block of zeros (what a file extended but never
/// written reads as) is never a valid entry.
fn check(unit: u32, slot: u32) -> u32 {
    let mixed = (u64::from(unit) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (u64::from(slot) + 1).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    ((mixed >> 32) as u32) | 0x8000_0000
}

fn entry(unit: u32, slot: u32) -> [u8; ENTRY_LEN] {
    let mut bytes = [0u8; ENTRY_LEN];
    bytes[..4].copy_from_slice(&unit.to_le_bytes());
    bytes[4..].copy_from_slice(&check(unit, slot).to_le_bytes());
    bytes
}

/// A data file and the persisted record of which units of it are valid.
pub struct Tracked {
    data: Box<dyn Store + Send>,
    map: Box<dyn Store + Send>,
    unit: u64,
    image_size: u64,
    key: [u8; 32],
    /// The slot of each unit, or [`ABSENT`].
    slot_of: Vec<u32>,
    /// The unit each slot holds, in the order slots were handed out. This
    /// is the map file's content.
    slots: Vec<u32>,
    /// How many of `slots` are in the map on storage.
    persisted: usize,
    /// Data has been written since the last [`Tracked::persist`], whether
    /// or not it took a new slot: rewriting a block the overlay already
    /// holds still has to reach storage when the guest flushes.
    data_dirty: bool,
}

impl std::fmt::Debug for Tracked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tracked")
            .field("unit", &self.unit)
            .field("present", &self.slots.len())
            .finish_non_exhaustive()
    }
}

impl Tracked {
    fn header(&self) -> Vec<u8> {
        let mut h = Vec::with_capacity(HEADER_LEN);
        h.extend_from_slice(MAGIC);
        h.extend_from_slice(&VERSION.to_le_bytes());
        h.extend_from_slice(&u32::try_from(self.unit).unwrap_or(u32::MAX).to_le_bytes());
        h.extend_from_slice(&self.image_size.to_le_bytes());
        h.extend_from_slice(&self.key);
        h
    }

    fn units(&self) -> u64 {
        self.slot_of.len() as u64
    }

    /// Opens the data file and its map for an image of `image_size` bytes
    /// in units of `unit`, belonging to `key`. If the map is missing,
    /// damaged or belongs to something else, both files are emptied:
    /// nothing in them is used. [`Start`] says which.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn open(
        data: Box<dyn Store + Send>,
        map: Box<dyn Store + Send>,
        unit: u64,
        image_size: u64,
        key: [u8; 32],
    ) -> Result<(Self, Start), StoreError> {
        let units = usize::try_from(image_size.div_ceil(unit)).unwrap_or(0);
        let mut this = Self {
            data,
            map,
            unit,
            image_size,
            key,
            slot_of: vec![ABSENT; units],
            slots: Vec::new(),
            persisted: 0,
            data_dirty: false,
        };
        let start = this.load()?;
        if start == Start::Resumed {
            return Ok((this, start));
        }
        // Start afresh. Emptying the data first means a crash part-way
        // leaves a map that still does not match, and the next open
        // starts afresh again.
        this.slot_of.fill(ABSENT);
        this.slots.clear();
        this.persisted = 0;
        this.data.truncate(0)?;
        this.map.truncate(0)?;
        let header = this.header();
        this.map.write(0, &header)?;
        this.map.flush()?;
        Ok((this, start))
    }

    /// Reads the map if it is intact and for this image, and says what
    /// there was.
    fn load(&mut self) -> Result<Start, StoreError> {
        let want = self.header();
        let map_len = self.map.size()?;
        if map_len == 0 {
            return Ok(Start::Created);
        }
        if map_len < HEADER_LEN as u64 {
            return Ok(Start::Damaged);
        }
        let mut header = vec![0u8; HEADER_LEN];
        self.map.read(0, &mut header)?;
        // The format, unit and image size, which come before the key.
        if header[..24] != want[..24] {
            return Ok(Start::Damaged);
        }
        if header[24..] != want[24..] {
            return Ok(Start::NewImage);
        }
        // More entries than units cannot be right, but a map that long is
        // read only as far as it can hold entries.
        let room = usize::try_from((map_len - HEADER_LEN as u64) / ENTRY_LEN as u64)
            .unwrap_or(usize::MAX)
            .min(self.slot_of.len() + 1);
        let mut bytes = vec![0u8; room * ENTRY_LEN];
        self.map.read(HEADER_LEN as u64, &mut bytes)?;
        for (slot, raw) in bytes.chunks_exact(ENTRY_LEN).enumerate() {
            let slot = u32::try_from(slot).unwrap_or(u32::MAX);
            let unit = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            let sum = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
            if sum != check(unit, slot) {
                // The end of the log: a torn or never-written tail.
                break;
            }
            // An entry that passes its check but cannot be ours.
            let Some(place) = self.slot_of.get_mut(unit as usize) else {
                return Ok(Start::Damaged);
            };
            if *place != ABSENT {
                return Ok(Start::Damaged);
            }
            *place = slot;
            self.slots.push(unit);
        }
        if self.slots.len() > self.slot_of.len() {
            return Ok(Start::Damaged);
        }
        self.persisted = self.slots.len();
        // The data must reach as far as the last entry needs. It is flushed
        // before its entries, so a shorter file means data was lost or
        // truncated behind our back, and the units it held would read as
        // zeros. The last unit of the image may be short.
        if let Some((slot, &unit)) = self.slots.iter().enumerate().next_back() {
            let start = u64::try_from(slot).unwrap_or(u64::MAX) * self.unit;
            let len = self.unit.min(self.image_size - u64::from(unit) * self.unit);
            if self.data.size()? < start + len {
                return Ok(Start::Damaged);
            }
        }
        // Drop what follows the valid entries, in both files. A stale entry
        // left in the map's tail would otherwise come back to life when the
        // log grows over it; data past the last slot is of units that never
        // got an entry, so it is of no use.
        let map_end = (HEADER_LEN + self.persisted * ENTRY_LEN) as u64;
        if map_len > map_end {
            self.map.truncate(map_end)?;
            self.map.flush()?;
        }
        let data_end = self.persisted as u64 * self.unit;
        if self.data.size()? > data_end {
            self.data.truncate(data_end)?;
        }
        Ok(Start::Resumed)
    }

    /// Forgets every unit and empties both files, leaving a valid, empty
    /// map for the same image. Used to replace the overlay wholesale (a
    /// snapshot restore). Truncating the data first means a crash part-way
    /// leaves a map that refers to data that is gone, which the next open
    /// finds damaged and starts afresh from.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn reset(&mut self) -> Result<(), StoreError> {
        self.slot_of.fill(ABSENT);
        self.slots.clear();
        self.persisted = 0;
        self.data_dirty = false;
        self.data.truncate(0)?;
        self.data.flush()?;
        self.map.truncate(0)?;
        let header = self.header();
        self.map.write(0, &header)?;
        self.map.flush()
    }

    /// The units that hold data, in ascending order.
    pub fn present(&self) -> impl Iterator<Item = u64> + '_ {
        self.slot_of
            .iter()
            .enumerate()
            .filter(|&(_, &slot)| slot != ABSENT)
            .map(|(unit, _)| unit as u64)
    }

    /// The size of a unit in bytes.
    #[must_use]
    pub fn unit(&self) -> u64 {
        self.unit
    }

    /// Whether unit `unit` holds valid data.
    #[must_use]
    pub fn has(&self, unit: u64) -> bool {
        usize::try_from(unit)
            .ok()
            .and_then(|i| self.slot_of.get(i))
            .is_some_and(|&slot| slot != ABSENT)
    }

    /// How many units hold valid data.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.slots.len() as u64
    }

    /// Reads `buf.len()` bytes of the image's address space starting at
    /// `offset`. Every unit the range touches must be present.
    ///
    /// # Errors
    /// [`StoreError`] if a unit is absent, or the host fails.
    pub fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        let end = offset + buf.len() as u64;
        let mut pos = offset;
        while pos < end {
            let unit = pos / self.unit;
            let slot = self
                .slot_of
                .get(unit as usize)
                .copied()
                .filter(|&s| s != ABSENT)
                .ok_or_else(|| StoreError(format!("unit {unit} is not present")))?;
            // Extend the run while the next unit's slot follows this one's.
            let mut stop = (unit + 1) * self.unit;
            let mut last = slot;
            while stop < end {
                let next = self.slot_of.get((stop / self.unit) as usize).copied();
                if next != Some(last + 1) {
                    break;
                }
                last += 1;
                stop += self.unit;
            }
            let stop = stop.min(end);
            let at = u64::from(slot) * self.unit + pos % self.unit;
            self.data.read(
                at,
                &mut buf[(pos - offset) as usize..(stop - offset) as usize],
            )?;
            pos = stop;
        }
        Ok(())
    }

    /// Writes `bytes` at `offset` in the image's address space, giving every
    /// unit it touches that is new the next free slot, and marks those units
    /// present once all the data is written: a unit never counts before its
    /// data is there.
    ///
    /// A new unit must be written whole (or, for the image's last unit, up
    /// to the end of the image): the rest of a slot is not cleared.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails; nothing is marked then.
    pub fn write(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StoreError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let end = offset + bytes.len() as u64;
        let (first, last) = (offset / self.unit, (end - 1) / self.unit);
        if last >= self.units() {
            return Err(StoreError(format!("unit {last} is beyond the image")));
        }
        let mut next_slot = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
        let mut fresh: Vec<u32> = Vec::new();
        // Runs of consecutive slots become one write each.
        let mut run: Option<(u64, u64, u64)> = None; // (physical start, from, to) in `bytes`
        let mut previous: Option<u32> = None;
        for unit in first..=last {
            let from = (unit * self.unit).max(offset);
            let to = ((unit + 1) * self.unit).min(end);
            let slot = match self.slot_of[unit as usize] {
                ABSENT => {
                    debug_assert!(
                        from == unit * self.unit
                            && (to == (unit + 1) * self.unit || to == self.image_size),
                        "a new unit is written whole"
                    );
                    let slot = next_slot;
                    next_slot += 1;
                    fresh.push(u32::try_from(unit).unwrap_or(u32::MAX));
                    slot
                }
                slot => slot,
            };
            let physical = u64::from(slot) * self.unit + (from - unit * self.unit);
            match (&mut run, previous) {
                (Some((_, _, stop)), Some(prev)) if prev + 1 == slot && *stop == from => {
                    *stop = to;
                }
                _ => {
                    if let Some((at, a, b)) = run.take() {
                        self.data
                            .write(at, &bytes[(a - offset) as usize..(b - offset) as usize])?;
                    }
                    run = Some((physical, from, to));
                }
            }
            previous = Some(slot);
        }
        if let Some((at, a, b)) = run {
            self.data
                .write(at, &bytes[(a - offset) as usize..(b - offset) as usize])?;
        }
        self.data_dirty = true;
        for unit in fresh {
            self.slot_of[unit as usize] = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
            self.slots.push(unit);
        }
        Ok(())
    }

    /// Makes everything written so far durable: the data first, then the
    /// map entries that refer to it. The data is flushed if anything was
    /// written, even over units already present (a rewritten journal
    /// block, say); of the map, only the new entries are written.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails; the map on storage is then still a
    /// valid, shorter one.
    pub fn persist(&mut self) -> Result<(), StoreError> {
        if self.data_dirty {
            self.data.flush()?;
            self.data_dirty = false;
        }
        if self.persisted < self.slots.len() {
            let mut bytes = Vec::with_capacity((self.slots.len() - self.persisted) * ENTRY_LEN);
            for slot in self.persisted..self.slots.len() {
                let slot_number = u32::try_from(slot).unwrap_or(u32::MAX);
                bytes.extend_from_slice(&entry(self.slots[slot], slot_number));
            }
            self.map
                .write((HEADER_LEN + self.persisted * ENTRY_LEN) as u64, &bytes)?;
            self.map.flush()?;
            self.persisted = self.slots.len();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;

    const KEY: [u8; 32] = [1; 32];
    const UNIT: u64 = 4096;

    fn open(data: &MemoryStore, map: &MemoryStore, key: [u8; 32]) -> (Tracked, Start) {
        Tracked::open(
            Box::new(data.clone()),
            Box::new(map.clone()),
            UNIT,
            64 * UNIT,
            key,
        )
        .unwrap()
    }

    fn unit(tracked: &mut Tracked, unit: u64) -> Vec<u8> {
        let mut buf = vec![0u8; UNIT as usize];
        tracked.read(unit * UNIT, &mut buf).unwrap();
        buf
    }

    #[test]
    fn a_new_file_is_empty_and_says_it_started_afresh() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (tracked, start) = open(&data, &map, KEY);
        assert_eq!(start, Start::Created);
        assert_eq!(tracked.count(), 0);
        assert!(!tracked.has(0));
    }

    #[test]
    fn what_was_persisted_survives_a_reopen() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(3 * UNIT, &[9; 8192]).unwrap();
        tracked.persist().unwrap();

        let (mut again, start) = open(&data, &map, KEY);
        assert_eq!(start, Start::Resumed);
        assert!(again.has(3) && again.has(4) && !again.has(2) && !again.has(5));
        assert_eq!(again.count(), 2);
        assert_eq!(&unit(&mut again, 4)[..4], &[9; 4]);
    }

    #[test]
    fn the_file_is_as_long_as_what_it_holds_not_as_the_image() {
        // The reason for slots: units far apart in the image sit side by
        // side in the file, so no engine counts a hole against the quota.
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(60 * UNIT, &[1; 4096]).unwrap();
        tracked.write(2 * UNIT, &[2; 4096]).unwrap();
        tracked.write(33 * UNIT, &[3; 4096]).unwrap();
        tracked.persist().unwrap();
        assert_eq!(data.clone().size().unwrap(), 3 * UNIT);
        assert_eq!(
            map.clone().size().unwrap(),
            (HEADER_LEN + 3 * ENTRY_LEN) as u64
        );

        // And each is still read from where it was written.
        let (mut again, start) = open(&data, &map, KEY);
        assert_eq!(start, Start::Resumed);
        assert_eq!(unit(&mut again, 60)[0], 1);
        assert_eq!(unit(&mut again, 2)[0], 2);
        assert_eq!(unit(&mut again, 33)[0], 3);
    }

    #[test]
    fn a_read_across_units_in_different_slots_joins_them_up() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        // Units 5 and 6 are adjacent in the image but not in the file.
        tracked.write(6 * UNIT, &[6; 4096]).unwrap();
        tracked.write(5 * UNIT, &[5; 4096]).unwrap();
        let mut buf = vec![0u8; 2 * UNIT as usize];
        tracked.read(5 * UNIT, &mut buf).unwrap();
        assert!(buf[..4096].iter().all(|&b| b == 5));
        assert!(buf[4096..].iter().all(|&b| b == 6));
        // A read that starts and ends inside units.
        let mut part = [0u8; 8];
        tracked.read(5 * UNIT + 4092, &mut part).unwrap();
        assert_eq!(part, [5, 5, 5, 5, 6, 6, 6, 6]);
    }

    #[test]
    fn a_write_over_present_and_new_units_keeps_each_where_it_is() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(UNIT, &[1; 4096]).unwrap();
        // Units 0..=2: 1 is rewritten in place, 0 and 2 take new slots.
        tracked.write(0, &[7; 3 * 4096]).unwrap();
        assert_eq!(tracked.count(), 3);
        for u in 0..3 {
            assert!(unit(&mut tracked, u).iter().all(|&b| b == 7), "unit {u}");
        }
        assert_eq!(data.clone().size().unwrap(), 3 * UNIT);
    }

    #[test]
    fn reading_a_unit_that_is_absent_is_an_error() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(UNIT, &[1; 4096]).unwrap();
        assert!(tracked.read(0, &mut [0u8; 8]).is_err());
        assert!(tracked.read(UNIT, &mut [0u8; 8192]).is_err());
    }

    #[test]
    fn the_last_unit_may_be_short() {
        // An image that is not a whole number of units, as the chunk cache's can be.
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let size = 2 * UNIT + 100;
        let open = || {
            Tracked::open(
                Box::new(data.clone()),
                Box::new(map.clone()),
                UNIT,
                size,
                KEY,
            )
            .unwrap()
        };
        let (mut tracked, _) = open();
        tracked.write(2 * UNIT, &[4; 100]).unwrap();
        tracked.persist().unwrap();
        let (mut again, start) = open();
        assert_eq!(start, Start::Resumed);
        let mut buf = [0u8; 100];
        again.read(2 * UNIT, &mut buf).unwrap();
        assert_eq!(buf, [4; 100]);
        assert!(
            tracked.write(3 * UNIT, &[1; 1]).is_err(),
            "beyond the image"
        );
    }

    #[test]
    fn a_unit_is_not_present_until_persisted_and_a_crash_loses_it() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096]).unwrap();
        tracked.persist().unwrap();
        tracked.write(UNIT, &[2; 4096]).unwrap();
        assert!(tracked.has(1), "present in memory at once");

        // The crash keeps only what was flushed: unit 1 is gone, unit 0 is not.
        let (after, start) = open(&data.crashed(), &map.crashed(), KEY);
        assert_eq!(start, Start::Resumed);
        assert!(after.has(0) && !after.has(1));
    }

    #[test]
    fn a_persisted_entry_never_outruns_its_data() {
        // The data store loses its unflushed tail in a crash, so a map that
        // reached storage must only name units whose data was flushed first.
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        for u in 0..10 {
            tracked.write(u * UNIT, &[u as u8 + 1; 4096]).unwrap();
            if u % 3 == 2 {
                tracked.persist().unwrap();
            }
        }
        let (mut after, _) = open(&data.crashed(), &map.crashed(), KEY);
        for u in 0..10 {
            if after.has(u) {
                assert!(
                    unit(&mut after, u).iter().all(|&b| b == u as u8 + 1),
                    "unit {u}"
                );
            }
        }
        assert_eq!(after.count(), 9); // units 0..=8 were covered by a persist
    }

    #[test]
    fn a_torn_tail_ends_the_log_and_is_cleared_for_the_next_entries() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        for u in 0..4 {
            tracked.write(u * UNIT, &[u as u8 + 1; 4096]).unwrap();
        }
        tracked.persist().unwrap();
        // Tear the third entry (slot 2) in half, as a crash mid-write can.
        let mut torn = map.clone();
        torn.write((HEADER_LEN + 2 * ENTRY_LEN + 4) as u64, &[0, 0, 0, 0])
            .unwrap();

        let (mut after, start) = open(&data, &map, KEY);
        assert_eq!(start, Start::Resumed);
        // Slots 0 and 1 are good; 2 failed its check and 3, though intact,
        // comes after it: the log ends at the first bad entry.
        assert!(after.has(0) && after.has(1) && !after.has(2) && !after.has(3));
        assert_eq!(after.count(), 2);
        assert_eq!(
            map.clone().size().unwrap(),
            (HEADER_LEN + 2 * ENTRY_LEN) as u64
        );
        // Growing the log over the old tail does not bring slot 3 back.
        after.write(9 * UNIT, &[9; 4096]).unwrap();
        after.persist().unwrap();
        let (again, _) = open(&data, &map, KEY);
        assert!(again.has(9) && !again.has(3) && !again.has(2));
        assert_eq!(again.count(), 3);
    }

    #[test]
    fn a_different_key_starts_afresh() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096]).unwrap();
        tracked.persist().unwrap();

        let (other, start) = open(&data, &map, [2; 32]);
        assert_eq!(start, Start::NewImage, "not read through the old overlay");
        assert!(!other.has(0));
        // The old data is gone too, not just unreferenced.
        assert_eq!(data.clone().size().unwrap(), 0);
    }

    /// Makes an overlay with unit 0 present and returns its stores.
    fn persisted() -> (MemoryStore, MemoryStore) {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096]).unwrap();
        tracked.persist().unwrap();
        (data, map)
    }

    #[test]
    fn a_damaged_map_is_reported_as_damaged_not_as_a_new_image() {
        // Bad magic, a different format version (including the first, sparse
        // one), a different unit size, a truncated file, and an entry that
        // passes its check but names a unit the image does not have.
        type Damage = Box<dyn Fn(&mut MemoryStore)>;
        let damage: [(&str, Damage); 5] = [
            ("magic", Box::new(|m| m.write(0, b"garbage!").unwrap())),
            ("version", Box::new(|m| m.write(8, &[1]).unwrap())),
            ("unit", Box::new(|m| m.write(12, &[1]).unwrap())),
            ("short", Box::new(|m| m.truncate(20).unwrap())),
            (
                "stray",
                Box::new(|m| m.write(HEADER_LEN as u64, &entry(64, 0)).unwrap()),
            ),
        ];
        for (name, hurt) in damage {
            let (data, mut map) = persisted();
            hurt(&mut map);
            let (tracked, start) = open(&data, &map, KEY);
            assert_eq!(start, Start::Damaged, "{name}");
            assert_eq!(tracked.count(), 0, "{name}");
            // It started afresh: the next open is an ordinary resume.
            assert_eq!(open(&data, &map, KEY).1, Start::Resumed, "{name}");
        }
    }

    #[test]
    fn data_shorter_than_the_log_needs_means_a_damaged_map() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        for u in 0..3 {
            tracked.write(u * UNIT, &[u as u8 + 1; 4096]).unwrap();
        }
        tracked.persist().unwrap();
        // The data file lost its last slot, as a bad copy or a quota
        // eviction of part of a file might leave it.
        let mut cut = data.clone();
        cut.truncate(2 * UNIT + 100).unwrap();
        let (tracked, start) = open(&data, &map, KEY);
        assert_eq!(start, Start::Damaged);
        assert_eq!(tracked.count(), 0);
        // Started afresh: an ordinary resume next time.
        assert_eq!(open(&data, &map, KEY).1, Start::Resumed);
    }

    #[test]
    fn a_short_last_unit_does_not_make_the_data_too_short() {
        // The image's last unit is 100 bytes, so its slot needs only 100.
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let size = UNIT + 100;
        let open = || {
            Tracked::open(
                Box::new(data.clone()),
                Box::new(map.clone()),
                UNIT,
                size,
                KEY,
            )
            .unwrap()
        };
        let (mut tracked, _) = open();
        tracked.write(UNIT, &[4; 100]).unwrap();
        tracked.persist().unwrap();
        assert_eq!(data.clone().size().unwrap(), 100);
        assert_eq!(open().1, Start::Resumed);
    }

    #[test]
    fn a_unit_named_twice_means_a_damaged_map() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096]).unwrap();
        tracked.write(UNIT, &[1; 4096]).unwrap();
        tracked.persist().unwrap();
        // Slot 1 claims unit 0 as well, with a valid check.
        let mut forged = map.clone();
        forged
            .write((HEADER_LEN + ENTRY_LEN) as u64, &entry(0, 1))
            .unwrap();
        assert_eq!(open(&data, &map, KEY).1, Start::Damaged);
    }

    #[test]
    fn a_persist_writes_only_the_new_entries() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        let before = map.bytes_written();
        tracked.write(17 * UNIT, &[1; 4096]).unwrap();
        tracked.write(20 * UNIT, &[1; 4096]).unwrap();
        tracked.persist().unwrap();
        assert_eq!(map.bytes_written() - before, 2 * ENTRY_LEN as u64);
        // Nothing new: nothing written.
        tracked.write(20 * UNIT, &[2; 4096]).unwrap();
        tracked.persist().unwrap();
        assert_eq!(map.bytes_written() - before, 2 * ENTRY_LEN as u64);
        tracked.write(3 * UNIT, &[1; 4096]).unwrap();
        tracked.persist().unwrap();
        assert_eq!(map.bytes_written() - before, 3 * ENTRY_LEN as u64);

        let (again, start) = open(&data, &map, KEY);
        assert_eq!(start, Start::Resumed);
        assert!(again.has(3) && again.has(17) && again.has(20));
        assert_eq!(again.count(), 3);
    }

    #[test]
    fn rewriting_a_present_unit_is_flushed_by_the_next_persist() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096]).unwrap();
        tracked.persist().unwrap();
        // The same unit again, with new contents: no new entry, but the data
        // must still be flushed, or a crash loses what the guest flushed.
        tracked.write(0, &[2; 4096]).unwrap();
        tracked.persist().unwrap();

        let (mut after, start) = open(&data.crashed(), &map.crashed(), KEY);
        assert_eq!(start, Start::Resumed);
        assert!(
            unit(&mut after, 0).iter().all(|&b| b == 2),
            "the rewrite was lost"
        );
    }
}
