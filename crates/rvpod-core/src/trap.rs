//! Synchronous exceptions and the trap record used for tracing.

use core::fmt;

use crate::trace::Privilege;

/// A synchronous exception raised by an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exception {
    InstructionAccessFault {
        addr: u64,
    },
    IllegalInstruction {
        raw: u32,
    },
    Breakpoint,
    LoadAddressMisaligned {
        addr: u64,
    },
    LoadAccessFault {
        addr: u64,
    },
    StoreAddressMisaligned {
        addr: u64,
    },
    StoreAccessFault {
        addr: u64,
    },
    /// `ECALL`; the cause depends on the privilege level it came from.
    EnvironmentCall,
    InstructionPageFault {
        addr: u64,
    },
    LoadPageFault {
        addr: u64,
    },
    StorePageFault {
        addr: u64,
    },
}

/// The interrupt bit in `mcause`/`scause`.
pub const INTERRUPT: u64 = 1 << 63;

/// Interrupt codes, which are also their bit positions in `mip` and `mie`.
pub mod irq {
    pub const SSI: u64 = 1;
    pub const MSI: u64 = 3;
    pub const STI: u64 = 5;
    pub const MTI: u64 = 7;
    pub const SEI: u64 = 9;
    pub const MEI: u64 = 11;
}

impl Exception {
    /// The `mcause` value when raised from `privilege`.
    #[must_use]
    pub const fn cause(self, privilege: Privilege) -> u64 {
        match self {
            Exception::InstructionAccessFault { .. } => 1,
            Exception::IllegalInstruction { .. } => 2,
            Exception::Breakpoint => 3,
            Exception::LoadAddressMisaligned { .. } => 4,
            Exception::LoadAccessFault { .. } => 5,
            Exception::StoreAddressMisaligned { .. } => 6,
            Exception::StoreAccessFault { .. } => 7,
            Exception::EnvironmentCall => match privilege {
                Privilege::User => 8,
                Privilege::Supervisor => 9,
                Privilege::Machine => 11,
            },
            Exception::InstructionPageFault { .. } => 12,
            Exception::LoadPageFault { .. } => 13,
            Exception::StorePageFault { .. } => 15,
        }
    }

    /// The `mtval` value: the faulting address, the instruction bits for an
    /// illegal instruction, the `pc` for a breakpoint, otherwise zero.
    #[must_use]
    pub const fn tval(self, pc: u64) -> u64 {
        match self {
            Exception::InstructionAccessFault { addr }
            | Exception::LoadAddressMisaligned { addr }
            | Exception::LoadAccessFault { addr }
            | Exception::StoreAddressMisaligned { addr }
            | Exception::StoreAccessFault { addr }
            | Exception::InstructionPageFault { addr }
            | Exception::LoadPageFault { addr }
            | Exception::StorePageFault { addr } => addr,
            Exception::IllegalInstruction { raw } => raw as u64,
            Exception::Breakpoint => pc,
            Exception::EnvironmentCall => 0,
        }
    }
}

/// A trap the hart has taken: the state has already moved to the handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trap {
    /// The privilege level the trap was taken from.
    pub privilege: Privilege,
    /// The privilege level of the handler the trap went to.
    pub target: Privilege,
    /// The `pc` of the instruction that trapped (written to `mepc`/`sepc`).
    pub pc: u64,
    pub cause: u64,
    pub tval: u64,
}

impl fmt::Display for Trap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.cause & INTERRUPT != 0 {
            let name = match self.cause & !INTERRUPT {
                irq::SSI => "interrupt_supervisor_software",
                irq::MSI => "interrupt_machine_software",
                irq::STI => "interrupt_supervisor_timer",
                irq::MTI => "interrupt_machine_timer",
                irq::SEI => "interrupt_supervisor_external",
                irq::MEI => "interrupt_machine_external",
                _ => "interrupt_unknown",
            };
            return write!(f, "core   0: interrupt {name}, epc {:#018x}", self.pc);
        }
        let name = match self.cause {
            1 => "trap_instruction_access_fault",
            2 => "trap_illegal_instruction",
            3 => "trap_breakpoint",
            4 => "trap_load_address_misaligned",
            5 => "trap_load_access_fault",
            6 => "trap_store_address_misaligned",
            7 => "trap_store_access_fault",
            8 => "trap_user_ecall",
            9 => "trap_supervisor_ecall",
            11 => "trap_machine_ecall",
            12 => "trap_instruction_page_fault",
            13 => "trap_load_page_fault",
            15 => "trap_store_page_fault",
            _ => "trap_unknown",
        };
        // As Spike's `-l` log prints them: the tval line only for causes
        // that carry a tval, which excludes ECALL.
        write!(f, "core   0: exception {name}, epc {:#018x}", self.pc)?;
        if !matches!(self.cause, 8 | 9 | 11) {
            write!(f, "\ncore   0:           tval {:#018x}", self.tval)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn traps_print_like_spike() {
        let illegal = Trap {
            privilege: Privilege::User,
            target: Privilege::Machine,
            pc: 0x8000_00e0,
            cause: 2,
            tval: 0x7444_5073,
        };
        assert_eq!(
            illegal.to_string(),
            "core   0: exception trap_illegal_instruction, epc 0x00000000800000e0\n\
             core   0:           tval 0x0000000074445073"
        );
        let trap = Trap {
            privilege: Privilege::User,
            target: Privilege::Machine,
            pc: 0x8000_0048,
            cause: Exception::EnvironmentCall.cause(Privilege::User),
            tval: 0,
        };
        assert_eq!(
            trap.to_string(),
            "core   0: exception trap_user_ecall, epc 0x0000000080000048"
        );
    }
}
