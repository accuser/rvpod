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
            | Exception::StoreAccessFault { addr } => addr,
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
    /// The `pc` of the instruction that trapped (written to `mepc`).
    pub pc: u64,
    pub cause: u64,
    pub tval: u64,
}

impl fmt::Display for Trap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
            _ => "trap_unknown",
        };
        // Two lines, as Spike prints them.
        writeln!(f, "core   0: exception {name}, epc {:#018x}", self.pc)?;
        write!(f, "core   0:           tval {:#018x}", self.tval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn traps_print_as_two_lines() {
        let trap = Trap {
            privilege: Privilege::User,
            pc: 0x8000_0048,
            cause: Exception::EnvironmentCall.cause(Privilege::User),
            tval: 0,
        };
        assert_eq!(
            trap.to_string(),
            "core   0: exception trap_user_ecall, epc 0x0000000080000048\n\
             core   0:           tval 0x0000000000000000"
        );
    }
}
