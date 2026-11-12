//! The core-local interruptor (CLINT): one hart's software interrupt and
//! timer, laid out as on QEMU `virt` and `SiFive` parts.
//!
//! | Offset   | Register   | Width |
//! | -------- | ---------- | ----- |
//! | `0x0000` | `msip`     | 32    |
//! | `0x4000` | `mtimecmp` | 64    |
//! | `0xbff8` | `mtime`    | 64    |
//!
//! The machine owns the clock: it passes the current `mtime` to every call
//! and applies any write to `mtime` itself (see [`Write::SetTime`]).

/// Size of the CLINT's MMIO region.
pub const SIZE: u64 = 0x1_0000;

const MSIP: u64 = 0x0000;
const MTIMECMP: u64 = 0x4000;
const MTIME: u64 = 0xbff8;

/// CLINT state for one hart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clint {
    pub msip: bool,
    pub mtimecmp: u64,
}

impl Default for Clint {
    fn default() -> Self {
        Self {
            msip: false,
            mtimecmp: u64::MAX,
        }
    }
}

/// What a write did, for the effects the machine must apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    Done,
    /// The guest set `mtime`; the machine should move its clock.
    SetTime(u64),
}

impl Clint {
    /// Reads `len` bytes (4 or 8) at `offset`. Unmapped offsets read as zero.
    #[must_use]
    pub fn read(&self, offset: u64, len: usize, mtime: u64) -> u64 {
        let (base, value) = match offset & !7 {
            MSIP => (MSIP, u64::from(self.msip)),
            MTIMECMP => (MTIMECMP, self.mtimecmp),
            MTIME => (MTIME, mtime),
            _ => return 0,
        };
        sub_word(value, offset - base, len)
    }

    /// Writes `len` bytes (4 or 8) at `offset`.
    pub fn write(&mut self, offset: u64, len: usize, value: u64, mtime: u64) -> Write {
        match offset & !7 {
            MSIP if offset == MSIP => self.msip = value & 1 != 0,
            MTIMECMP => self.mtimecmp = merge(self.mtimecmp, offset - MTIMECMP, len, value),
            MTIME => return Write::SetTime(merge(mtime, offset - MTIME, len, value)),
            _ => {}
        }
        Write::Done
    }

    /// Whether the machine timer interrupt is pending at `mtime`.
    #[must_use]
    pub const fn mtip(&self, mtime: u64) -> bool {
        mtime >= self.mtimecmp
    }
}

/// Extracts `len` bytes starting `shift` bytes into a 64-bit register.
pub(crate) fn sub_word(value: u64, shift: u64, len: usize) -> u64 {
    let value = value >> (8 * shift);
    if len >= 8 {
        value
    } else {
        value & ((1 << (8 * len)) - 1)
    }
}

/// Replaces `len` bytes starting `shift` bytes into a 64-bit register.
pub(crate) fn merge(old: u64, shift: u64, len: usize, value: u64) -> u64 {
    if len >= 8 {
        return value;
    }
    let mask = ((1u64 << (8 * len)) - 1) << (8 * shift);
    (old & !mask) | ((value << (8 * shift)) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_compare_with_split_writes() {
        let mut clint = Clint::default();
        assert!(!clint.mtip(1_000_000));
        // A 32-bit guest writes mtimecmp as two halves.
        clint.write(MTIMECMP, 4, 0x1000, 0);
        clint.write(MTIMECMP + 4, 4, 0, 0);
        assert_eq!(clint.mtimecmp, 0x1000);
        assert!(!clint.mtip(0xfff));
        assert!(clint.mtip(0x1000));
        assert_eq!(clint.read(MTIMECMP + 4, 4, 0), 0);
    }

    #[test]
    fn msip_and_mtime() {
        let mut clint = Clint::default();
        clint.write(MSIP, 4, 1, 0);
        assert!(clint.msip);
        assert_eq!(clint.read(MSIP, 4, 0), 1);
        assert_eq!(clint.read(MTIME, 8, 42), 42);
        assert_eq!(clint.write(MTIME, 8, 7, 42), Write::SetTime(7));
    }
}
