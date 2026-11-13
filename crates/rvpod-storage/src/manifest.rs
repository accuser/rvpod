//! The manifest that describes a chunked base image, and the tool that
//! makes one.
//!
//! An image is cut into fixed-size chunks. The manifest lists the image
//! size, the chunk size and, for each chunk, either `"zero"` (all zeros: it
//! is never stored, fetched or cached) or the SHA-256 of its bytes in
//! lower-case hex. A chunk is stored under its hash, so a CDN can cache it
//! for ever and identical chunks are stored once:
//!
//! ```json
//! {"version":1,"image_size":268435456,"chunk_size":262144,"chunks":["zero","9f86…"]}
//! ```
//!
//! The last chunk is shorter if the image is not a whole number of chunks.
//! The manifest's own identity, [`Manifest::id`], is the SHA-256 of the
//! bytes it was read from. The cache and the overlay are keyed to it, so a
//! new image can never be read through an old overlay.

use std::fmt;
use std::io::{self, Read};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// A SHA-256 digest.
pub type Digest = [u8; 32];

/// The manifest format this crate reads and writes.
pub const FORMAT_VERSION: u32 = 1;

/// The unit of the copy-on-write overlay, in bytes. It matches ext4's block
/// size and the guest's page size, so the guest's own writes are almost
/// always whole blocks and need no read of the base. It also keeps the
/// overlay's map small: 8 bytes per block written, 512 KiB at most for a
/// 256 MiB disk.
pub const BLOCK: u64 = 4096;

/// The chunk size [`chunk_image`] uses unless told otherwise, in KiB.
///
/// A boot reads scattered metadata and a few hundred files, so larger chunks
/// mean fewer round trips but more bytes fetched that nothing reads. For the
/// Alpine image (71 MiB of data), measured over a boot to a prompt:
///
/// | Chunk | Chunks fetched | Fetched |
/// | --- | --- | --- |
/// | 64 KiB | 34 | 2.2 MB |
/// | 128 KiB | 20 | 2.6 MB |
/// | 256 KiB | 13 | 3.4 MB |
/// | 512 KiB | 9 | 4.7 MB |
/// | 1 MiB | 6 | 6.3 MB |
///
/// 256 KiB is the balance: a dozen round trips rather than dozens, about
/// 3 MB, and a manifest of 24 KiB (smaller chunks grow it: 64 KiB makes it
/// four times that).
pub const DEFAULT_CHUNK_KIB: u32 = 256;

/// The SHA-256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> Digest {
    Sha256::digest(bytes).into()
}

/// Lower-case hex of `digest`.
#[must_use]
pub fn to_hex(digest: &Digest) -> String {
    use fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn from_hex(text: &str) -> Option<Digest> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// One chunk of the image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chunk {
    /// All zeros: nothing to fetch.
    Zero,
    /// Data, with the SHA-256 it must have.
    Data(Digest),
}

/// Why a manifest was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError(pub String);

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad manifest: {}", self.0)
    }
}

impl std::error::Error for ManifestError {}

/// The JSON form.
#[derive(Serialize, Deserialize)]
struct Raw {
    version: u32,
    image_size: u64,
    chunk_size: u32,
    chunks: Vec<String>,
}

/// A parsed, validated manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    image_size: u64,
    chunk_size: u32,
    chunks: Vec<Chunk>,
    id: Digest,
}

