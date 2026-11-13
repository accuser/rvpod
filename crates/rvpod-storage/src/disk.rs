//! A virtio-blk [`Disk`] over a chunked base image and a copy-on-write
//! overlay.
//!
//! Reads take a block from the overlay if the guest has written it, and
//! otherwise from the base (its cache, or zeros). Writes always go to the
//! overlay, in 4 KiB blocks ([`BLOCK`]). The base is never modified.
//!
//! Chunks arrive asynchronously but [`Disk::read`] is synchronous, so the
//! device asks [`Disk::ensure`] first. If anything the request touches is
//! not at hand, `ensure` notes the missing chunks and says
//! [`Ready::Pending`]; the device leaves the request queued, the host
//! fetches the chunks and supplies them, and kicks the queue. Because
//! `ensure` looks at every chunk a request touches, a request that spans
//! several is queued once and completes only when all are present.

use std::sync::{Arc, Mutex, MutexGuard};

use rvpod_devices::virtio::{Disk, DiskError, Ready};

use crate::base::{Base, SupplyError};
use crate::manifest::{BLOCK, Chunk, Digest, Manifest, to_hex};
use crate::overlay::{OverlayDelta, OverlayDisk};
use crate::store::{Store, StoreError};
use crate::tracked::{Start, Tracked};

/// Counters for the page's header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskStats {
    /// Chunks in the cache (fetched in this or an earlier session). Chunks
    /// are fetched on demand, and a write that covers whole blocks needs
    /// nothing from the base, so after a boot this is normally well below
    /// [`DiskStats::chunks_total`]: that is not an incomplete download.
    pub chunks_cached: u64,
    /// Chunks fetched and accepted in this session.
    pub chunks_fetched: u64,
    /// Chunks that hold data, and so could be needed.
    pub chunks_total: u64,
    /// Bytes of overlay: blocks the guest has written.
    pub overlay_bytes: u64,
}

/// What opening a disk found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    /// What became of the overlay: resumed, created, discarded because it
    /// belonged to another base image, or discarded because it was damaged.
    pub overlay: Start,
    /// Likewise for the chunk cache.
    pub cache: Start,
}

/// The four files a disk keeps.
pub struct DiskFiles {
    /// The chunk cache's data.
    pub cache_data: Box<dyn Store + Send>,
    /// Which chunks the cache holds.
    pub cache_map: Box<dyn Store + Send>,
    /// The overlay's blocks.
    pub overlay_data: Box<dyn Store + Send>,
    /// Which blocks the overlay holds.
    pub overlay_map: Box<dyn Store + Send>,
}

impl std::fmt::Debug for DiskFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskFiles").finish_non_exhaustive()
    }
}

/// A base image with an overlay, as a disk.
#[derive(Debug)]
pub struct ChunkedDisk {
    base: Base,
    overlay: Tracked,
    /// The last storage error, for the host to report: the guest sees only
    /// an I/O error.
    error: Option<String>,
}

impl ChunkedDisk {
    /// Opens the disk for `manifest` over `files`. A cache or overlay made
    /// for a different manifest is discarded (see [`Opened`]).
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn open(manifest: Manifest, files: DiskFiles) -> Result<(Self, Opened), StoreError> {
        let key = *manifest.id();
        let size = manifest.image_size();
        let (base, cache) = Base::open(manifest, files.cache_data, files.cache_map)?;
        let (overlay, overlay_start) =
            Tracked::open(files.overlay_data, files.overlay_map, BLOCK, size, key)?;
        Ok((
            Self {
                base,
                overlay,
                error: None,
            },
            Opened {
                overlay: overlay_start,
                cache,
            },
        ))
    }

    /// The chunks to fetch now; see [`Base::take_wanted`].
    pub fn take_wanted(&mut self) -> Vec<usize> {
        self.base.take_wanted()
    }

    /// Hands over a fetched chunk; see [`Base::supply`].
    ///
    /// # Errors
    /// [`SupplyError`] if the bytes do not match the manifest.
    pub fn supply(&mut self, index: usize, bytes: &[u8]) -> Result<(), SupplyError> {
        self.base.supply(index, bytes)
    }

