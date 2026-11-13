//! The read-only base image, fetched a chunk at a time.
//!
//! [`Base`] knows which chunks it holds (in a cache the host keeps across
//! page loads), which it has asked the host to fetch, and which are zero.
//! It never fetches anything itself: the host takes the list from
//! [`Base::take_wanted`], fetches those chunks however it likes, and hands
//! each to [`Base::supply`], which checks the SHA-256 against the manifest
//! before the bytes are used or cached.

use std::fmt;

use crate::manifest::{Chunk, Manifest, sha256};
use crate::store::{Store, StoreError};
use crate::tracked::{Start, Tracked};

/// Where a chunk is in its journey to the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetch {
    /// Nobody has asked for it.
    Idle,
    /// Asked for, and the host has not yet taken the request.
    Wanted,
    /// The host has taken the request and is fetching it.
    InFlight,
}

/// Why a supplied chunk was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupplyError {
    /// There is no such chunk, or it is all zeros and never fetched.
    NotWanted(usize),
    /// The bytes are the wrong length.
    WrongLength {
        chunk: usize,
        expected: u64,
        got: usize,
    },
    /// The bytes do not hash to what the manifest says. Nothing was used or
    /// cached.
    HashMismatch(usize),
    /// The cache could not be written.
    Store(StoreError),
}

impl fmt::Display for SupplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotWanted(chunk) => write!(f, "chunk {chunk} is not one the image fetches"),
            Self::WrongLength {
                chunk,
                expected,
                got,
            } => write!(f, "chunk {chunk} is {got} bytes, not {expected}"),
            Self::HashMismatch(chunk) => {
                write!(
                    f,
                    "chunk {chunk} does not match its SHA-256 in the manifest"
                )
            }
            Self::Store(e) => write!(f, "cannot cache a chunk: {e}"),
        }
    }
}

impl std::error::Error for SupplyError {}

/// A chunked, verified, cached read-only image.
///
/// A chunk is verified once, when it is supplied. A cached chunk is *not*
/// hashed again when it is read: that would cost a SHA-256 of the whole
/// chunk for every 4 KiB read from it. The cache lives in the origin's
/// private storage, which only this origin can write, and a chunk is
/// marked cached only after its verified bytes are written and flushed. So
/// the cache is trusted as far as the browser's own storage is. Damage to
/// storage itself (bit rot, a buggy browser) would reach the guest; if that
/// ever matters, hash on first read after a reload, or on a schedule.
#[derive(Debug)]
pub struct Base {
    manifest: Manifest,
    cache: Tracked,
    fetch: Vec<Fetch>,
    /// Chunks wanted and not yet taken, oldest first.
    wanted: Vec<usize>,
    /// Chunks accepted since this object was made.
    supplied: u64,
}

impl Base {
    /// Opens the base for `manifest`, with its cache in `data` (chunk `i`
    /// at byte `i × chunk size`) and `map` (which chunks are cached). A
    /// cache made for another manifest, or a damaged one, is emptied; the
    /// [`Start`] says which.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn open(
        manifest: Manifest,
        data: Box<dyn Store + Send>,
        map: Box<dyn Store + Send>,
    ) -> Result<(Self, Start), StoreError> {
        let (cache, start) = Tracked::open(
            data,
            map,
            manifest.chunk_size(),
            manifest.image_size(),
            *manifest.id(),
        )?;
        let fetch = vec![Fetch::Idle; manifest.chunks().len()];
        Ok((
            Self {
                manifest,
                cache,
                fetch,
                wanted: Vec::new(),
                supplied: 0,
            },
            start,
        ))
    }

    /// The manifest.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Whether chunk `index` can be read now: it is zero, or cached.
    #[must_use]
    pub fn available(&self, index: usize) -> bool {
        match self.manifest.chunks().get(index) {
            Some(Chunk::Zero) => true,
            Some(Chunk::Data(_)) => self.cache.has(index as u64),
            None => false,
        }
    }

    /// Notes that chunk `index` is needed. Returns `true` if it is not
    /// available yet. A chunk already wanted or being fetched is not
    /// queued again.
    pub fn need(&mut self, index: usize) -> bool {
        if self.available(index) {
            return false;
        }
        if self.fetch.get(index) == Some(&Fetch::Idle) {
            self.fetch[index] = Fetch::Wanted;
            self.wanted.push(index);
        }
        true
    }

    /// The chunks the host should fetch now, oldest request first. They
    /// count as in flight from here until supplied or [`Base::give_up`].
    pub fn take_wanted(&mut self) -> Vec<usize> {
        let taken = std::mem::take(&mut self.wanted);
        for &index in &taken {
            self.fetch[index] = Fetch::InFlight;
        }
        taken
    }

    /// Releases a chunk the host could not fetch, so that a later read
    /// asks for it again.
    pub fn give_up(&mut self, index: usize) {
        if let Some(state) = self.fetch.get_mut(index) {
            *state = Fetch::Idle;
        }
    }

    /// Accepts the bytes of chunk `index`: checks their length and SHA-256
    /// against the manifest, and only then writes them to the cache.
    ///
    /// # Errors
    /// [`SupplyError`]; nothing is cached, and the chunk can be asked for
    /// again.
    pub fn supply(&mut self, index: usize, bytes: &[u8]) -> Result<(), SupplyError> {
        let Some(Chunk::Data(digest)) = self.manifest.chunks().get(index).copied() else {
            return Err(SupplyError::NotWanted(index));
        };
        let expected = self.manifest.chunk_len(index);
        if bytes.len() as u64 != expected {
            self.give_up(index);
            return Err(SupplyError::WrongLength {
                chunk: index,
                expected,
                got: bytes.len(),
            });
        }
        if sha256(bytes) != digest {
            self.give_up(index);
            return Err(SupplyError::HashMismatch(index));
        }
        if !self.cache.has(index as u64) {
            let unit = index as u64;
            self.cache
                .write(unit * self.manifest.chunk_size(), bytes, unit, unit)
                .map_err(SupplyError::Store)?;
            self.supplied += 1;
        }
        self.fetch[index] = Fetch::Idle;
        Ok(())
    }

    /// Reads `buf.len()` bytes at `offset` inside chunk `index`, which
    /// must be [available](Self::available) and must contain the range.
    ///
    /// # Errors
    /// [`StoreError`] if the chunk is not available (a caller that asked
    /// first never sees this) or the host fails.
    pub fn read(&mut self, index: usize, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        match self.manifest.chunks().get(index) {
            Some(Chunk::Zero) => {
                buf.fill(0);
                Ok(())
            }
            Some(Chunk::Data(_)) if self.cache.has(index as u64) => {
                let at = index as u64 * self.manifest.chunk_size() + offset;
                self.cache.read(at, buf)
            }
            _ => Err(StoreError(format!("chunk {index} is not available"))),
        }
    }

    /// Makes cached chunks durable, data before the map that names them.
    ///
    /// # Errors
    /// [`StoreError`] if the host fails.
    pub fn persist(&mut self) -> Result<(), StoreError> {
        self.cache.persist()
    }

    /// How many chunks are in the cache.
    #[must_use]
    pub fn cached(&self) -> u64 {
        self.cache.count()
    }

    /// How many chunks [`Base::supply`] has accepted since this was made:
    /// those fetched, as opposed to already cached.
    #[must_use]
    pub fn supplied(&self) -> u64 {
        self.supplied
    }

    /// How many chunks are queued or being fetched.
    #[must_use]
    pub fn outstanding(&self) -> usize {
        self.fetch.iter().filter(|&&f| f != Fetch::Idle).count()
    }
}