impl Manifest {
    /// Parses and validates a manifest. Its [`id`](Self::id) is the hash of
    /// `bytes`.
    ///
    /// # Errors
    /// [`ManifestError`] if the JSON is malformed, the version is not
    /// [`FORMAT_VERSION`], the sizes are not multiples of [`BLOCK`] (the
    /// chunk size also a power of two), a hash is malformed, or the number
    /// of chunks does not match the sizes.
    pub fn parse(bytes: &[u8]) -> Result<Self, ManifestError> {
        let bad = |why: &str| ManifestError(why.to_owned());
        let raw: Raw = serde_json::from_slice(bytes).map_err(|e| ManifestError(e.to_string()))?;
        if raw.version != FORMAT_VERSION {
            return Err(ManifestError(format!(
                "format version {} (this build reads {FORMAT_VERSION})",
                raw.version
            )));
        }
        let chunk = u64::from(raw.chunk_size);
        if !chunk.is_power_of_two() || chunk < BLOCK {
            return Err(bad("the chunk size must be a power of two, at least 4 KiB"));
        }
        if raw.image_size == 0 || !raw.image_size.is_multiple_of(BLOCK) {
            return Err(bad("the image size must be a non-zero multiple of 4 KiB"));
        }
        if raw.chunks.len() as u64 != raw.image_size.div_ceil(chunk) {
            return Err(bad("the number of chunks does not match the image size"));
        }
        let chunks = raw
            .chunks
            .iter()
            .map(|entry| {
                if entry == "zero" {
                    Ok(Chunk::Zero)
                } else {
                    from_hex(entry)
                        .map(Chunk::Data)
                        .ok_or_else(|| bad("a chunk is neither \"zero\" nor a SHA-256 in hex"))
                }
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            image_size: raw.image_size,
            chunk_size: raw.chunk_size,
            chunks,
            id: sha256(bytes),
        })
    }

    /// The manifest as JSON, in the form [`Manifest::parse`] reads.
    ///
    /// # Panics
    /// Never in practice: serialising strings and integers cannot fail.
    #[must_use]
    pub fn to_json(&self) -> String {
        let raw = Raw {
            version: FORMAT_VERSION,
            image_size: self.image_size,
            chunk_size: self.chunk_size,
            chunks: self
                .chunks
                .iter()
                .map(|chunk| match chunk {
                    Chunk::Zero => "zero".to_owned(),
                    Chunk::Data(digest) => to_hex(digest),
                })
                .collect(),
        };
        serde_json::to_string(&raw).expect("a manifest serialises")
    }

    /// The image's size in bytes.
    #[must_use]
    pub fn image_size(&self) -> u64 {
        self.image_size
    }

    /// The chunk size in bytes (the last chunk may be shorter).
    #[must_use]
    pub fn chunk_size(&self) -> u64 {
        u64::from(self.chunk_size)
    }

    /// Every chunk, in order.
    #[must_use]
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// The identity the cache and the overlay are keyed to: the SHA-256 of
    /// the manifest's bytes.
    #[must_use]
    pub fn id(&self) -> &Digest {
        &self.id
    }

    /// How many chunks hold data (and so may need fetching).
    #[must_use]
    pub fn data_chunks(&self) -> usize {
        self.chunks
            .iter()
            .filter(|c| matches!(c, Chunk::Data(_)))
            .count()
    }

    /// The length of chunk `index`, which is shorter for the last one.
    #[must_use]
    pub fn chunk_len(&self, index: usize) -> u64 {
        let start = index as u64 * self.chunk_size();
        self.chunk_size().min(self.image_size.saturating_sub(start))
    }
}

/// What [`chunk_image`] made.
#[derive(Clone, Debug)]
pub struct Chunked {
    /// The manifest, as JSON bytes. Parse it to get a [`Manifest`].
    pub manifest: Manifest,
    /// Bytes in chunks that hold data (what a full download would cost).
    pub data_bytes: u64,
}

