//! RAM in a snapshot: zero pages left out, the rest in zstd frames.
//!
//! A booted guest leaves most of its RAM untouched (about 12 MiB of 256 MiB
//! for Alpine at a prompt), so the section records which 4 KiB pages hold
//! anything with a bitmap, and carries only those. The present pages are
//! grouped by the 1 MiB (256-page) stretch of RAM they sit in, and each
//! stretch is one zstd frame. Frames are independent, so a reader can decode
//! them in any order, or one at a time as a guest touches them (the lazy
//! restore a later phase adds), or in parallel.
//!
//! # Layout
//!
//! | Field | Type |
//! | --- | --- |
//! | page size (4096) | `u32` |
//! | pages per frame (256) | `u32` |
//! | pages of RAM | `u64` |
//! | bitmap, bit *n* of byte *n* / 8 set if page *n* is present | `ceil(pages / 8)` bytes |
//! | compressed length of each stretch's frame, 0 for a stretch with no present page | `u32` per stretch |
//! | the frames, in order | bytes |
//!
//! A frame decodes to its stretch's present pages, one after another.

use rvpod_state::{Reader, StateError, Writer};

use crate::compress::{Compressor, decompress_exact};
use crate::{Error, RamCheck};

pub const PAGE: usize = 4096;
/// Pages per frame: 1 MiB.
pub const FRAME_PAGES: usize = 256;

/// Whether every byte of `page` is zero. Written as an OR over 64-byte
/// blocks with no early exit inside one, which the compiler vectorises; a
/// page that is not zero usually shows it in the first block, so the exit
/// between blocks keeps the common case short.
fn is_zero(page: &[u8]) -> bool {
    page.chunks(64)
        .all(|block| block.iter().fold(0u8, |acc, &b| acc | b) == 0)
}

/// What a RAM section holds, for reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamInfo {
    pub pages: u64,
    pub present: u64,
    pub compressed: u64,
}

/// Encodes `ram`, which must be a whole number of pages.
pub(crate) fn encode(ram: &[u8], compressor: &dyn Compressor) -> Vec<u8> {
    let pages = ram.len() / PAGE;
    let mut bitmap = vec![0u8; pages.div_ceil(8)];
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut scratch = Vec::new();
    for (stretch, stretch_ram) in ram.chunks(FRAME_PAGES * PAGE).enumerate() {
        scratch.clear();
        for (i, page) in stretch_ram.chunks_exact(PAGE).enumerate() {
            if !is_zero(page) {
                let n = stretch * FRAME_PAGES + i;
                bitmap[n / 8] |= 1 << (n % 8);
                scratch.extend_from_slice(page);
            }
        }
        frames.push(if scratch.is_empty() {
            Vec::new()
        } else {
            compressor.compress(&scratch)
        });
    }
    let mut w = Writer::new();
    w.u32(PAGE as u32);
    w.u32(FRAME_PAGES as u32);
    w.u64(pages as u64);
    w.raw(&bitmap);
    for frame in &frames {
        w.u32(u32::try_from(frame.len()).expect("a frame under 4 GiB"));
    }
    for frame in &frames {
        w.raw(frame);
    }
    w.into_vec()
}

/// The parsed shape of a RAM section.
struct Shape<'a> {
    pages: usize,
    bitmap: &'a [u8],
    lengths: Vec<usize>,
    frames: &'a [u8],
}

impl Shape<'_> {
    fn present_in(&self, stretch: usize) -> usize {
        let first = stretch * FRAME_PAGES;
        let last = (first + FRAME_PAGES).min(self.pages);
        (first..last)
            .filter(|&n| self.bitmap[n / 8] >> (n % 8) & 1 == 1)
            .count()
    }
}

fn parse(section: &[u8]) -> Result<Shape<'_>, StateError> {
    let mut r = Reader::new(section);
    if r.u32()? as usize != PAGE || r.u32()? as usize != FRAME_PAGES {
        return Err(StateError::Invalid("an unsupported page or frame size"));
    }
    let pages = usize::try_from(r.u64()?).map_err(|_| StateError::Invalid("too many pages"))?;
    let bitmap = r.take(pages.div_ceil(8))?;
    // Bits past the last page must be clear, so there is one encoding.
    if pages % 8 != 0 && bitmap.last().is_some_and(|b| b >> (pages % 8) != 0) {
        return Err(StateError::Invalid("a page bit beyond the end of RAM"));
    }
    let stretches = pages.div_ceil(FRAME_PAGES);
    let mut lengths = Vec::with_capacity(stretches.min(r.remaining() / 4));
    for _ in 0..stretches {
        lengths.push(r.u32()? as usize);
    }
    let frames = r.take(r.remaining())?;
    let shape = Shape {
        pages,
        bitmap,
        lengths,
        frames,
    };
    // Summed in u64: on a 32-bit target (WebAssembly) a few large lengths
    // would wrap a usize sum round to the frames' real size. Once the total
    // is right, no running offset below can overflow.
    let total: u64 = shape.lengths.iter().map(|&len| len as u64).sum();
    if total != frames.len() as u64 {
        return Err(StateError::Invalid("the frame lengths do not add up"));
    }
    for stretch in 0..stretches {
        if (shape.present_in(stretch) == 0) != (shape.lengths[stretch] == 0) {
            return Err(StateError::Invalid(
                "a frame for no pages, or pages with no frame",
            ));
        }
    }
    Ok(shape)
}