    /// Releases a chunk that could not be fetched; see [`Base::give_up`].
    pub fn give_up(&mut self, index: usize) {
        self.base.give_up(index);
    }

    /// Makes the cache durable (the overlay waits for the guest's flush).
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn persist_cache(&mut self) -> Result<(), StoreError> {
        self.base.persist()
    }

    /// Makes the cache and the overlay durable, data before maps. The
    /// guest's `FLUSH` does this.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn persist(&mut self) -> Result<(), StoreError> {
        self.overlay.persist()?;
        self.base.persist()
    }

    /// The manifest.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        self.base.manifest()
    }

    /// The name chunk `index` is stored under (its SHA-256 in hex), or
    /// `None` for a zero chunk or one outside the image.
    #[must_use]
    pub fn chunk_name(&self, index: usize) -> Option<String> {
        match self.base.manifest().chunks().get(index)? {
            Chunk::Data(digest) => Some(to_hex(digest)),
            Chunk::Zero => None,
        }
    }

    /// Counters for the page.
    #[must_use]
    pub fn stats(&self) -> DiskStats {
        DiskStats {
            chunks_cached: self.base.cached(),
            chunks_fetched: self.base.supplied(),
            chunks_total: self.base.manifest().data_chunks() as u64,
            overlay_bytes: self.overlay.count() * BLOCK,
        }
    }

    /// How many chunks are queued or being fetched.
    #[must_use]
    pub fn outstanding(&self) -> usize {
        self.base.outstanding()
    }

    /// The last storage error, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn fail(&mut self, e: &StoreError) -> DiskError {
        self.error = Some(e.to_string());
        DiskError
    }

    fn size_bytes(&self) -> u64 {
        self.base.manifest().image_size()
    }

    /// Writes a range that does not start and end on block boundaries. The
    /// blocks at either end keep the bytes the write does not touch: they
    /// are read as they are now, the data is laid over them, and the whole
    /// blocks go to the overlay together.
    fn write_partial(&mut self, offset: u64, data: &[u8]) -> Result<(), StoreError> {
        let end = offset + data.len() as u64;
        let (first, last) = (offset / BLOCK, (end - 1) / BLOCK);
        let (start, stop) = (first * BLOCK, (last + 1) * BLOCK);
        let block = BLOCK as usize;
        let mut blocks = vec![0u8; (stop - start) as usize];
        let head_partial = offset != start;
        if head_partial {
            self.read_merged(start, &mut blocks[..block])?;
        }
        // With one block, a partial head has already read it.
        if end != stop && (last != first || !head_partial) {
            let at = blocks.len() - block;
            self.read_merged(stop - BLOCK, &mut blocks[at..])?;
        }
        let at = (offset - start) as usize;
        blocks[at..at + data.len()].copy_from_slice(data);
        self.overlay.write(start, &blocks)
    }

    /// Reads a range whose base chunks are all available, merging the
    /// overlay over the base block by block, in runs.
    fn read_merged(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        let chunk_size = self.base.manifest().chunk_size();
        let end = offset + buf.len() as u64;
        let mut pos = offset;
        while pos < end {
            let overlay = self.overlay.has(pos / BLOCK);
            // Extend the run while the next block comes from the same
            // place (and, for the base, the same chunk).
            let mut stop = (pos / BLOCK + 1) * BLOCK;
            while stop < end
                && self.overlay.has(stop / BLOCK) == overlay
                && (overlay || !stop.is_multiple_of(chunk_size))
            {
                stop += BLOCK;
            }
            let stop = stop.min(end);
            let part = &mut buf[(pos - offset) as usize..(stop - offset) as usize];
            if overlay {
                self.overlay.read(pos, part)?;
            } else {
                let chunk = (pos / chunk_size) as usize;
                self.base.read(chunk, pos % chunk_size, part)?;
            }
            pos = stop;
        }
        Ok(())
    }
}

impl Disk for ChunkedDisk {
    fn size(&self) -> u64 {
        self.size_bytes()
    }

