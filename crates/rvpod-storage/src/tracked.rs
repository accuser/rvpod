//! A data file plus a persisted bitmap of which of its units hold valid data.
//!
//! Both the chunk cache (one unit per chunk) and the copy-on-write overlay
//! (one unit per 4 KiB block) are this. Unit `i` lives at byte `i * unit`
//! of the data file, so a file may be sparse; the bitmap says which units
//! count.
//!
//! # Consistency
//!
//! A unit is marked present only after its data has been written, and the
//! bitmap reaches storage only after the data has been flushed
//! ([`Tracked::persist`]). So whatever a crash leaves behind, no persisted
//! bit refers to data that was never made durable. Bits only ever turn on,
//! and every bit in any torn mixture of an old and a new bitmap was already
//! backed by flushed data, so a half-written bitmap is as good as either
//! whole one. What a crash can lose is what was written since the last
//! persist, as a disk's volatile write cache can lose what was never
//! flushed.
//!
//! The bitmap's header names the unit size, the image size and a key (the
//! manifest's identity). A file whose header does not match is not trusted:
//! it is emptied and started afresh, and [`Tracked::open`] says so.

use crate::store::{Store, StoreError};

const MAGIC: &[u8; 8] = b"RVPODMAP";
const VERSION: u32 = 1;
const HEADER_LEN: usize = 56;

/// A bitmap over `len` units.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Bitmap {
    bits: Vec<u8>,
    len: u64,
    set: u64,
}

impl Bitmap {
    fn new(len: u64) -> Self {
        Self {
            bits: vec![0; usize::try_from(len.div_ceil(8)).unwrap_or(0)],
            len,
            set: 0,
        }
    }

    fn get(&self, unit: u64) -> bool {
        unit < self.len && self.bits[(unit / 8) as usize] & (1 << (unit % 8)) != 0
    }

    /// Sets `unit`; says whether that changed it.
    fn set(&mut self, unit: u64) -> bool {
        if unit >= self.len || self.get(unit) {
            return false;
        }
        self.bits[(unit / 8) as usize] |= 1 << (unit % 8);
        self.set += 1;
        true
    }
}

/// A data file and the persisted record of which units of it are valid.
pub struct Tracked {
    data: Box<dyn Store + Send>,
    map: Box<dyn Store + Send>,
    unit: u64,
    image_size: u64,
    key: [u8; 32],
    present: Bitmap,
    /// Bits have been set since the last [`Tracked::persist`].
    dirty: bool,
}