/// Reads the section's headline numbers without decoding any frame.
pub(crate) fn info(section: &[u8]) -> Result<RamInfo, StateError> {
    let shape = parse(section)?;
    Ok(RamInfo {
        pages: shape.pages as u64,
        present: shape.bitmap.iter().map(|b| u64::from(b.count_ones())).sum(),
        compressed: shape.frames.len() as u64,
    })
}

/// A RAM section that has been parsed and whose every frame has been decoded
/// once and found to hold what the section says.
pub(crate) struct Checked<'a> {
    shape: Shape<'a>,
    /// Stretches the check decoded and kept (see [`RamCheck::Retain`]): the
    /// decoded present pages of stretch `n`, if kept.
    kept: Vec<Option<Vec<u8>>>,
}

/// First pass of a restore: parses the section, checks that it is for a RAM
/// of `ram_size` bytes, and (as `how` says) decodes every frame, so a damaged
/// frame is found before the machine is touched. By default the frames are
/// decoded into one reusable 1 MiB scratch buffer, so nothing here is
/// proportional to the size of RAM.
pub(crate) fn check(section: &[u8], ram_size: usize, how: RamCheck) -> Result<Checked<'_>, Error> {
    let corrupt = |error| Error::Corrupt {
        section: "RAM",
        error,
    };
    let shape = parse(section).map_err(corrupt)?;
    // Checked: on a 32-bit target (WebAssembly) a hostile page count could
    // otherwise wrap round to the machine's size.
    if shape.pages.checked_mul(PAGE) != Some(ram_size) {
        return Err(Error::Layout(format!(
            "the snapshot's RAM is {} MiB and the machine's is {} MiB",
            (shape.pages as u64 * PAGE as u64) >> 20,
            ram_size >> 20
        )));
    }
    let mut kept: Vec<Option<Vec<u8>>> = Vec::new();
    if how != RamCheck::Skip {
        let mut budget = match how {
            RamCheck::Retain(bytes) => bytes,
            _ => 0,
        };
        let mut scratch = vec![0u8; FRAME_PAGES * PAGE];
        let mut at = 0;
        for (stretch, &len) in shape.lengths.iter().enumerate() {
            kept.push(None);
            if len == 0 {
                continue;
            }
            let bytes = shape.present_in(stretch) * PAGE;
            if bytes <= budget {
                // Decoded straight into its own buffer, which the write pass
                // will copy from.
                let mut own = vec![0u8; bytes];
                decompress_exact(&shape.frames[at..at + len], &mut own)
                    .map_err(|why| Error::Decompress { what: "RAM", why })?;
                budget -= bytes;
                kept[stretch] = Some(own);
            } else {
                decompress_exact(&shape.frames[at..at + len], &mut scratch[..bytes])
                    .map_err(|why| Error::Decompress { what: "RAM", why })?;
            }
            at += len;
        }
    }
    Ok(Checked { shape, kept })
}

impl Checked<'_> {
    /// Second pass: decodes the frames into `ram` in place (or copies the
    /// ones the check kept), which must be the size passed to [`check`]. Pages
    /// the snapshot leaves out are zeroed
    /// (a page that is already zero is only read, so a fresh machine's
    /// untouched RAM stays unallocated), unless `ram_is_zero` says RAM is
    /// known to be all zero, when they are not even read. The frames decoded in the first
    /// pass, and decoding is deterministic, so this fails only if memory
    /// does.
    pub(crate) fn write(&self, ram: &mut [u8], ram_is_zero: bool) -> Result<(), Error> {
        let shape = &self.shape;
        assert_eq!(shape.pages.checked_mul(PAGE), Some(ram.len()));
        let mut scratch = vec![0u8; FRAME_PAGES * PAGE];
        let mut at = 0;
        for (stretch, &len) in shape.lengths.iter().enumerate() {
            let first = stretch * FRAME_PAGES;
            let last = (first + FRAME_PAGES).min(shape.pages);
            let kept = self.kept.get(stretch).and_then(Option::as_deref);
            if len != 0 {
                if kept.is_none() {
                    let bytes = shape.present_in(stretch) * PAGE;
                    decompress_exact(&shape.frames[at..at + len], &mut scratch[..bytes])
                        .map_err(|why| Error::Decompress { what: "RAM", why })?;
                }
                at += len;
            }
            let decoded = kept.unwrap_or(&scratch);
            let mut from = 0;
            for n in first..last {
                let page = &mut ram[n * PAGE..(n + 1) * PAGE];
                if shape.bitmap[n / 8] >> (n % 8) & 1 == 1 {
                    page.copy_from_slice(&decoded[from..from + PAGE]);
                    from += PAGE;
                } else if !ram_is_zero && !is_zero(page) {
                    page.fill(0);
                }
            }
        }
        Ok(())
    }
}

