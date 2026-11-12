//! Hart state and the interpreter step.

use crate::bus::{Bus, BusFault, Size};
use crate::decode::{Op, decode, is_32bit};
use crate::trace::Privilege;

/// Architectural state of one hart.
#[derive(Clone, Debug)]
pub struct Hart {
    /// Integer registers. `x[0]` is always zero.
    pub x: [u64; 32],
    pub pc: u64,
    /// Instructions retired since reset.
    pub instret: u64,
    pub privilege: Privilege,
}

/// Why the hart stopped instead of retiring an instruction.
///
/// In phase 0 there is no trap handling, so conditions that will later
/// become architectural traps stop the hart and are reported to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// `EBREAK` executed. `pc` points at the `EBREAK`.
    Breakpoint { pc: u64 },
    /// The instruction at `pc` is not implemented yet.
    Unimplemented { pc: u64, raw: u32, len: u8 },
    /// Instruction fetch hit unmapped memory.
    FetchFault(BusFault),
}

/// What one retired instruction did, for tracing and lock-step comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retired {
    pub privilege: Privilege,
    pub pc: u64,
    pub raw: u32,
    pub len: u8,
    /// Destination register and the value written, if any. Writes to `x0`
    /// are not reported, matching Spike's commit log.
    pub rd: Option<(u8, u64)>,
}

impl Hart {
    /// A hart reset to `pc` in machine mode with all registers zero.
    #[must_use]
    pub const fn new(pc: u64) -> Self {
        Self {
            x: [0; 32],
            pc,
            instret: 0,
            privilege: Privilege::Machine,
        }
    }

    /// Fetches, decodes and executes one instruction.
    ///
    /// # Errors
    /// Returns a [`Stop`] when the hart cannot retire the instruction; the
    /// architectural state is then unchanged.
    pub fn step<B: Bus>(&mut self, bus: &mut B) -> Result<Retired, Stop> {
        let pc = self.pc;
        let raw = Self::fetch(bus, pc).map_err(Stop::FetchFault)?;
        let decoded = decode(raw);

        let rd = match decoded.op {
            Op::Lui { rd, imm } => self.write_x(rd, imm as u64),
            Op::Addi { rd, rs1, imm } => {
                let value = self.x[usize::from(rs1)].wrapping_add(imm as u64);
                self.write_x(rd, value)
            }
            Op::Ebreak => return Err(Stop::Breakpoint { pc }),
            Op::Unimplemented => {
                return Err(Stop::Unimplemented {
                    pc,
                    raw,
                    len: decoded.len,
                });
            }
        };

        self.pc = pc.wrapping_add(u64::from(decoded.len));
        self.instret += 1;
        Ok(Retired {
            privilege: self.privilege,
            pc,
            raw,
            len: decoded.len,
            rd,
        })
    }

    /// Fetches 16 bits, then the second half only for a 32-bit instruction,
    /// so a compressed instruction at the end of memory does not fault.
    fn fetch<B: Bus>(bus: &mut B, pc: u64) -> Result<u32, BusFault> {
        let low = bus.load(pc, Size::Half)? as u16;
        if !is_32bit(low) {
            return Ok(u32::from(low));
        }
        let high = bus.load(pc.wrapping_add(2), Size::Half)? as u32;
        Ok(u32::from(low) | (high << 16))
    }

    fn write_x(&mut self, rd: u8, value: u64) -> Option<(u8, u64)> {
        if rd == 0 {
            return None;
        }
        self.x[usize::from(rd)] = value;
        Some((rd, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flat little-endian memory at address 0 for unit tests.
    struct Flat(Vec<u8>);

    impl Flat {
        fn with_program(words: &[u32]) -> Self {
            Self(words.iter().flat_map(|w| w.to_le_bytes()).collect())
        }
    }

    impl Bus for Flat {
        fn load(&mut self, addr: u64, size: Size) -> Result<u64, BusFault> {
            let start = usize::try_from(addr).map_err(|_| BusFault { addr })?;
            let bytes = self
                .0
                .get(start..start + size.bytes())
                .ok_or(BusFault { addr })?;
            Ok(bytes
                .iter()
                .rev()
                .fold(0, |acc, &b| (acc << 8) | u64::from(b)))
        }

        fn store(&mut self, addr: u64, _size: Size, _value: u64) -> Result<(), BusFault> {
            Err(BusFault { addr })
        }
    }

    #[test]
    fn lui_then_addi_builds_a_constant() {
        // lui a0, 0x12345; addi a0, a0, 0x678; ebreak
        let mut bus = Flat::with_program(&[0x1234_5537, 0x6785_0513, 0x0010_0073]);
        let mut hart = Hart::new(0);

        let first = hart.step(&mut bus).unwrap();
        assert_eq!(first.rd, Some((10, 0x1234_5000)));
        let second = hart.step(&mut bus).unwrap();
        assert_eq!(second.rd, Some((10, 0x1234_5678)));
        assert_eq!(hart.step(&mut bus), Err(Stop::Breakpoint { pc: 8 }));
        assert_eq!(hart.instret, 2);
    }

    #[test]
    fn x0_is_hardwired_to_zero() {
        // addi x0, x0, 5
        let mut bus = Flat::with_program(&[0x0050_0013]);
        let mut hart = Hart::new(0);
        assert_eq!(hart.step(&mut bus).unwrap().rd, None);
        assert_eq!(hart.x[0], 0);
    }

    #[test]
    fn addi_wraps() {
        // addi a0, a0, 1 with a0 = u64::MAX
        let mut bus = Flat::with_program(&[0x0015_0513]);
        let mut hart = Hart::new(0);
        hart.x[10] = u64::MAX;
        hart.step(&mut bus).unwrap();
        assert_eq!(hart.x[10], 0);
    }

    #[test]
    fn unimplemented_instruction_leaves_state_unchanged() {
        // add a0, a0, a1
        let mut bus = Flat::with_program(&[0x00b5_0533]);
        let mut hart = Hart::new(0);
        assert_eq!(
            hart.step(&mut bus),
            Err(Stop::Unimplemented {
                pc: 0,
                raw: 0x00b5_0533,
                len: 4
            })
        );
        assert_eq!(hart.pc, 0);
        assert_eq!(hart.instret, 0);
    }

    #[test]
    fn fetch_past_end_of_memory_faults() {
        let mut bus = Flat::with_program(&[]);
        let mut hart = Hart::new(0);
        assert_eq!(
            hart.step(&mut bus),
            Err(Stop::FetchFault(BusFault { addr: 0 }))
        );
    }
}
