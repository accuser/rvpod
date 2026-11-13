//! zstd frames: a pure-Rust decoder everywhere, and a choice of encoders.
//!
//! The browser decodes snapshots, so decoding is `ruzstd`, which is pure
//! Rust and builds for `wasm32-unknown-unknown`. A snapshot is encoded once,
//! natively, and downloaded many times, so the encoder is the caller's
//! choice: the `rvpod` binary uses the C `zstd` library, which compresses
//! the Alpine boot RAM to about 63% of what `ruzstd`'s encoder gets; the
//! pure-Rust [`PureRust`] encoder is for tests and for hosts with no C
//! compiler. Both write standard frames that either decoder reads.

use std::io::Read;

use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{CompressionLevel, compress_to_vec};

/// Something that compresses a byte string into one complete zstd frame.
pub trait Compressor {
    fn compress(&self, data: &[u8]) -> Vec<u8>;
}

/// `ruzstd`'s encoder at its fastest level: pure Rust, so it works
/// wherever the decoder does, at a poorer ratio than the C library.
#[derive(Clone, Copy, Debug, Default)]
pub struct PureRust;

impl Compressor for PureRust {
    fn compress(&self, data: &[u8]) -> Vec<u8> {
        compress_to_vec(data, CompressionLevel::Fastest)
    }
}

/// Decodes one zstd frame that must hold exactly `out.len()` bytes. A frame
/// that is short, or has more, is an error: a snapshot says how big each
/// piece is, and a frame that disagrees is damaged (or a decompression
/// bomb, which this never lets allocate more than `out`).
pub(crate) fn decompress_exact(frame: &[u8], out: &mut [u8]) -> Result<(), String> {
    let mut decoder = StreamingDecoder::new(frame).map_err(|e| e.to_string())?;
    decoder
        .read_exact(out)
        .map_err(|e| format!("the frame is too short or damaged: {e}"))?;
    let mut extra = [0u8; 1];
    match decoder.read(&mut extra) {
        Ok(0) => Ok(()),
        Ok(_) => Err("the frame holds more than it should".to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_wrong_sizes_are_errors() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i / 7) as u8).collect();
        let frame = PureRust.compress(&data);
        let mut out = vec![0u8; data.len()];
        decompress_exact(&frame, &mut out).unwrap();
        assert_eq!(out, data);
        assert!(decompress_exact(&frame, &mut vec![0u8; data.len() - 1]).is_err());
        assert!(decompress_exact(&frame, &mut vec![0u8; data.len() + 1]).is_err());
        assert!(decompress_exact(&frame[..frame.len() / 2], &mut out).is_err());
        assert!(decompress_exact(b"not a frame", &mut out).is_err());
    }
}
