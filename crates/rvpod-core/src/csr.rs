//! The control and status register file.
//!
//! # Status
//!
//! Machine, supervisor and user mode. Implements the machine and supervisor
//! trap CSRs, trap delegation, `satp` (Bare and Sv39), the counters
//! (`cycle`, `instret`) with `mcounteren`/`scounteren`, `menvcfg`/`senvcfg`,
//! `time` (driven by the host from the platform timer), Sstc's `stimecmp`,
//! PMP registers that read as zero (no PMP entries), and the floating-point
//! CSRs (`fflags`, `frm`, `fcsr`) behind `mstatus.FS`. Any other address is
//! illegal.

use rvpod_state::{Reader, StateError, Writer};

use crate::mmu::{SATP_MODE_BARE, SATP_MODE_SV39};
use crate::trace::Privilege;
use crate::trap::irq;

/// CSR addresses.
pub mod addr {
    pub const FFLAGS: u16 = 0x001;
    pub const FRM: u16 = 0x002;
    pub const FCSR: u16 = 0x003;

    pub const SSTATUS: u16 = 0x100;
    pub const SIE: u16 = 0x104;
    pub const STVEC: u16 = 0x105;
    pub const SCOUNTEREN: u16 = 0x106;
    pub const SENVCFG: u16 = 0x10a;
    pub const SSCRATCH: u16 = 0x140;
    pub const SEPC: u16 = 0x141;
    pub const SCAUSE: u16 = 0x142;
    pub const STVAL: u16 = 0x143;
    pub const SIP: u16 = 0x144;
    pub const STIMECMP: u16 = 0x14d;
    pub const SATP: u16 = 0x180;

    pub const CYCLE: u16 = 0xc00;
    pub const TIME: u16 = 0xc01;
    pub const INSTRET: u16 = 0xc02;
    pub const HPMCOUNTER31: u16 = 0xc1f;