/// Decodes the section into a fresh RAM image of `ram_size` bytes (the
/// whole of a restore, for tests and tools that have no machine yet).
#[cfg(test)]
pub(crate) fn decode(section: &[u8], ram_size: usize) -> Result<Vec<u8>, Error> {
    let checked = check(section, ram_size, RamCheck::TwoPass)?;
    let mut ram = vec![0u8; ram_size];
    checked.write(&mut ram, true)?;
    Ok(ram)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::PureRust;

    /// 700 pages (so a partial last stretch): a few scattered non-zero ones.
    fn ram() -> Vec<u8> {
        let mut ram = vec![0u8; 700 * PAGE];
        for (n, fill) in [(0, 1u8), (3, 2), (255, 3), (256, 4), (699, 5)] {
            for (i, b) in ram[n * PAGE..(n + 1) * PAGE].iter_mut().enumerate() {
                *b = fill.wrapping_add((i % 13) as u8);
            }
        }
        ram
    }

    #[test]
    fn zero_pages_are_left_out_and_the_rest_round_trips() {
        let ram = ram();
        let section = encode(&ram, &PureRust);
        let info = info(&section).unwrap();
        assert_eq!((info.pages, info.present), (700, 5));
        assert!(section.len() < 8 * PAGE, "{} bytes", section.len());
        assert_eq!(decode(&section, ram.len()).unwrap(), ram);
        // Encoding is deterministic.
        assert_eq!(encode(&ram, &PureRust), section);
    }

    #[test]
    fn frame_lengths_that_would_wrap_a_32_bit_sum_are_an_error_not_a_panic() {
        // Two stretches, each claiming 2 GiB of frame, with no frame bytes:
        // the lengths add up to 4 GiB, which is 0 in a 32-bit sum, the size
        // of the (empty) frames. Run on wasm32 (wasip1), where `usize` is 32
        // bits, this used to wrap and then slice out of range.
        let mut w = Writer::new();
        w.u32(PAGE as u32);
        w.u32(FRAME_PAGES as u32);
        w.u64(2 * FRAME_PAGES as u64);
        let mut bitmap = vec![0u8; 2 * FRAME_PAGES / 8];
        bitmap[0] = 1;
        bitmap[FRAME_PAGES / 8] = 1;
        w.raw(&bitmap);
        w.u32(0x8000_0000);
        w.u32(0x8000_0000);
        let section = w.into_vec();
        assert!(matches!(info(&section), Err(StateError::Invalid(_))));
        assert!(matches!(
            check(&section, 2 * FRAME_PAGES * PAGE, RamCheck::TwoPass),
            Err(Error::Corrupt { .. })
        ));
    }

    #[test]
    fn a_wrong_size_or_damaged_section_is_an_error() {
        let ram = ram();
        let section = encode(&ram, &PureRust);
        assert!(matches!(
            decode(&section, ram.len() + PAGE),
            Err(Error::Layout(_))
        ));
        // A lengths table that lies.
        let mut bad = section.clone();
        let table = 4 + 4 + 8 + 700usize.div_ceil(8);
        bad[table] ^= 1;
        assert!(matches!(
            decode(&bad, ram.len()),
            Err(Error::Corrupt { .. })
        ));
        // A frame that is not zstd.
        let mut bad = section.clone();
        let n = bad.len();
        bad[n - 5..].fill(0xff);
        assert!(decode(&bad, ram.len()).is_err());
        // A bitmap bit past the end.
        let mut bad = section.clone();
        bad[16 + 87] |= 0x80;
        assert!(matches!(
            decode(&bad, ram.len()),
            Err(Error::Corrupt { .. })
        ));
        assert!(decode(&section[..20], ram.len()).is_err());
    }
}