/// Reads an image of `image_size` bytes from `reader` and cuts it into
/// chunks of `chunk_kib` KiB. `emit` is called once per non-zero chunk, with
/// its hash and bytes; it is called again for a repeated chunk, so a
/// caller that stores by hash can skip the ones it has.
///
/// # Errors
/// An I/O error from `reader` or `emit`, or `InvalidInput` for a chunk size
/// that is not a power of two of at least 4 KiB or an image size that is
/// not a non-zero multiple of 4 KiB.
pub fn chunk_image(
    mut reader: impl Read,
    image_size: u64,
    chunk_kib: u32,
    mut emit: impl FnMut(&Digest, &[u8]) -> io::Result<()>,
) -> io::Result<Chunked> {
    let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, why.to_owned());
    let chunk_size = u64::from(chunk_kib) * 1024;
    if !chunk_size.is_power_of_two() || chunk_size < BLOCK {
        return Err(invalid(
            "the chunk size must be a power of two, at least 4 KiB",
        ));
    }
    if image_size == 0 || !image_size.is_multiple_of(BLOCK) {
        return Err(invalid(
            "the image size must be a non-zero multiple of 4 KiB",
        ));
    }
    let mut chunks = Vec::new();
    let mut data_bytes = 0;
    let mut buf = vec![0u8; usize::try_from(chunk_size).map_err(|_| invalid("chunk too large"))?];
    let mut offset = 0;
    while offset < image_size {
        let len = usize::try_from(chunk_size.min(image_size - offset))
            .map_err(|_| invalid("chunk too large"))?;
        reader.read_exact(&mut buf[..len])?;
        let chunk = &buf[..len];
        if chunk.iter().all(|&b| b == 0) {
            chunks.push(Chunk::Zero);
        } else {
            let digest = sha256(chunk);
            emit(&digest, chunk)?;
            chunks.push(Chunk::Data(digest));
            data_bytes += len as u64;
        }
        offset += len as u64;
    }
    // Round-trip through JSON so the manifest's id is that of the bytes a
    // consumer will actually read.
    let draft = Manifest {
        image_size,
        chunk_size: u32::try_from(chunk_size).map_err(|_| invalid("chunk too large"))?,
        chunks,
        id: [0; 32],
    };
    let manifest =
        Manifest::parse(draft.to_json().as_bytes()).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(Chunked {
        manifest,
        data_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        // Four 4 KiB chunks: data, zero, the same data again, and zero.
        let mut image = vec![0u8; 4 * 4096];
        image[..4096].fill(7);
        image[2 * 4096..3 * 4096].fill(7);
        image
    }

    #[test]
    fn chunks_an_image_and_marks_zero_chunks() {
        let image = image();
        let mut emitted = Vec::new();
        let made = chunk_image(&image[..], image.len() as u64, 4, |digest, bytes| {
            emitted.push((*digest, bytes.len()));
            Ok(())
        })
        .unwrap();
        let manifest = &made.manifest;
        assert_eq!(manifest.chunk_size(), 4096);
        assert_eq!(manifest.image_size(), 16384);
        assert_eq!(manifest.data_chunks(), 2);
        assert_eq!(manifest.chunks()[1], Chunk::Zero);
        assert_eq!(manifest.chunks()[3], Chunk::Zero);
        assert_eq!(manifest.chunks()[0], manifest.chunks()[2]);
        assert_eq!(made.data_bytes, 8192);
        // Zero chunks are never emitted.
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].0, sha256(&[7; 4096]));
    }

    #[test]
    fn the_manifest_round_trips_and_its_id_is_the_hash_of_its_bytes() {
        let image = image();
        let made = chunk_image(&image[..], image.len() as u64, 8, |_, _| Ok(())).unwrap();
        let json = made.manifest.to_json();
        let again = Manifest::parse(json.as_bytes()).unwrap();
        assert_eq!(again, made.manifest);
        assert_eq!(*again.id(), sha256(json.as_bytes()));
        assert_eq!(again.chunk_len(1), 8192);
    }

    #[test]
    fn a_short_last_chunk_has_its_own_length() {
        let image = vec![1u8; 3 * 4096];
        let made = chunk_image(&image[..], image.len() as u64, 8, |_, _| Ok(())).unwrap();
        assert_eq!(made.manifest.chunks().len(), 2);
        assert_eq!(made.manifest.chunk_len(0), 8192);
        assert_eq!(made.manifest.chunk_len(1), 4096);
    }

    #[test]
    fn refuses_malformed_manifests() {
        let ok = format!(
            r#"{{"version":1,"image_size":8192,"chunk_size":4096,"chunks":["zero","{}"]}}"#,
            to_hex(&sha256(b"x"))
        );
        assert!(Manifest::parse(ok.as_bytes()).is_ok());
        for (name, text) in [
            ("version", ok.replace("\"version\":1", "\"version\":2")),
            ("count", ok.replace("\"zero\",", "")),
            ("hex", ok.replace("\"zero\"", "\"nothex\"")),
            (
                "uppercase",
                ok.replace("\"zero\"", &format!("\"{}\"", "A".repeat(64))),
            ),
            ("chunk size", ok.replace("4096,\"chunks", "5000,\"chunks")),
            ("image size", ok.replace("8192", "8000")),
            ("not json", "[".to_owned()),
        ] {
            assert!(Manifest::parse(text.as_bytes()).is_err(), "{name}");
        }
    }
}