    pub const MSTATUS: u16 = 0x300;
    pub const MISA: u16 = 0x301;
    pub const MEDELEG: u16 = 0x302;
    pub const MIDELEG: u16 = 0x303;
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

/// `mstatus` and `sstatus` fields.
pub mod mstatus {
    pub const SIE: u64 = 1 << 1;
    pub const MIE: u64 = 1 << 3;
    pub const SPIE: u64 = 1 << 5;
    pub const MPIE: u64 = 1 << 7;
    pub const SPP: u64 = 1 << 8;
    pub const MPP_SHIFT: u32 = 11;
    pub const MPP: u64 = 0b11 << MPP_SHIFT;
    /// The floating-point unit's state: Off, Initial, Clean or Dirty.
    pub const FS: u64 = 0b11 << 13;
    /// FS = Dirty.
    pub const FS_DIRTY: u64 = FS;
    pub const MPRV: u64 = 1 << 17;
    pub const SUM: u64 = 1 << 18;
    pub const MXR: u64 = 1 << 19;
    pub const TVM: u64 = 1 << 20;
    pub const TW: u64 = 1 << 21;
    pub const TSR: u64 = 1 << 22;
    /// `UXL` = 2 (64-bit), read-only.
    pub const UXL_64: u64 = 2 << 32;
    /// `SXL` = 2 (64-bit), read-only.
    pub const SXL_64: u64 = 2 << 34;
    /// State Dirty: set when FS is Dirty. Read-only; computed on read.
    pub const SD: u64 = 1 << 63;
}

/// `misa`: RV64 with A, C, D, F, I, M, S and U.
pub const MISA_VALUE: u64 =
    2 << 62 | 1 << 0 | 1 << 2 | 1 << 3 | 1 << 5 | 1 << 8 | 1 << 12 | 1 << 18 | 1 << 20;

const MSTATUS_WRITABLE: u64 = mstatus::SIE
    | mstatus::MIE
    | mstatus::SPIE
    | mstatus::MPIE
    | mstatus::SPP
    | mstatus::MPP
    | mstatus::FS
    | mstatus::MPRV
    | mstatus::SUM
    | mstatus::MXR
    | mstatus::TVM
    | mstatus::TW
    | mstatus::TSR;
/// The `mstatus` bits visible through `sstatus`.
const SSTATUS_VISIBLE: u64 = mstatus::SIE
    | mstatus::SPIE
    | mstatus::SPP
    | mstatus::FS
    | mstatus::SUM
    | mstatus::MXR
    | mstatus::UXL_64
    | mstatus::SD;
const SSTATUS_WRITABLE: u64 =
    mstatus::SIE | mstatus::SPIE | mstatus::SPP | mstatus::FS | mstatus::SUM | mstatus::MXR;
/// `fflags`: NX, UF, OF, DZ, NV.
const FFLAGS_MASK: u8 = 0x1f;
/// `frm`: a 3-bit rounding mode.
const FRM_MASK: u8 = 0x7;

/// Interrupt enable/pending bits that exist: SSI, MSI, STI, MTI, SEI, MEI.
const INTERRUPTS: u64 =
    1 << irq::SSI | 1 << irq::MSI | 1 << irq::STI | 1 << irq::MTI | 1 << irq::SEI | 1 << irq::MEI;
/// Supervisor interrupts, the only ones that can be delegated.
const SUPERVISOR_INTERRUPTS: u64 = 1 << irq::SSI | 1 << irq::STI | 1 << irq::SEI;
/// `mip` bits software can write (the machine bits come from devices).
const MIP_WRITABLE: u64 = SUPERVISOR_INTERRUPTS;
/// Delegable exceptions: all but ECALL from M (11) and the reserved 10 and 14.
const MEDELEG_WRITABLE: u64 = 0xb3ff;
const COUNTEREN_WRITABLE: u64 = 0b111; // CY, TM, IR
const SENVCFG_WRITABLE: u64 = 1; // FIOM
/// `menvcfg.STCE`: enables Sstc's `stimecmp`.
pub const MENVCFG_STCE: u64 = 1 << 63;
const MENVCFG_WRITABLE: u64 = 1 | MENVCFG_STCE; // FIOM, STCE
/// `satp` fields: MODE (63:60), ASID (59:44), PPN (43:0).
const SATP_WRITABLE: u64 = 0xf << 60 | 0xffff << 44 | ((1 << 44) - 1);

/// The access was not allowed: the hart raises an illegal-instruction
/// exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IllegalCsr;

/// CSR state.
#[derive(Clone, Debug)]
pub struct Csrs {
    pub mstatus: u64,
    pub medeleg: u64,
    pub mideleg: u64,
    pub mie: u64,
    /// The software-writable `mip` bits (SSIP, STIP, SEIP).
    pub mip_sw: u64,
    /// The `mip` bits driven by devices (MSIP, MTIP, MEIP, and SEIP from
    /// the interrupt controller). Read as `mip_sw | mip_hw`.
    pub mip_hw: u64,
    pub mtvec: u64,
    pub mcounteren: u64,
    pub menvcfg: u64,
    pub mscratch: u64,
    pub mepc: u64,
    pub mcause: u64,
    pub mtval: u64,
    pub stvec: u64,
    pub scounteren: u64,
    pub senvcfg: u64,
    pub sscratch: u64,
    pub sepc: u64,
    pub scause: u64,
    pub stval: u64,
    pub satp: u64,
    /// Sstc's supervisor timer compare value.
    pub stimecmp: u64,
    /// The platform timer (`mtime`), which the host keeps current. Read
    /// through the `time` CSR and compared against `stimecmp`.
    pub time: u64,
    pub mcycle: u64,
    pub minstret: u64,
    /// Accrued floating-point exception flags.
    pub fflags: u8,
    /// The dynamic rounding mode. Values 5 to 7 are reserved; an
    /// instruction that uses one is illegal.
    pub frm: u8,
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
            mstatus: mstatus::UXL_64 | mstatus::SXL_64,
            medeleg: 0,
            mideleg: 0,
            mie: 0,
            mip_sw: 0,
            mip_hw: 0,
            mtvec: 0,
            mcounteren: 0,
            menvcfg: 0,
            mscratch: 0,
            mepc: 0,
            mcause: 0,
            mtval: 0,
            stvec: 0,
            scounteren: 0,
            senvcfg: 0,
            sscratch: 0,
            sepc: 0,
            scause: 0,
            stval: 0,
            satp: 0,
            stimecmp: u64::MAX,
            time: 0,
            fflags: 0,
            frm: 0,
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

/// Returns `true` if `csr` names a CSR this hart implements.
#[must_use]
pub const fn exists(csr: u16) -> bool {
    matches!(
        csr,
        FFLAGS
            | FRM
            | FCSR
            | SSTATUS
            | STIMECMP
            | SIE
            | STVEC
            | SCOUNTEREN
            | SENVCFG
            | SSCRATCH
            | SEPC
            | SCAUSE
            | STVAL
            | SIP
            | SATP
            | CYCLE..=HPMCOUNTER31
            | MSTATUS
            | MISA
            | MEDELEG
            | MIDELEG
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

/// Decodes a 2-bit `MPP`-style field into a privilege level.
const fn privilege_from_bits(bits: u64) -> Privilege {
    match bits & 0b11 {
        0 => Privilege::User,
        1 => Privilege::Supervisor,
        _ => Privilege::Machine,
    }
}

impl Csrs {
    /// `mstatus.MPP` as a privilege level.
    #[must_use]
    pub const fn mpp(&self) -> Privilege {
        privilege_from_bits(self.mstatus >> mstatus::MPP_SHIFT)
    }

    /// `mstatus.SPP` as a privilege level.
    #[must_use]
    pub const fn spp(&self) -> Privilege {
        if self.mstatus & mstatus::SPP != 0 {
            Privilege::Supervisor
        } else {
            Privilege::User
        }
    }

    /// The full value of `mip`.
    #[must_use]
    pub const fn mip(&self) -> u64 {
        let mip = self.mip_sw | self.mip_hw;
        if self.sstc() {
            let stip = if self.time >= self.stimecmp {
                1 << irq::STI
            } else {
                0
            };
            (mip & !(1 << irq::STI)) | stip
        } else {
            mip
        }
    }

    /// Whether the floating-point unit is enabled (`mstatus.FS` is not Off).
    #[must_use]
    pub const fn fp_enabled(&self) -> bool {
        self.mstatus & mstatus::FS != 0
    }

    /// Marks the floating-point state Dirty, as any change to it must.
    pub fn set_fp_dirty(&mut self) {
        self.mstatus |= mstatus::FS_DIRTY;
    }

    /// `mstatus` as software reads it, with SD derived from FS.
    const fn mstatus_view(&self) -> u64 {
        if self.mstatus & mstatus::FS == mstatus::FS_DIRTY {
            self.mstatus | mstatus::SD
        } else {
            self.mstatus
        }
    }

    /// Whether Sstc is enabled (`menvcfg.STCE`).
    #[must_use]
    pub const fn sstc(&self) -> bool {
        self.menvcfg & MENVCFG_STCE != 0
    }

    /// Checks that `privilege` may access `csr` at all, without reading it.
    ///
    /// # Errors
    /// [`IllegalCsr`] if the CSR does not exist, needs a higher privilege, or
    /// is `satp` accessed from S-mode while `mstatus.TVM` is set, or a
    /// floating-point CSR while `mstatus.FS` is Off.
    pub const fn check_access(&self, csr: u16, privilege: Privilege) -> Result<(), IllegalCsr> {
        let supervisor = privilege as u8 == Privilege::Supervisor as u8;
        let tvm = csr == SATP && supervisor && self.mstatus & mstatus::TVM != 0;
        // S-mode reaches stimecmp only when M-mode enables Sstc and lets it
        // see time (mcounteren.TM).
        let stimecmp_blocked =
            csr == STIMECMP && supervisor && (!self.sstc() || self.mcounteren & 0b10 == 0);
        let fp_off = matches!(csr, FFLAGS | FRM | FCSR) && !self.fp_enabled();
        if (privilege as u16) < (csr >> 8) & 0b11
            || !exists(csr)
            || tvm
            || stimecmp_blocked
            || fp_off
        {
            Err(IllegalCsr)
        } else {
            Ok(())
        }
    }

    /// Reads a CSR from `privilege`.
    ///
    /// # Errors
    /// [`IllegalCsr`] if [`Csrs::check_access`] fails, or a user-level counter
    /// is not enabled for `privilege`.
    pub fn read(&self, csr: u16, privilege: Privilege) -> Result<u64, IllegalCsr> {
        self.check_access(csr, privilege)?;
        Ok(match csr {
            CYCLE..=HPMCOUNTER31 => {
                let bit = 1 << (csr - CYCLE);
                let enabled = match privilege {
                    Privilege::Machine => true,
                    Privilege::Supervisor => self.mcounteren & bit != 0,
                    Privilege::User => self.mcounteren & self.scounteren & bit != 0,
                };
                if !enabled {
                    return Err(IllegalCsr);
                }
                match csr {
                    CYCLE => self.mcycle,
                    TIME => self.time,
                    INSTRET => self.minstret,
                    _ => 0,
                }
            }
            FFLAGS => u64::from(self.fflags),
            FRM => u64::from(self.frm),
            FCSR => u64::from(self.frm << 5 | self.fflags),
            SSTATUS => self.mstatus_view() & SSTATUS_VISIBLE,
            SIE => self.mie & self.mideleg,
            STVEC => self.stvec,
            SCOUNTEREN => self.scounteren,
            SENVCFG => self.senvcfg,
            SSCRATCH => self.sscratch,
            SEPC => self.sepc,
            SCAUSE => self.scause,
            STVAL => self.stval,
            SIP => self.mip() & self.mideleg,
            SATP => self.satp,
            STIMECMP => self.stimecmp,
            MSTATUS => self.mstatus_view(),
            MISA => MISA_VALUE,
            MEDELEG => self.medeleg,
            MIDELEG => self.mideleg,
            MIE => self.mie,
            MTVEC => self.mtvec,
            MCOUNTEREN => self.mcounteren,
            MENVCFG => self.menvcfg,
            MSCRATCH => self.mscratch,
            MEPC => self.mepc,
            MCAUSE => self.mcause,
            MTVAL => self.mtval,
            MIP => self.mip(),
            MCYCLE => self.mcycle,
            MINSTRET => self.minstret,
            MCOUNTINHIBIT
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
    ///
    /// Returns `true` if the write changed `satp`, so the caller must flush
    /// the TLB. Other translation inputs (`MPRV`, `MPP`, `SUM`, `MXR`) are
    /// re-checked on every TLB hit and need no flush.
    pub fn write(&mut self, csr: u16, value: u64) -> bool {
        match csr {
            MSTATUS => {
                let mut value = value & MSTATUS_WRITABLE;
                // MPP = 2 is reserved; treat it as U.
                if value & mstatus::MPP == 2 << mstatus::MPP_SHIFT {
                    value &= !mstatus::MPP;
                }
                self.mstatus = (self.mstatus & !MSTATUS_WRITABLE) | value;
            }
            SSTATUS => {
                self.mstatus = (self.mstatus & !SSTATUS_WRITABLE) | (value & SSTATUS_WRITABLE);
            }
            FFLAGS | FRM | FCSR => {
                match csr {
                    FFLAGS => self.fflags = value as u8 & FFLAGS_MASK,
                    FRM => self.frm = value as u8 & FRM_MASK,
                    _ => {
                        self.fflags = value as u8 & FFLAGS_MASK;
                        self.frm = (value >> 5) as u8 & FRM_MASK;
                    }
                }
                self.set_fp_dirty();
            }
            SATP => {
                let mode = value >> 60;
                // A write with an unsupported mode has no effect at all.
                if mode == SATP_MODE_BARE || mode == SATP_MODE_SV39 {
                    self.satp = value & SATP_WRITABLE;
                    return true;
                }
            }
            MEDELEG => self.medeleg = value & MEDELEG_WRITABLE,
            MIDELEG => self.mideleg = value & SUPERVISOR_INTERRUPTS,
            MIE => self.mie = value & INTERRUPTS,
            MIP => {
                // With Sstc, STIP follows stimecmp and is not writable.
                let writable = if self.sstc() {
                    MIP_WRITABLE & !(1 << irq::STI)
                } else {
                    MIP_WRITABLE
                };
                self.mip_sw = (self.mip_sw & !writable) | (value & writable);
            }
            STIMECMP => self.stimecmp = value,
            SIE => self.mie = (self.mie & !self.mideleg) | (value & self.mideleg & INTERRUPTS),
            SIP => {
                // Only SSIP is writable through sip, and only when delegated.
                let mask = 1 << irq::SSI & self.mideleg;
                self.mip_sw = (self.mip_sw & !mask) | (value & mask);
            }
            // Modes 2 and 3 are reserved; fall back to direct mode.
            MTVEC => self.mtvec = legal_tvec(value),
            STVEC => self.stvec = legal_tvec(value),
            MCOUNTEREN => self.mcounteren = value & COUNTEREN_WRITABLE,
            SCOUNTEREN => self.scounteren = value & COUNTEREN_WRITABLE,
            MENVCFG => self.menvcfg = value & MENVCFG_WRITABLE,
            SENVCFG => self.senvcfg = value & SENVCFG_WRITABLE,
            MSCRATCH => self.mscratch = value,
            SSCRATCH => self.sscratch = value,
            // With the C extension, only bit 0 is always zero.
            MEPC => self.mepc = value & !1,
            SEPC => self.sepc = value & !1,
            MCAUSE => self.mcause = value,
            SCAUSE => self.scause = value,
            MTVAL => self.mtval = value,
            STVAL => self.stval = value,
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
        false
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

impl Csrs {
    /// Writes every field, in a fixed order. `mip` is saved as its two
    /// halves (software-writable and device-driven) because the machine
    /// recomputes only the second.
    pub fn save_state(&self, w: &mut Writer) {
        for v in [
            self.mstatus,
            self.medeleg,
            self.mideleg,
            self.mie,
            self.mip_sw,
            self.mip_hw,
            self.mtvec,
            self.mcounteren,
            self.menvcfg,
            self.mscratch,
            self.mepc,
            self.mcause,
            self.mtval,
            self.stvec,
            self.scounteren,
            self.senvcfg,
            self.sscratch,
            self.sepc,
            self.scause,
            self.stval,
            self.satp,
            self.stimecmp,
            self.time,
            self.mcycle,
            self.minstret,
        ] {
            w.u64(v);
        }
        w.u8(self.fflags);
        w.u8(self.frm);
        w.bool(self.mcycle_written);
        w.bool(self.minstret_written);
    }

    /// Reads what [`Csrs::save_state`] wrote.
    ///
    /// # Errors
    /// [`StateError`] if the input is short or holds a value no write could
    /// have left (a rounding mode above 7, flags above `NV`, an unsupported
    /// `satp` mode).
    pub fn load_state(r: &mut Reader<'_>) -> Result<Self, StateError> {
        let mut next = || r.u64();
        let csrs = Self {
            mstatus: next()?,
            medeleg: next()?,
            mideleg: next()?,
            mie: next()?,
            mip_sw: next()?,
            mip_hw: next()?,
            mtvec: next()?,
            mcounteren: next()?,
            menvcfg: next()?,
            mscratch: next()?,
            mepc: next()?,
            mcause: next()?,
            mtval: next()?,
            stvec: next()?,
            scounteren: next()?,
            senvcfg: next()?,
            sscratch: next()?,
            sepc: next()?,
            scause: next()?,
            stval: next()?,
            satp: next()?,
            stimecmp: next()?,
            time: next()?,
            mcycle: next()?,
            minstret: next()?,
            fflags: r.u8()?,
            frm: r.u8()?,
            mcycle_written: r.bool()?,
            minstret_written: r.bool()?,
        };
        if csrs.fflags & !FFLAGS_MASK != 0 || csrs.frm & !FRM_MASK != 0 {
            return Err(StateError::Invalid("a floating-point CSR out of range"));
        }
        let mode = csrs.satp >> 60;
        if mode != SATP_MODE_BARE && mode != SATP_MODE_SV39 {
            return Err(StateError::Invalid("an unsupported satp mode"));
        }
        Ok(csrs)
    }
}

const fn legal_tvec(value: u64) -> u64 {
    if value & 0b11 >= 2 {
        value & !0b11
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_modes_cannot_touch_higher_csrs() {
        let csrs = Csrs::default();
        assert_eq!(csrs.read(MSTATUS, Privilege::User), Err(IllegalCsr));
        assert_eq!(csrs.read(MSTATUS, Privilege::Supervisor), Err(IllegalCsr));
        assert_eq!(csrs.read(SSTATUS, Privilege::User), Err(IllegalCsr));
        assert!(csrs.read(SSTATUS, Privilege::Supervisor).is_ok());
        assert!(csrs.read(MSTATUS, Privilege::Machine).is_ok());
    }

    #[test]
    fn counters_need_mcounteren_and_scounteren() {
        let mut csrs = Csrs::default();
        assert_eq!(csrs.read(INSTRET, Privilege::Supervisor), Err(IllegalCsr));
        csrs.write(MCOUNTEREN, 0b100);
        assert_eq!(csrs.read(INSTRET, Privilege::Supervisor), Ok(0));
        assert_eq!(csrs.read(INSTRET, Privilege::User), Err(IllegalCsr));
        csrs.write(SCOUNTEREN, 0b100);
        assert_eq!(csrs.read(INSTRET, Privilege::User), Ok(0));
        assert_eq!(csrs.read(CYCLE, Privilege::User), Err(IllegalCsr));
    }

    #[test]
    fn warl_fields() {
        let mut csrs = Csrs::default();
        csrs.write(MSTATUS, u64::MAX);
        assert_eq!(
            csrs.mstatus,
            MSTATUS_WRITABLE | mstatus::UXL_64 | mstatus::SXL_64
        );
        assert_eq!(csrs.mpp(), Privilege::Machine);
        csrs.write(MSTATUS, 1 << mstatus::MPP_SHIFT);
        assert_eq!(csrs.mpp(), Privilege::Supervisor);
        csrs.write(MSTATUS, 2 << mstatus::MPP_SHIFT);
        assert_eq!(csrs.mpp(), Privilege::User);
        csrs.write(MEPC, 0x8000_0003);
        assert_eq!(csrs.mepc, 0x8000_0002);
        csrs.write(MTVEC, 0x8000_0003);
        assert_eq!(csrs.mtvec, 0x8000_0000);
        csrs.write(MEDELEG, u64::MAX);
        assert_eq!(
            csrs.medeleg & (1 << 11),
            0,
            "ECALL from M is never delegated"
        );
    }

    #[test]
    fn sstatus_sie_and_sip_are_views() {
        let mut csrs = Csrs::default();
        csrs.write(SSTATUS, u64::MAX);
        assert_eq!(csrs.mstatus & mstatus::MIE, 0, "sstatus cannot set MIE");
        assert_ne!(csrs.mstatus & mstatus::SUM, 0);

        csrs.write(MIDELEG, 1 << irq::STI);
        csrs.write(SIE, u64::MAX);
        assert_eq!(csrs.mie, 1 << irq::STI);
        csrs.write(MIP, 1 << irq::STI | 1 << irq::SSI);
        assert_eq!(csrs.read(SIP, Privilege::Supervisor), Ok(1 << irq::STI));
    }

    #[test]
    fn satp_ignores_unsupported_modes_and_respects_tvm() {
        let mut csrs = Csrs::default();
        csrs.write(SATP, 9 << 60 | 0x1234); // Sv48: not supported
        assert_eq!(csrs.satp, 0);
        csrs.write(SATP, 8 << 60 | 0x1234);
        assert_eq!(csrs.satp, 8 << 60 | 0x1234);
        csrs.write(MSTATUS, mstatus::TVM);
        assert_eq!(csrs.read(SATP, Privilege::Supervisor), Err(IllegalCsr));
        assert!(csrs.read(SATP, Privilege::Machine).is_ok());
    }

    #[test]
    fn time_and_sstc() {
        let mut csrs = Csrs {
            time: 1000,
            ..Csrs::default()
        };
        assert_eq!(csrs.read(TIME, Privilege::Machine), Ok(1000));
        assert_eq!(csrs.read(TIME, Privilege::Supervisor), Err(IllegalCsr));
        csrs.write(MCOUNTEREN, 0b010);
        assert_eq!(csrs.read(TIME, Privilege::Supervisor), Ok(1000));

        // stimecmp needs STCE before S-mode can touch it.
        assert_eq!(csrs.read(STIMECMP, Privilege::Supervisor), Err(IllegalCsr));
        csrs.write(MENVCFG, MENVCFG_STCE);
        csrs.write(STIMECMP, 2000);
        assert_eq!(csrs.mip() & (1 << irq::STI), 0);
        csrs.time = 2000;
        assert_ne!(csrs.mip() & (1 << irq::STI), 0);
        // Software cannot clear STIP while Sstc drives it.
        csrs.write(MIP, 0);
        assert_ne!(csrs.mip() & (1 << irq::STI), 0);
    }

    #[test]
    fn writing_one_counter_does_not_stop_the_other() {
        let mut csrs = Csrs::default();
        csrs.write(MCYCLE, 100);
        csrs.retire();
        assert_eq!((csrs.mcycle, csrs.minstret), (100, 1));
        csrs.write(MINSTRET, 50);
        csrs.retire();
        assert_eq!((csrs.mcycle, csrs.minstret), (101, 50));
        csrs.retire();
        assert_eq!((csrs.mcycle, csrs.minstret), (102, 51));
    }

    #[test]
    fn state_round_trips_and_rejects_impossible_values() {
        let mut csrs = Csrs::default();
        csrs.write(MSTATUS, mstatus::SIE | mstatus::SUM | mstatus::FS);
        csrs.write(MIDELEG, 1 << irq::STI);
        csrs.write(SATP, 8 << 60 | 0x1234);
        csrs.write(MEPC, 0x8000_1000);
        csrs.mip_hw = 1 << irq::MTI;
        csrs.time = 99;
        csrs.stimecmp = 1234;
        csrs.frm = 3;
        csrs.fflags = 0x11;
        let mut w = Writer::new();
        csrs.save_state(&mut w);
        let bytes = w.into_vec();
        let mut r = Reader::new(&bytes);
        let loaded = Csrs::load_state(&mut r).unwrap();
        assert_eq!(r.finish(), Ok(()));
        let mut again = Writer::new();
        loaded.save_state(&mut again);
        assert_eq!(again.as_bytes(), &bytes[..]);
        assert_eq!(loaded.mstatus, csrs.mstatus);
        assert_eq!(loaded.mip(), csrs.mip());

        let mut bad = bytes.clone();
        let frm_at = bad.len() - 3;
        bad[frm_at] = 9;
        assert!(Csrs::load_state(&mut Reader::new(&bad)).is_err());
        assert!(Csrs::load_state(&mut Reader::new(&bytes[..10])).is_err());
    }

    #[test]
    fn exists_matches_read() {
        let mut csrs = Csrs::default();
        csrs.mstatus |= mstatus::FS; // so the floating-point CSRs are reachable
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
        assert_eq!(csrs.read(0x744, Privilege::Machine), Err(IllegalCsr)); // mnstatus
        assert!(is_read_only(MHARTID));
        assert!(!is_read_only(MSTATUS));
    }
}
