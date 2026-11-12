//! The hart's view of physical memory.

use core::fmt;

/// Width of a memory access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Byte,
    Half,
    Word,
    Double,
}

impl Size {
    /// The access width in bytes.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Size::Byte => 1,
            Size::Half => 2,
            Size::Word => 4,
            Size::Double => 8,
        }
    }
}

/// A physical access that no device or memory region accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BusFault {
    pub addr: u64,
}

impl fmt::Display for BusFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bus fault at physical address {:#018x}", self.addr)
    }
}

/// Physical memory and devices, as seen by a hart.
///
/// Values are little-endian and zero-extended to 64 bits; sign extension
/// is the hart's job. The hart is generic over this trait rather than using
/// `dyn Bus`, so the interpreter loop is monomorphised with no indirect call
/// per access.
pub trait Bus {
    /// Reads `size` bytes at physical address `addr`.
    ///
    /// # Errors
    /// Returns [`BusFault`] if nothing is mapped at `addr`.
    fn load(&mut self, addr: u64, size: Size) -> Result<u64, BusFault>;

    /// Writes the low `size` bytes of `value` at physical address `addr`.
    ///
    /// # Errors
    /// Returns [`BusFault`] if nothing is mapped at `addr`.
    fn store(&mut self, addr: u64, size: Size, value: u64) -> Result<(), BusFault>;
}