    fn ensure(&mut self, offset: u64, len: u64, write: bool) -> Result<Ready, DiskError> {
        let end = offset.checked_add(len).ok_or(DiskError)?;
        if end > self.size_bytes() {
            return Err(DiskError);
        }
        if len == 0 {
            return Ok(Ready::Ready);
        }
        let chunk_size = self.base.manifest().chunk_size();
        let mut pending = false;
        for block in offset / BLOCK..=(end - 1) / BLOCK {
            if self.overlay.has(block) {
                continue;
            }
            // A write that covers a whole block replaces it and needs
            // nothing from the base; a partial one must merge with it.
            let start = block * BLOCK;
            if write && offset <= start && start + BLOCK <= end {
                continue;
            }
            pending |= self.base.need((start / chunk_size) as usize);
        }
        Ok(if pending {
            Ready::Pending
        } else {
            Ready::Ready
        })
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        if offset + buf.len() as u64 > self.size_bytes() {
            return Err(DiskError);
        }
        self.read_merged(offset, buf).map_err(|e| self.fail(&e))
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        let end = offset + data.len() as u64;
        if data.is_empty() || end > self.size_bytes() {
            return Err(DiskError);
        }
        let (first, last) = (offset / BLOCK, (end - 1) / BLOCK);
        let (start, stop) = (first * BLOCK, (last + 1) * BLOCK);
        let result = if offset == start && end == stop {
            self.overlay.write(start, data)
        } else {
            self.write_partial(offset, data)
        };
        result.map_err(|e| self.fail(&e))
    }

    /// The guest's flush: everything it wrote so far, and every chunk
    /// fetched, is durable when this returns.
    fn flush(&mut self) -> Result<(), DiskError> {
        self.persist().map_err(|e| self.fail(&e))
    }
}

impl OverlayDisk for ChunkedDisk {
    fn base_id(&self) -> Digest {
        *self.base.manifest().id()
    }

    fn image_size(&self) -> u64 {
        self.size_bytes()
    }

    fn export_overlay(&mut self) -> Result<OverlayDelta, StoreError> {
        let blocks: Vec<u64> = self.overlay.present().collect();
        let mut data = vec![0u8; blocks.len() * BLOCK as usize];
        for (block, buf) in blocks.iter().zip(data.chunks_exact_mut(BLOCK as usize)) {
            self.overlay.read(block * BLOCK, buf)?;
        }
        Ok(OverlayDelta { blocks, data })
    }

    fn import_overlay(&mut self, delta: &OverlayDelta) -> Result<(), StoreError> {
        delta
            .check(self.size_bytes())
            .map_err(|why| StoreError(why.to_owned()))?;
        self.overlay.reset()?;
        for (block, bytes) in delta
            .blocks
            .iter()
            .zip(delta.data.chunks_exact(BLOCK as usize))
        {
            self.overlay.write(block * BLOCK, bytes)?;
        }
        self.overlay.persist()
    }
}

