//! The control and status register file.
//!
//! # Phase 1 status
//!
//! Machine mode and user mode only. Implements the machine trap CSRs, the
//! counters (`cycle`, `instret`), `mcounteren`, `menvcfg`, and PMP registers
//! that read as zero (no PMP entries). `time` and the supervisor CSRs arrive
//! with the CLINT and S-mode in phase 2. Any other address is illegal.

use crate::trace::Privilege;

/// CSR addresses.
pub mod addr {
    pub const CYCLE: u16 = 0xc00;
    pub const TIME: u16 = 0xc01;
    pub const INSTRET: u16 = 0xc02;
    pub const HPMCOUNTER31: u16 = 0xc1f;

    pub const MSTATUS: u16 = 0x300;
    pub const MISA: u16 = 0x301;
    pub const MIE: u16 = 0x304;
    pub const MTVEC: u16 = 0x305;
    pub const MCOUNTEREN: u16 = 0x306;
    pub const MENVCFG: u16 = 0x30a;
    pub const MCOUNTINHIBIT: u16 = 0x320;
    pub const MHPMEVENT3: u16 = 0x323;
    pub const MHPMEVENT31: u16 = 0x33f;
    pub const MSCRATCH: u16 = 0x340;
    pub const MEPC: u16 = 0x341;
    pub const MCAUSE: u16 = 0x342;
    pub const MTVAL: u16 = 0x343;
    pub const MIP: u16 = 0x344;
    pub const PMPCFG0: u16 = 0x3a0;
    pub const PMPCFG15: u16 = 0x3af;
    pub const PMPADDR0: u16 = 0x3b0;
    pub const PMPADDR63: u16 = 0x3ef;
    pub const MCYCLE: u16 = 0xb00;
    pub const MINSTRET: u16 = 0xb02;
    pub const MHPMCOUNTER3: u16 = 0xb03;
    pub const MHPMCOUNTER31: u16 = 0xb1f;
    pub const MVENDORID: u16 = 0xf11;
    pub const MARCHID: u16 = 0xf12;
    pub const MIMPID: u16 = 0xf13;
    pub const MHARTID: u16 = 0xf14;
    pub const MCONFIGPTR: u16 = 0xf15;
}

#[allow(clippy::wildcard_imports)] // the address table reads best unqualified
use addr::*;

/// `mstatus` fields.
pub mod mstatus {
    pub const MIE: u64 = 1 << 3;
    pub const MPIE: u64 = 1 << 7;
    pub const MPP_SHIFT: u32 = 11;
    pub const MPP: u64 = 0b11 << MPP_SHIFT;
    pub const MPRV: u64 = 1 << 17;
    /// `UXL` = 2 (64-bit), read-only.
    pub const UXL_64: u64 = 2 << 32;
}

/// `misa`: RV64 with A, C, I, M and U.
pub const MISA_VALUE: u64 = 2 << 62 | 1 << 0 | 1 << 2 | 1 << 8 | 1 << 12 | 1 << 20;

const MSTATUS_WRITABLE: u64 = mstatus::MIE | mstatus::MPIE | mstatus::MPP | mstatus::MPRV;
const MIE_WRITABLE: u64 = 1 << 3 | 1 << 7 | 1 << 11; // MSIE, MTIE, MEIE
const MCOUNTEREN_WRITABLE: u64 = 0b111; // CY, TM, IR
const MENVCFG_WRITABLE: u64 = 1; // FIOM

/// The access was not allowed: the hart raises an illegal-instruction
/// exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IllegalCsr;

/// Machine-mode CSR state.
#[derive(Clone, Debug)]
pub struct Csrs {
    pub mstatus: u64,
    pub mtvec: u64,
    pub mepc: u64,
    pub mcause: u64,
    pub mtval: u64,
    pub mscratch: u64,
    pub mie: u64,
    pub mcounteren: u64,
    pub menvcfg: u64,
    pub mcycle: u64,
    pub minstret: u64,
    /// Set when the current instruction wrote `mcycle`, so the written value
    /// is not then incremented. Each counter has its own flag: writing one
    /// does not stop the other counting.
    mcycle_written: bool,
    /// As `mcycle_written`, for `minstret`.
    minstret_written: bool,
}