impl std::fmt::Debug for Tracked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tracked")
            .field("unit", &self.unit)
            .field("present", &self.present.set)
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

    /// Opens the data file and its bitmap for an image of `image_size`
    /// bytes in units of `unit`, belonging to `key`. If the bitmap is
    /// missing, damaged or belongs to something else, both files are
    /// emptied and the returned flag is `true`: nothing in them is used.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn open(
        data: Box<dyn Store + Send>,
        map: Box<dyn Store + Send>,
        unit: u64,
        image_size: u64,
        key: [u8; 32],
    ) -> Result<(Self, bool), StoreError> {
        let mut this = Self {
            data,
            map,
            unit,
            image_size,
            key,
            present: Bitmap::new(image_size.div_ceil(unit)),
            dirty: false,
        };
        if this.load()? {
            return Ok((this, false));
        }
        // Start afresh. Emptying the data first means a crash part-way
        // leaves a map that still does not match, and the next open
        // starts afresh again.
        this.data.truncate(0)?;
        this.map.truncate(0)?;
        this.write_map()?;
        Ok((this, true))
    }

    /// Reads the bitmap if it is intact and for this image; says whether it was.
    fn load(&mut self) -> Result<bool, StoreError> {
        let want = self.header();
        let bits_len = self.present.bits.len();
        if self.map.size()? != (HEADER_LEN + bits_len) as u64 {
            return Ok(false);
        }
        let mut header = vec![0u8; HEADER_LEN];
        self.map.read(0, &mut header)?;
        if header != want {
            return Ok(false);
        }
        let mut bits = vec![0u8; bits_len];
        self.map.read(HEADER_LEN as u64, &mut bits)?;
        // Bits past the last unit cannot be set by this crate; if any are,
        // the file is not ours.
        let used = self.present.len;
        if !used.is_multiple_of(8) && bits.last().is_some_and(|b| b >> (used % 8) != 0) {
            return Ok(false);
        }
        self.present.set = bits.iter().map(|b| u64::from(b.count_ones())).sum();
        self.present.bits = bits;
        Ok(true)
    }

    fn write_map(&mut self) -> Result<(), StoreError> {
        let mut bytes = self.header();
        bytes.extend_from_slice(&self.present.bits);
        self.map.write(0, &bytes)?;
        self.map.flush()
    }

    /// The size of a unit in bytes.
    #[must_use]
    pub fn unit(&self) -> u64 {
        self.unit
    }

    /// Whether unit `unit` holds valid data.
    #[must_use]
    pub fn has(&self, unit: u64) -> bool {
        self.present.get(unit)
    }

    /// How many units hold valid data.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.present.set
    }

    /// Reads from the data file at `offset`.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        self.data.read(offset, buf)
    }

    /// Writes `bytes` at `offset` and then marks units `first..=last`
    /// present, in that order: a unit never counts before its data is there.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails; nothing is marked then.
    pub fn write(
        &mut self,
        offset: u64,
        bytes: &[u8],
        first: u64,
        last: u64,
    ) -> Result<(), StoreError> {
        self.data.write(offset, bytes)?;
        for unit in first..=last {
            if self.present.set(unit) {
                self.dirty = true;
            }
        }
        Ok(())
    }

    /// Makes everything written so far durable: the data first, then the
    /// bitmap that refers to it. Does nothing if no unit has been added.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails; the bitmap on storage is then
    /// still a valid, older one.
    pub fn persist(&mut self) -> Result<(), StoreError> {
        if !self.dirty {
            return Ok(());
        }
        self.data.flush()?;
        self.write_map()?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;

    const KEY: [u8; 32] = [1; 32];

    fn open(data: &MemoryStore, map: &MemoryStore, key: [u8; 32]) -> (Tracked, bool) {
        Tracked::open(
            Box::new(data.clone()),
            Box::new(map.clone()),
            4096,
            64 * 4096,
            key,
        )
        .unwrap()
    }

    #[test]
    fn a_new_file_is_empty_and_says_it_started_afresh() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (tracked, fresh) = open(&data, &map, KEY);
        assert!(fresh);
        assert_eq!(tracked.count(), 0);
        assert!(!tracked.has(0));
    }

    #[test]
    fn what_was_persisted_survives_a_reopen() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(3 * 4096, &[9; 8192], 3, 4).unwrap();
        tracked.persist().unwrap();

        let (mut again, fresh) = open(&data, &map, KEY);
        assert!(!fresh);
        assert!(again.has(3) && again.has(4) && !again.has(2) && !again.has(5));
        assert_eq!(again.count(), 2);
        let mut buf = [0u8; 4];
        again.read(4 * 4096, &mut buf).unwrap();
        assert_eq!(buf, [9; 4]);
    }

    #[test]
    fn a_unit_is_not_present_until_persisted_and_a_crash_loses_it() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096], 0, 0).unwrap();
        tracked.persist().unwrap();
        tracked.write(4096, &[2; 4096], 1, 1).unwrap();
        assert!(tracked.has(1), "present in memory at once");

        // The crash keeps only what was flushed: unit 1 is gone, unit 0 is not.
        let (after, fresh) = open(&data.crashed(), &map.crashed(), KEY);
        assert!(!fresh);
        assert!(after.has(0) && !after.has(1));
    }

    #[test]
    fn a_persisted_bit_never_outruns_its_data() {
        // The data store loses its unflushed tail in a crash, so a map that
        // reached storage must only name units whose data was flushed first.
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        for unit in 0..10 {
            tracked
                .write(unit * 4096, &[unit as u8 + 1; 4096], unit, unit)
                .unwrap();
            if unit % 3 == 2 {
                tracked.persist().unwrap();
            }
        }
        let (mut after, _) = open(&data.crashed(), &map.crashed(), KEY);
        for unit in 0..10 {
            if after.has(unit) {
                let mut buf = [0u8; 4096];
                after.read(unit * 4096, &mut buf).unwrap();
                assert!(buf.iter().all(|&b| b == unit as u8 + 1), "unit {unit}");
            }
        }
        assert_eq!(after.count(), 9); // units 0..=8 were covered by a persist
    }

    #[test]
    fn a_different_key_starts_afresh() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096], 0, 0).unwrap();
        tracked.persist().unwrap();

        let (other, fresh) = open(&data, &map, [2; 32]);
        assert!(fresh, "a new base image must not read the old overlay");
        assert!(!other.has(0));
        // The old data is gone too, not just unreferenced.
        assert_eq!(data.clone().size().unwrap(), 0);
    }

    #[test]
    fn a_damaged_map_starts_afresh() {
        let (data, map) = (MemoryStore::new(), MemoryStore::new());
        let (mut tracked, _) = open(&data, &map, KEY);
        tracked.write(0, &[1; 4096], 0, 0).unwrap();
        tracked.persist().unwrap();
        map.clone().write(0, b"garbage!").unwrap();
        assert!(open(&data, &map, KEY).1);
        // And so does a truncated one.
        let (mut t, _) = open(&data, &map, KEY);
        t.write(0, &[1; 4096], 0, 0).unwrap();
        t.persist().unwrap();
        map.clone().truncate(20).unwrap();
        assert!(open(&data, &map, KEY).1);
    }
}