/// A disk the host keeps a handle on after giving it to the device, so it
/// can take wanted chunks and supply them while the machine owns the disk.
#[derive(Debug)]
pub struct Shared<T>(Arc<Mutex<T>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Shared<T> {
    /// Wraps `disk`.
    pub fn new(disk: T) -> Self {
        Self(Arc::new(Mutex::new(disk)))
    }

    /// Locks the disk. Never held across a machine step, so it is never
    /// contended; a poisoned lock (a panic elsewhere) is taken regardless.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<T: OverlayDisk> OverlayDisk for Shared<T> {
    fn base_id(&self) -> Digest {
        self.lock().base_id()
    }
    fn image_size(&self) -> u64 {
        self.lock().image_size()
    }
    fn export_overlay(&mut self) -> Result<OverlayDelta, StoreError> {
        self.lock().export_overlay()
    }
    fn import_overlay(&mut self, delta: &OverlayDelta) -> Result<(), StoreError> {
        self.lock().import_overlay(delta)
    }
}

impl<T: Disk> Disk for Shared<T> {
    fn size(&self) -> u64 {
        self.lock().size()
    }
    fn ensure(&mut self, offset: u64, len: u64, write: bool) -> Result<Ready, DiskError> {
        self.lock().ensure(offset, len, write)
    }
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        self.lock().read(offset, buf)
    }
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        self.lock().write(offset, data)
    }
    fn flush(&mut self) -> Result<(), DiskError> {
        self.lock().flush()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::manifest::{Chunk, Digest, chunk_image};
    use crate::store::MemoryStore;

    const CHUNK: usize = 16 * 1024;
    const CHUNKS: usize = 8;

    /// An image of eight 16 KiB chunks: chunks 2 and 5 are zero, the rest
    /// are filled with a byte that varies per 4 KiB block, so a misplaced
    /// block shows.
    fn image() -> Vec<u8> {
        let mut image = vec![0u8; CHUNK * CHUNKS];
        for (i, block) in image.chunks_mut(4096).enumerate() {
            let chunk = i / 4;
            if chunk != 2 && chunk != 5 {
                block.fill(i as u8 + 1);
            }
        }
        image
    }

    /// The image, its manifest and its chunks by hash (a stand-in for the CDN).
    struct Remote {
        manifest: Manifest,
        chunks: HashMap<Digest, Vec<u8>>,
        image: Vec<u8>,
    }

    fn remote(image: Vec<u8>) -> Remote {
        let mut chunks = HashMap::new();
        let made = chunk_image(&image[..], image.len() as u64, 16, |digest, bytes| {
            chunks.insert(*digest, bytes.to_vec());
            Ok(())
        })
        .unwrap();
        Remote {
            manifest: made.manifest,
            chunks,
            image,
        }
    }

    impl Remote {
        fn fetch(&self, index: usize) -> Vec<u8> {
            let Chunk::Data(digest) = self.manifest.chunks()[index] else {
                panic!("fetched zero chunk {index}");
            };
            self.chunks[&digest].clone()
        }
    }

    /// The four stores of a machine, kept so a test can reopen them.
    #[derive(Clone, Default)]
    struct Stores {
        cache_data: MemoryStore,
        cache_map: MemoryStore,
        overlay_data: MemoryStore,
        overlay_map: MemoryStore,
    }

    impl Stores {
        fn files(&self) -> DiskFiles {
            DiskFiles {
                cache_data: Box::new(self.cache_data.clone()),
                cache_map: Box::new(self.cache_map.clone()),
                overlay_data: Box::new(self.overlay_data.clone()),
                overlay_map: Box::new(self.overlay_map.clone()),
            }
        }

        fn open(&self, remote: &Remote) -> (ChunkedDisk, Opened) {
            ChunkedDisk::open(remote.manifest.clone(), self.files()).unwrap()
        }

        /// What a crash would leave: only what was flushed.
        fn crashed(&self) -> Self {
            Self {
                cache_data: self.cache_data.crashed(),
                cache_map: self.cache_map.crashed(),
                overlay_data: self.overlay_data.crashed(),
                overlay_map: self.overlay_map.crashed(),
            }
        }
    }

    /// Compares byte strings, naming the first difference instead of
    /// printing both.
    fn same(got: &[u8], want: &[u8]) {
        assert_eq!(got.len(), want.len(), "lengths");
        if let Some(at) = got.iter().zip(want).position(|(a, b)| a != b) {
            panic!("differ at byte {at}: {:#x} for {:#x}", got[at], want[at]);
        }
    }

    /// Reads like the device does: ask, fetch what is wanted, ask again.
    fn read(disk: &mut ChunkedDisk, remote: &Remote, offset: u64, len: usize) -> Vec<u8> {
        while disk.ensure(offset, len as u64, false).unwrap() == Ready::Pending {
            for index in disk.take_wanted() {
                disk.supply(index, &remote.fetch(index)).unwrap();
            }
        }
        let mut buf = vec![0u8; len];
        disk.read(offset, &mut buf).unwrap();
        buf
    }

    fn write(disk: &mut ChunkedDisk, remote: &Remote, offset: u64, data: &[u8]) {
        while disk.ensure(offset, data.len() as u64, true).unwrap() == Ready::Pending {
            for index in disk.take_wanted() {
                disk.supply(index, &remote.fetch(index)).unwrap();
            }
        }
        disk.write(offset, data).unwrap();
    }

    #[test]
    fn an_overlay_is_exported_and_replaced_wholesale_and_survives_a_reload() {
        let remote = remote(image());
        let stores = Stores::default();
        let (mut a, _) = stores.open(&remote);
        write(&mut a, &remote, 4096 * 5, &[0xab; 4096]);
        write(&mut a, &remote, 4096 * 9 + 100, &[0xcd; 20]);
        assert_eq!(a.base_id(), *remote.manifest.id());
        let delta = a.export_overlay().unwrap();
        assert_eq!(delta.blocks, [5, 9]);
        assert_eq!(delta.check(a.image_size()), Ok(()));

        // Another disk, with its own writes, takes the delta in their place.
        let other = Stores::default();
        let (mut b, _) = other.open(&remote);
        write(&mut b, &remote, 4096 * 20, &[1; 4096]);
        b.import_overlay(&delta).unwrap();
        assert_eq!(b.export_overlay().unwrap(), delta);
        same(
            &read(&mut b, &remote, 4096 * 9 + 90, 40)[10..30],
            &[0xcd; 20],
        );
        same(
            &read(&mut b, &remote, 4096 * 20, 8),
            &remote.image[4096 * 20..4096 * 20 + 8],
        );

        // The import was made durable: a reload finds it.
        drop(b);
        let (mut again, opened) = other.open(&remote);
        assert_eq!(opened.overlay, Start::Resumed);
        assert_eq!(again.export_overlay().unwrap(), delta);

        // A delta that does not fit the image is refused, changing nothing.
        let mut bad = delta.clone();
        bad.blocks[1] = 4096;
        assert!(again.import_overlay(&bad).is_err());
        assert_eq!(again.export_overlay().unwrap(), delta);
    }

    #[test]
    fn zero_chunks_are_never_fetched() {
        let remote = remote(image());
        let (mut disk, _) = Stores::default().open(&remote);
        // Chunk 2 is zero: readable at once, with nothing wanted.
        assert_eq!(
            disk.ensure(2 * CHUNK as u64, CHUNK as u64, false),
            Ok(Ready::Ready)
        );
        assert!(disk.take_wanted().is_empty());
        let mut buf = vec![1u8; CHUNK];
        disk.read(2 * CHUNK as u64, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        // A read spanning zero chunk 5 and data chunks 4 and 6 wants only those.
        assert_eq!(
            disk.ensure(5 * CHUNK as u64 - 512, CHUNK as u64 + 1024, false),
            Ok(Ready::Pending)
        );
        assert_eq!(disk.take_wanted(), vec![4, 6]);
        assert_eq!(disk.stats().chunks_total, 6);
    }

    #[test]
    fn a_request_spanning_chunks_is_pending_until_all_have_arrived() {
        let remote = remote(image());
        let (mut disk, _) = Stores::default().open(&remote);
        // Three data chunks: 0, 1 and (after zero 2) the start of 3.
        let (offset, len) = (CHUNK as u64 - 100, 3 * CHUNK as u64);
        assert_eq!(disk.ensure(offset, len, false), Ok(Ready::Pending));
        // Asking again, as every guest notification does, wants nothing new.
        assert_eq!(disk.ensure(offset, len, false), Ok(Ready::Pending));
        let wanted = disk.take_wanted();
        assert_eq!(wanted, vec![0, 1, 3]);
        // In flight chunks are not asked for twice.
        assert_eq!(disk.ensure(offset, len, false), Ok(Ready::Pending));
        assert!(disk.take_wanted().is_empty());
        assert_eq!(disk.outstanding(), 3);

        // The request completes only when the last has arrived.
        for index in [3, 0] {
            disk.supply(index, &remote.fetch(index)).unwrap();
            assert_eq!(disk.ensure(offset, len, false), Ok(Ready::Pending));
        }
        disk.supply(1, &remote.fetch(1)).unwrap();
        assert_eq!(disk.ensure(offset, len, false), Ok(Ready::Ready));
        let mut buf = vec![0u8; len as usize];
        disk.read(offset, &mut buf).unwrap();
        same(
            &buf,
            &remote.image[offset as usize..(offset + len) as usize],
        );
        assert_eq!(disk.outstanding(), 0);
        assert_eq!(disk.stats().chunks_fetched, 3);
    }

    #[test]
    fn a_chunk_with_the_wrong_hash_is_rejected_and_never_cached() {
        let remote = remote(image());
        let stores = Stores::default();
        let (mut disk, _) = stores.open(&remote);
        assert_eq!(disk.ensure(0, 512, false), Ok(Ready::Pending));
        assert_eq!(disk.take_wanted(), vec![0]);

        let mut bad = remote.fetch(0);
        bad[100] ^= 1;
        assert_eq!(disk.supply(0, &bad), Err(SupplyError::HashMismatch(0)));
        assert_eq!(
            disk.supply(0, &bad[..100]),
            Err(SupplyError::WrongLength {
                chunk: 0,
                expected: CHUNK as u64,
                got: 100
            })
        );
        // Nothing was used, cached or written, and the chunk can be asked
        // for again.
        assert_eq!(disk.stats().chunks_cached, 0);
        assert_eq!(stores.cache_data.clone().size().unwrap(), 0);
        assert_eq!(disk.ensure(0, 512, false), Ok(Ready::Pending));
        assert_eq!(disk.take_wanted(), vec![0]);
        disk.supply(0, &remote.fetch(0)).unwrap();
        assert_eq!(disk.ensure(0, 512, false), Ok(Ready::Ready));

        // A zero chunk is not something to supply, and nor is a chunk
        // outside the image.
        assert_eq!(disk.supply(2, &[0; CHUNK]), Err(SupplyError::NotWanted(2)));
        assert_eq!(disk.supply(99, &[0; 4]), Err(SupplyError::NotWanted(99)));
    }

    #[test]
    fn writes_read_back_at_every_alignment_and_the_base_is_untouched() {
        let remote = remote(image());
        let stores = Stores::default();
        let (mut disk, _) = stores.open(&remote);
        let mut expected = remote.image.clone();
        let mut put = |disk: &mut ChunkedDisk, offset: usize, data: &[u8]| {
            write(disk, &remote, offset as u64, data);
            expected[offset..offset + data.len()].copy_from_slice(data);
        };
        // Whole blocks, sub-block (inside one block and straddling two),
        // sector-sized, cross-chunk, and into a zero chunk.
        put(&mut disk, 4096, &[0xa1; 4096]);
        put(&mut disk, 8192 + 512, &[0xa2; 512]);
        put(&mut disk, 3 * 4096 - 100, &[0xa3; 200]);
        put(&mut disk, CHUNK - 1000, &[0xa4; 3000]);
        put(&mut disk, 2 * CHUNK + 700, &[0xa5; 9000]);
        put(&mut disk, 6 * CHUNK - 512, &[0xa6; 1024]);
        put(&mut disk, 7 * CHUNK + 4096, &[0xa7; 3 * 4096]);

        let all = read(&mut disk, &remote, 0, expected.len());
        same(&all, &expected);
        // Reads at odd offsets agree too.
        for (offset, len) in [(1usize, 511), (4095, 2), (CHUNK - 3, 6), (100_000, 9_999)] {
            assert_eq!(
                read(&mut disk, &remote, offset as u64, len),
                expected[offset..offset + len],
                "{offset}+{len}"
            );
        }
        // The base's bytes are exactly as they were (the overlay holds the
        // writes): a fresh disk over the same cache but no overlay sees the
        // original image.
        disk.persist().unwrap();
        let clean = Stores {
            overlay_data: MemoryStore::new(),
            overlay_map: MemoryStore::new(),
            ..stores.clone()
        };
        let (mut original, _) = clean.open(&remote);
        same(
            &read(&mut original, &remote, 0, remote.image.len()),
            &remote.image,
        );
    }

    #[test]
    fn a_write_that_covers_whole_blocks_needs_no_base_chunk() {
        let remote = remote(image());
        let (mut disk, _) = Stores::default().open(&remote);
        // Two whole blocks in a data chunk: nothing to fetch.
        assert_eq!(disk.ensure(4096, 8192, true), Ok(Ready::Ready));
        assert!(disk.take_wanted().is_empty());
        // Half a block is a read-modify-write of it.
        assert_eq!(disk.ensure(4096, 2048, true), Ok(Ready::Pending));
        assert_eq!(disk.take_wanted(), vec![0]);
    }

    #[test]
    fn the_guests_flush_makes_the_overlay_survive_a_reload() {
        let remote = remote(image());
        let stores = Stores::default();
        let (mut disk, opened) = stores.open(&remote);
        assert_eq!(
            (opened.overlay, opened.cache),
            (Start::Created, Start::Created)
        );
        write(&mut disk, &remote, 4096, &[0x11; 4096]);
        write(&mut disk, &remote, 3 * CHUNK as u64 + 10, &[0x22; 100]);
        let before = disk.stats();
        assert_eq!(before.overlay_bytes, 2 * 4096);
        disk.flush().unwrap();

        // More writes that the guest never flushed.
        write(&mut disk, &remote, 8192, &[0x33; 4096]);

        // Reload (clean close): the unflushed write is in the data file but
        // not in the persisted map, so it does not count.
        let (mut disk, opened) = stores.open(&remote);
        assert_eq!(
            (opened.overlay, opened.cache),
            (Start::Resumed, Start::Resumed)
        );
        assert_eq!(disk.stats().overlay_bytes, 2 * 4096);
        assert_eq!(read(&mut disk, &remote, 4096, 4096), [0x11; 4096]);
        assert_eq!(
            read(&mut disk, &remote, 3 * CHUNK as u64 + 10, 100),
            [0x22; 100]
        );
        // Chunks fetched before the flush are still cached.
        assert!(disk.stats().chunks_cached >= 1);
        // The unflushed write is gone: the block reads from the base.
        assert_eq!(
            read(&mut disk, &remote, 8192, 4096),
            remote.image[8192..12288]
        );
        // The same after a crash, which loses even more.
        let (mut crashed, _) = stores.crashed().open(&remote);
        assert_eq!(read(&mut crashed, &remote, 4096, 4096), [0x11; 4096]);
    }

    #[test]
    fn a_crash_between_flushes_never_exposes_a_block_without_its_data() {
        let remote = remote(image());
        let stores = Stores::default();
        let (mut disk, _) = stores.open(&remote);
        for round in 0u8..6 {
            let offset = u64::from(round) * 4096 + 4 * CHUNK as u64;
            write(&mut disk, &remote, offset, &[round + 1; 4096]);
            if round % 2 == 1 {
                disk.flush().unwrap();
            }
            let (mut after, _) = stores.crashed().open(&remote);
            for earlier in 0..=round {
                let offset = u64::from(earlier) * 4096 + 4 * CHUNK as u64;
                let seen = read(&mut after, &remote, offset, 4096);
                let flushed = earlier < round.div_ceil(2) * 2;
                if flushed {
                    assert!(
                        seen == [earlier + 1; 4096],
                        "round {round}, block {earlier}"
                    );
                } else {
                    // Not flushed: lost, so it reads the base, never garbage.
                    same(
                        &seen,
                        &remote.image[offset as usize..offset as usize + 4096],
                    );
                }
            }
        }
    }

    #[test]
    fn the_overlay_is_keyed_to_the_base_image() {
        let old = remote(image());
        let stores = Stores::default();
        let (mut disk, _) = stores.open(&old);
        write(&mut disk, &old, 0, &[0x77; 4096]);
        disk.flush().unwrap();

        // A new base image (one block differs) must not see the old overlay
        // or the old cache.
        let mut changed = image();
        changed[CHUNK * 7] = 9;
        let new = remote(changed);
        assert_ne!(old.manifest.id(), new.manifest.id());
        let (mut disk, opened) = stores.open(&new);
        assert_eq!(
            opened.overlay,
            Start::NewImage,
            "the overlay must start afresh"
        );
        assert_eq!(opened.cache, Start::NewImage, "and so must the cache");
        assert_eq!(disk.stats().overlay_bytes, 0);
        assert_eq!(read(&mut disk, &new, 0, 4096), new.image[..4096]);
        // Going back is a fresh start again, not a resurrection.
        disk.flush().unwrap();
        assert_eq!(stores.open(&old).1.overlay, Start::NewImage);
    }

    #[test]
    fn requests_outside_the_disk_are_refused() {
        let remote = remote(image());
        let (mut disk, _) = Stores::default().open(&remote);
        let size = disk.size();
        assert_eq!(disk.ensure(size - 512, 1024, false), Err(DiskError));
        assert_eq!(disk.read(size - 512, &mut [0; 1024]), Err(DiskError));
        assert_eq!(disk.write(size - 512, &[0; 1024]), Err(DiskError));
    }
}