impl Default for Csrs {
    fn default() -> Self {
        Self {
            mstatus: mstatus::UXL_64,
            mtvec: 0,
            mepc: 0,
            mcause: 0,
            mtval: 0,
            mscratch: 0,
            mie: 0,
            mcounteren: 0,
            menvcfg: 0,
            mcycle: 0,
            minstret: 0,
            mcycle_written: false,
            minstret_written: false,
        }
    }
}

/// Returns `true` if `csr` is in the read-only half of the address space.
#[must_use]
pub const fn is_read_only(csr: u16) -> bool {
    (csr >> 10) & 0b11 == 0b11
}

/// Returns `true` if `csr` names a CSR this hart implements. `time` arrives
/// with the CLINT in phase 2.
#[must_use]
pub const fn exists(csr: u16) -> bool {
    csr != TIME
        && matches!(
            csr,
            CYCLE..=HPMCOUNTER31
                | MSTATUS
                | MISA
                | MIE
                | MTVEC
                | MCOUNTEREN
                | MENVCFG
                | MSCRATCH
                | MEPC
                | MCAUSE
                | MTVAL
                | MCYCLE
                | MINSTRET
                | MIP
                | MCOUNTINHIBIT
                | MHPMEVENT3..=MHPMEVENT31
                | MHPMCOUNTER3..=MHPMCOUNTER31
                | PMPCFG0..=PMPCFG15
                | PMPADDR0..=PMPADDR63
                | MVENDORID
                | MARCHID
                | MIMPID
                | MHARTID
                | MCONFIGPTR
        )
}

/// Checks that `privilege` may access `csr` at all, without reading it.
///
/// # Errors
/// [`IllegalCsr`] if the CSR does not exist or needs a higher privilege.
pub const fn check_access(csr: u16, privilege: Privilege) -> Result<(), IllegalCsr> {
    if (privilege as u16) < (csr >> 8) & 0b11 || !exists(csr) {
        Err(IllegalCsr)
    } else {
        Ok(())
    }
}

impl Csrs {
    /// The value of `mstatus.MPP` as a privilege level.
    #[must_use]
    pub fn mpp(&self) -> Privilege {
        if (self.mstatus & mstatus::MPP) >> mstatus::MPP_SHIFT == 3 {
            Privilege::Machine
        } else {
            Privilege::User
        }
    }

    /// Reads a CSR from `privilege`.
    ///
    /// # Errors
    /// [`IllegalCsr`] if the CSR does not exist or `privilege` may not access it.
    pub fn read(&self, csr: u16, privilege: Privilege) -> Result<u64, IllegalCsr> {
        check_access(csr, privilege)?;
        Ok(match csr {
            CYCLE..=HPMCOUNTER31 => {
                let index = u32::from(csr - CYCLE);
                if privilege != Privilege::Machine && self.mcounteren & (1 << index) == 0 {
                    return Err(IllegalCsr);
                }
                match csr {
                    CYCLE => self.mcycle,
                    INSTRET => self.minstret,
                    _ => 0,
                }
            }
            MSTATUS => self.mstatus,
            MISA => MISA_VALUE,
            MIE => self.mie,
            MTVEC => self.mtvec,
            MCOUNTEREN => self.mcounteren,
            MENVCFG => self.menvcfg,
            MSCRATCH => self.mscratch,
            MEPC => self.mepc,
            MCAUSE => self.mcause,
            MTVAL => self.mtval,
            MCYCLE => self.mcycle,
            MINSTRET => self.minstret,
            MIP
            | MCOUNTINHIBIT
            | MHPMEVENT3..=MHPMEVENT31
            | MHPMCOUNTER3..=MHPMCOUNTER31
            | PMPCFG0..=PMPCFG15
            | PMPADDR0..=PMPADDR63
            | MVENDORID
            | MARCHID
            | MIMPID
            | MHARTID
            | MCONFIGPTR => 0,
            _ => unreachable!("check_access rejects CSRs that do not exist"),
        })
    }

