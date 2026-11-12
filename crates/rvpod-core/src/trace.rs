//! The instruction trace format.
//!
//! Each retired instruction is printed as one line in the format of Spike's
//! `--log-commits` output, so the register-write lines of an rvpod trace
//! and a Spike commit log can be compared line by line. Checked against
//! Spike built from riscv-isa-sim master in November 2026.
//!
//! ```text
//! core   0: 3 0x0000000080000000 (0x00000297) x5  0x0000000080000000
//! ```
//!
//! Fields: hart, privilege level (0 = U, 1 = S, 3 = M), pc, raw instruction
//! (four hex digits for a compressed instruction), then the destination
//! register write if there was one: `xN` for an integer register, `fN` for
//! a floating-point one (64 bits, so single-precision values show their
//! NaN box). Spike also appends memory addresses and
//! CSR writes (`mem 0x…`, `c773_mtvec 0x…`), which rvpod does not trace yet.
//!
//! Traps are printed as Spike's `-l` instruction log prints them (its commit
//! log omits them), with the `tval` line only for causes that have one:
//!
//! ```text
//! core   0: exception trap_illegal_instruction, epc 0x00000000800000e0
//! core   0:           tval 0x0000000074445073
//! ```

use core::fmt;

use crate::hart::{Event, Retired};

/// RISC-V privilege levels, numbered as in the specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Privilege {
    User = 0,
    Supervisor = 1,
    Machine = 3,
}

impl fmt::Display for Retired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "core   0: {} {:#018x} ", self.privilege as u8, self.pc)?;
        if self.len == 2 {
            write!(f, "({:#06x})", self.raw)?;
        } else {
            write!(f, "({:#010x})", self.raw)?;
        }
        if let Some((rd, value)) = self.rd {
            write!(f, " x{rd:<2} {value:#018x}")?;
        }
        if let Some((fd, value)) = self.fd {
            write!(f, " f{fd:<2} {value:#018x}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Event::Retired(retired) => retired.fmt(f),
            Event::Trap(trap) => trap.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_spike_commit_log() {
        let retired = Retired {
            privilege: Privilege::Machine,
            pc: 0x8000_0000,
            raw: 0x0000_0297,
            len: 4,
            rd: Some((5, 0x8000_0000)),
            fd: None,
        };
        assert_eq!(
            retired.to_string(),
            "core   0: 3 0x0000000080000000 (0x00000297) x5  0x0000000080000000"
        );
    }

    #[test]
    fn two_digit_registers_and_no_write() {
        let with_write = Retired {
            privilege: Privilege::Machine,
            pc: 0x10,
            raw: 0x6785_0513,
            len: 4,
            rd: Some((10, 1)),
            fd: None,
        };
        assert!(with_write.to_string().ends_with(" x10 0x0000000000000001"));

        let compressed = Retired {
            privilege: Privilege::Supervisor,
            pc: 0x10,
            raw: 0x0001,
            len: 2,
            rd: None,
            fd: None,
        };
        assert_eq!(
            compressed.to_string(),
            "core   0: 1 0x0000000000000010 (0x0001)"
        );
    }
}