    /// Writes a CSR, applying each field's WARL rules. The caller has already
    /// checked that the CSR exists, is accessible and is not read-only.
    pub fn write(&mut self, csr: u16, value: u64) {
        match csr {
            MSTATUS => {
                // MPP holds only legal levels: M stays M, anything else is U.
                let mut value = value & MSTATUS_WRITABLE;
                if value & mstatus::MPP != mstatus::MPP {
                    value &= !mstatus::MPP;
                }
                self.mstatus = (self.mstatus & !MSTATUS_WRITABLE) | value;
            }
            MIE => self.mie = value & MIE_WRITABLE,
            // Modes 2 and 3 are reserved; fall back to direct mode.
            MTVEC => {
                self.mtvec = if value & 0b11 >= 2 {
                    value & !0b11
                } else {
                    value
                }
            }
            MCOUNTEREN => self.mcounteren = value & MCOUNTEREN_WRITABLE,
            MENVCFG => self.menvcfg = value & MENVCFG_WRITABLE,
            MSCRATCH => self.mscratch = value,
            // With the C extension, only bit 0 is always zero.
            MEPC => self.mepc = value & !1,
            MCAUSE => self.mcause = value,
            MTVAL => self.mtval = value,
            MCYCLE => {
                self.mcycle = value;
                self.mcycle_written = true;
            }
            MINSTRET => {
                self.minstret = value;
                self.minstret_written = true;
            }
            // misa is not writable; the rest read as zero.
            _ => {}
        }
    }

    /// Called once per retired instruction.
    pub(crate) fn retire(&mut self) {
        if !core::mem::take(&mut self.mcycle_written) {
            self.mcycle = self.mcycle.wrapping_add(1);
        }
        if !core::mem::take(&mut self.minstret_written) {
            self.minstret = self.minstret.wrapping_add(1);
        }
    }

    /// Called when an instruction traps instead of retiring.
    pub(crate) fn discard_step(&mut self) {
        self.mcycle_written = false;
        self.minstret_written = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_mode_cannot_touch_machine_csrs() {
        let csrs = Csrs::default();
        assert_eq!(csrs.read(addr::MSTATUS, Privilege::User), Err(IllegalCsr));
        assert!(csrs.read(addr::MSTATUS, Privilege::Machine).is_ok());
    }

    #[test]
    fn user_counters_need_mcounteren() {
        let mut csrs = Csrs::default();
        assert_eq!(csrs.read(addr::INSTRET, Privilege::User), Err(IllegalCsr));
        csrs.write(addr::MCOUNTEREN, 0b100);
        assert_eq!(csrs.read(addr::INSTRET, Privilege::User), Ok(0));
        assert_eq!(csrs.read(addr::CYCLE, Privilege::User), Err(IllegalCsr));
    }

    #[test]
    fn warl_fields() {
        let mut csrs = Csrs::default();
        csrs.write(addr::MSTATUS, u64::MAX);
        assert_eq!(csrs.mstatus, MSTATUS_WRITABLE | mstatus::UXL_64);
        assert_eq!(csrs.mpp(), Privilege::Machine);
        // S-mode (1) is not implemented, so MPP becomes U.
        csrs.write(addr::MSTATUS, 1 << mstatus::MPP_SHIFT);
        assert_eq!(csrs.mpp(), Privilege::User);
        csrs.write(addr::MEPC, 0x8000_0003);
        assert_eq!(csrs.mepc, 0x8000_0002);
        csrs.write(addr::MTVEC, 0x8000_0003);
        assert_eq!(csrs.mtvec, 0x8000_0000);
    }

    #[test]
    fn writing_one_counter_does_not_stop_the_other() {
        let mut csrs = Csrs::default();
        csrs.write(addr::MCYCLE, 100);
        csrs.retire();
        assert_eq!((csrs.mcycle, csrs.minstret), (100, 1));
        csrs.write(addr::MINSTRET, 50);
        csrs.retire();
        assert_eq!((csrs.mcycle, csrs.minstret), (101, 50));
        csrs.retire();
        assert_eq!((csrs.mcycle, csrs.minstret), (102, 51));
    }

    #[test]
    fn exists_matches_read() {
        let csrs = Csrs::default();
        for csr in 0..=0xfff {
            assert_eq!(
                exists(csr),
                csrs.read(csr, Privilege::Machine).is_ok(),
                "{csr:#x}"
            );
        }
    }

    #[test]
    fn unknown_and_absent_csrs_are_illegal() {
        let csrs = Csrs::default();
        assert_eq!(csrs.read(0x180, Privilege::Machine), Err(IllegalCsr)); // satp
        assert_eq!(csrs.read(0x744, Privilege::Machine), Err(IllegalCsr)); // mnstatus
        assert_eq!(csrs.read(addr::TIME, Privilege::Machine), Err(IllegalCsr));
        assert!(is_read_only(addr::MHARTID));
        assert!(!is_read_only(addr::MSTATUS));
    }
}
