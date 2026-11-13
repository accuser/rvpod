//! Hart state, the interpreter step, address translation and trap entry.

use rvpod_state::{Reader, StateError, Writer};

use crate::bus::{Bus, Size};
use crate::cache::DecodeCache;
use crate::csr::{Csrs, IllegalCsr, is_read_only, mstatus};
use crate::decode::{
    AluOp, AmoOp, BranchOp, CsrOp, CsrSrc, Decoded, FpOp, LoadOp, Op, decode, is_32bit,
};
use crate::fpu::{self, Double, Format, Rounding, Single};
use crate::mmu::{self, Access, Context, SATP_MODE_SV39, Tlb};
use crate::trace::Privilege;
use crate::trap::{Exception, INTERRUPT, Trap, irq};

const PAGE_SIZE: u64 = 4096;

/// The upper half of a NaN-boxed single-precision value.
const NAN_BOX: u64 = 0xffff_ffff_0000_0000;

/// NaN-boxes a single-precision value for a 64-bit `f` register.
const fn nan_box(single: u64) -> u64 {
    NAN_BOX | (single & 0xffff_ffff)
}

/// Reads a single-precision value from a 64-bit `f` register. A value that
/// is not properly NaN-boxed reads as the canonical NaN.
const fn unbox(reg: u64) -> u64 {
    if reg & NAN_BOX == NAN_BOX {
        reg & 0xffff_ffff
    } else {
        Single::CANONICAL_NAN
    }
}

/// Interrupts destined for the same privilege level, highest priority first.
const INTERRUPT_PRIORITY: [u64; 6] = [irq::MEI, irq::MSI, irq::MTI, irq::SEI, irq::SSI, irq::STI];

/// Architectural state of one hart.
#[derive(Clone, Debug)]
pub struct Hart {
    /// Integer registers. `x[0]` is always zero.
    pub x: [u64; 32],
    /// Floating-point registers. Single-precision values are NaN-boxed.
    pub f: [u64; 32],
    pub pc: u64,
    pub privilege: Privilege,
    pub csr: Csrs,
    /// Instructions retired since reset. Unlike `minstret`, the guest cannot
    /// write this, so it is safe to use for step budgets and statistics.
    pub instret: u64,
    /// When set, `EBREAK` stops the hart and returns control to the host
    /// instead of trapping. A debugging aid for hand-written test programs.
    pub ebreak_halts: bool,
    /// When set, `ECALL` from S-mode stops the hart with
    /// [`Stop::SupervisorCall`] so the host can service it as the SBI,
    /// instead of trapping to M-mode firmware.
    pub sbi_in_host: bool,
    /// Set when `WFI` retires; the host may then let time pass until an
    /// interrupt is due. The host clears it.
    pub waiting: bool,
    /// The physical address reserved by the last `LR`, if the reservation
    /// still holds.
    reservation: Option<u64>,
    /// Decoded instructions, keyed by physical address.
    cache: DecodeCache,
    tlb: Tlb,
}

/// State saved for a snapshot.
///
/// Not saved, because they are pure optimisations: the decoded-instruction
/// cache and the TLB. [`Hart::load_state`] flushes both. Everything the guest
/// can observe is: registers, `pc`, privilege, every CSR, the LR/SC
/// reservation and the `WFI` flag.
///
/// Also not saved: [`Hart::ebreak_halts`] and [`Hart::sbi_in_host`]. They
/// are the host's configuration of the machine (how it services `EBREAK` and
/// `ECALL`), not something the guest can observe, so the host sets them when
/// it builds the machine, and a restore leaves them as they are.
impl Hart {
    /// Writes the hart's state.
    pub fn save_state(&self, w: &mut Writer) {
        for &v in &self.x {
            w.u64(v);
        }
        for &v in &self.f {
            w.u64(v);
        }
        w.u64(self.pc);
        w.u8(self.privilege as u8);
        self.csr.save_state(w);
        w.u64(self.instret);
        w.bool(self.waiting);
        w.opt_u64(self.reservation);
    }

    /// Replaces the hart's state with what [`Hart::save_state`] wrote. The
    /// caches are flushed. Nothing changes if this fails.
    ///
    /// # Errors
    /// [`StateError`] if the input is short or holds a state no hart can
    /// be in (a bad privilege level, a non-zero `x0`).
    pub fn load_state(&mut self, r: &mut Reader<'_>) -> Result<(), StateError> {
        let mut x = [0u64; 32];
        for v in &mut x {
            *v = r.u64()?;
        }
        let mut f = [0u64; 32];
        for v in &mut f {
            *v = r.u64()?;
        }
        let pc = r.u64()?;
        let privilege = match r.u8()? {
            0 => Privilege::User,
            1 => Privilege::Supervisor,
            3 => Privilege::Machine,
            _ => return Err(StateError::Invalid("a privilege level that does not exist")),
        };
        let csr = Csrs::load_state(r)?;
        let instret = r.u64()?;
        let waiting = r.bool()?;
        let reservation = r.opt_u64()?;
        if x[0] != 0 {
            return Err(StateError::Invalid("x0 is not zero"));
        }
        self.x = x;
        self.f = f;
        self.pc = pc;
        self.privilege = privilege;
        self.csr = csr;
        self.instret = instret;
        self.waiting = waiting;
        self.reservation = reservation;
        self.flush_decode_cache();
        self.flush_tlb();
        Ok(())
    }
}

/// Why the hart returned control to the host instead of stepping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// `EBREAK` executed while [`Hart::ebreak_halts`] is set. `pc` points at
    /// the `EBREAK`.
    Breakpoint { pc: u64 },
    /// `ECALL` from S-mode while [`Hart::sbi_in_host`] is set. The host
    /// services the call from `a0`–`a7` and then calls
    /// [`Hart::complete_supervisor_call`].
    SupervisorCall { pc: u64 },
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
    /// Floating-point destination register and the value written, if any.
    pub fd: Option<(u8, u64)>,
}

/// The result of one step: an instruction retired, or a trap was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Retired(Retired),
    Trap(Trap),
}

/// What executing an instruction did, before it is committed.
#[derive(Clone, Copy)]
struct Effect {
    rd: Option<(u8, u64)>,
    fd: Option<(u8, u64)>,
    /// Floating-point exception flags to accrue into `fflags`.
    fflags: u8,
    next_pc: u64,
}

impl Hart {
    /// A hart reset to `pc` in machine mode with all registers zero.
    #[must_use]
    pub fn new(pc: u64) -> Self {
        Self {
            x: [0; 32],
            f: [0; 32],
            pc,
            privilege: Privilege::Machine,
            csr: Csrs::default(),
            instret: 0,
            ebreak_halts: false,
            sbi_in_host: false,
            waiting: false,
            reservation: None,
            cache: DecodeCache::new(),
            tlb: Tlb::new(),
        }
    }

    /// Discards every cached decoded instruction. The host must call this
    /// after writing guest memory behind the hart's back.
    pub fn flush_decode_cache(&mut self) {
        self.cache.flush();
    }

    /// Discards every cached address translation.
    pub fn flush_tlb(&mut self) {
        self.tlb.flush();
    }

    /// Finishes an `ECALL` the host serviced as the SBI: writes the result
    /// to `a0`/`a1` and moves past the instruction, which then counts as
    /// retired.
    pub fn complete_supervisor_call(&mut self, a0: u64, a1: u64) {
        self.x[10] = a0;
        self.x[11] = a1;
        self.pc = self.pc.wrapping_add(4);
        self.instret += 1;
        self.csr.retire();
    }

    /// Fetches, decodes and executes one instruction, or takes a trap.
    ///
    /// # Errors
    /// Returns a [`Stop`] when the host asked to regain control (see
    /// [`Hart::ebreak_halts`]); the architectural state is then unchanged.
    pub fn step<B: Bus>(&mut self, bus: &mut B) -> Result<Event, Stop> {
        let pc = self.pc;
        // The privilege the instruction executes in, before MRET changes it.
        let privilege = self.privilege;

        if let Some(code) = self.pending_interrupt() {
            return Ok(Event::Trap(self.trap(INTERRUPT | code, 0, pc)));
        }

        let (raw, decoded) = match self.fetch(bus, pc) {
            Ok(fetched) => fetched,
            Err(exception) => return Ok(Event::Trap(self.take_exception(exception, pc))),
        };
        if decoded.op == Op::Ecall && privilege == Privilege::Supervisor && self.sbi_in_host {
            return Err(Stop::SupervisorCall { pc });
        }

        match self.execute(bus, pc, raw, decoded) {
            Ok(effect) => {
                if let Some((rd, value)) = effect.rd {
                    self.x[usize::from(rd)] = value;
                }
                if let Some((fd, value)) = effect.fd {
                    self.f[usize::from(fd)] = value;
                    self.csr.set_fp_dirty();
                }
                if effect.fflags != 0 {
                    self.csr.fflags |= effect.fflags;
                    self.csr.set_fp_dirty();
                }
                self.pc = effect.next_pc;
                self.instret += 1;
                self.csr.retire();
                Ok(Event::Retired(Retired {
                    privilege,
                    pc,
                    raw,
                    len: decoded.len,
                    rd: effect.rd,
                    fd: effect.fd,
                }))
            }
            Err(Exception::Breakpoint) if self.ebreak_halts => {
                self.csr.discard_step();
                Err(Stop::Breakpoint { pc })
            }
            Err(exception) => {
                self.csr.discard_step();
                Ok(Event::Trap(self.take_exception(exception, pc)))
            }
        }
    }

    /// The highest-priority interrupt that is pending, enabled, and allowed
    /// to preempt the current privilege level. Interrupts for M-mode come
    /// before those delegated to S-mode.
    fn pending_interrupt(&self) -> Option<u64> {
        let pending = self.csr.mip() & self.csr.mie;
        if pending == 0 {
            return None;
        }
        let status = self.csr.mstatus;
        let machine_enabled = self.privilege != Privilege::Machine || status & mstatus::MIE != 0;
        let supervisor_enabled = match self.privilege {
            Privilege::User => true,
            Privilege::Supervisor => status & mstatus::SIE != 0,
            Privilege::Machine => false,
        };
        let machine = if machine_enabled {
            pending & !self.csr.mideleg
        } else {
            0
        };
        let supervisor = if supervisor_enabled {
            pending & self.csr.mideleg
        } else {
            0
        };
        [machine, supervisor].into_iter().find_map(|ready| {
            INTERRUPT_PRIORITY
                .into_iter()
                .find(|&code| ready & (1 << code) != 0)
        })
    }

    /// Fetches and decodes the instruction at virtual address `pc`.
    ///
    /// The decode cache is keyed by physical address. An instruction that
    /// straddles a page boundary is never cached, because its two halves can
    /// be remapped independently.
    fn fetch<B: Bus>(&mut self, bus: &mut B, pc: u64) -> Result<(u32, Decoded), Exception> {
        let paddr = self.translate(bus, pc, Access::Fetch)?;
        if let Some(hit) = self.cache.get(paddr) {
            return Ok(hit);
        }

        let half = |bus: &mut B, paddr: u64, vaddr: u64| {
            bus.load(paddr, Size::Half)
                .map(|v| v as u16)
                .map_err(|_| Exception::InstructionAccessFault { addr: vaddr })
        };
        let low = half(bus, paddr, pc)?;
        let mut crosses_page = false;
        let raw = if is_32bit(low) {
            let next = pc.wrapping_add(2);
            crosses_page = next.is_multiple_of(PAGE_SIZE);
            let next_paddr = if crosses_page {
                self.translate(bus, next, Access::Fetch)?
            } else {
                paddr + 2
            };
            u32::from(low) | u32::from(half(bus, next_paddr, next)?) << 16
        } else {
            u32::from(low)
        };

        let decoded = decode(raw);
        if !crosses_page {
            self.cache.insert(paddr, raw, decoded);
        }
        Ok((raw, decoded))
    }

    /// Translates a virtual address for `access`, consulting the TLB first.
    fn translate<B: Bus>(
        &mut self,
        bus: &mut B,
        vaddr: u64,
        access: Access,
    ) -> Result<u64, Exception> {
        let status = self.csr.mstatus;
        // MPRV makes M-mode loads and stores use the privilege in MPP.
        let privilege = if access != Access::Fetch
            && self.privilege == Privilege::Machine
            && status & mstatus::MPRV != 0
        {
            self.csr.mpp()
        } else {
            self.privilege
        };
        if privilege == Privilege::Machine || self.csr.satp >> 60 != SATP_MODE_SV39 {
            return Ok(vaddr);
        }
        let ctx = Context {
            satp: self.csr.satp,
            user: privilege == Privilege::User,
            sum: status & mstatus::SUM != 0,
            mxr: status & mstatus::MXR != 0,
        };
        if let Some(paddr) = self.tlb.get(vaddr, access, &ctx) {
            return Ok(paddr);
        }
        let translation = mmu::walk(bus, &ctx, vaddr, access)?;
        self.tlb.insert(vaddr, translation, access);
        Ok(translation.paddr)
    }

    /// Translates every page an access of `len` bytes at `vaddr` touches.
    /// Returns the physical address of the first byte and, if the access
    /// crosses into the next page, that page's physical address.
    fn translate_span<B: Bus>(
        &mut self,
        bus: &mut B,
        vaddr: u64,
        len: u64,
        access: Access,
    ) -> Result<(u64, Option<u64>), Exception> {
        let first = self.translate(bus, vaddr, access)?;
        if vaddr % PAGE_SIZE + len <= PAGE_SIZE {
            return Ok((first, None));
        }
        let next_page = (vaddr | (PAGE_SIZE - 1)).wrapping_add(1);
        Ok((first, Some(self.translate(bus, next_page, access)?)))
    }

    /// Loads `size` bytes from virtual address `vaddr`. `access` is `Load`,
    /// or `Store` for the read half of an AMO.
    fn load<B: Bus>(
        &mut self,
        bus: &mut B,
        vaddr: u64,
        size: Size,
        access: Access,
    ) -> Result<u64, Exception> {
        let len = size.bytes() as u64;
        let fault = |_| access.access_fault(vaddr);
        match self.translate_span(bus, vaddr, len, access)? {
            (paddr, None) => bus.load(paddr, size).map_err(fault),
            (first, Some(second)) => {
                // A misaligned access split across two pages, byte by byte.
                let split = PAGE_SIZE - vaddr % PAGE_SIZE;
                let mut value = 0;
                for i in 0..len {
                    let paddr = if i < split {
                        first + i
                    } else {
                        second + (i - split)
                    };
                    value |= bus.load(paddr, Size::Byte).map_err(fault)? << (8 * i);
                }
                Ok(value)
            }
        }
    }

    /// Stores the low `size` bytes of `value` at virtual address `vaddr`.
    /// Both pages of a page-crossing store are translated before any byte is
    /// written, so a page fault leaves memory unchanged. An access fault
    /// part-way through (the second page maps to unmapped physical memory)
    /// can leave the earlier bytes written, which the specification allows.
    /// Such a store to a device register would reach it one byte at a time.
    fn store<B: Bus>(
        &mut self,
        bus: &mut B,
        vaddr: u64,
        size: Size,
        value: u64,
    ) -> Result<(), Exception> {
        let len = size.bytes() as u64;
        let fault = |_| Exception::StoreAccessFault { addr: vaddr };
        match self.translate_span(bus, vaddr, len, Access::Store)? {
            (paddr, None) => {
                bus.store(paddr, size, value).map_err(fault)?;
                self.cache.invalidate(paddr, size.bytes());
            }
            (first, Some(second)) => {
                let split = PAGE_SIZE - vaddr % PAGE_SIZE;
                for i in 0..len {
                    let paddr = if i < split {
                        first + i
                    } else {
                        second + (i - split)
                    };
                    bus.store(paddr, Size::Byte, value >> (8 * i))
                        .map_err(fault)?;
                    self.cache.invalidate(paddr, 1);
                }
            }
        }
        Ok(())
    }

    fn take_exception(&mut self, exception: Exception, pc: u64) -> Trap {
        self.trap(exception.cause(self.privilege), exception.tval(pc), pc)
    }

    /// Enters a trap handler: S-mode if the cause is delegated and the hart
    /// is not in M-mode, otherwise M-mode.
    fn trap(&mut self, cause: u64, tval: u64, pc: u64) -> Trap {
        let from = self.privilege;
        let interrupt = cause & INTERRUPT != 0;
        let code = cause & !INTERRUPT;
        let delegation = if interrupt {
            self.csr.mideleg
        } else {
            self.csr.medeleg
        };
        let to_supervisor = from != Privilege::Machine && delegation & (1 << code) != 0;

        let csr = &mut self.csr;
        let base = if to_supervisor {
            csr.sepc = pc;
            csr.scause = cause;
            csr.stval = tval;
            let sie = csr.mstatus & mstatus::SIE != 0;
            csr.mstatus &= !(mstatus::SIE | mstatus::SPIE | mstatus::SPP);
            if sie {
                csr.mstatus |= mstatus::SPIE;
            }
            if from == Privilege::Supervisor {
                csr.mstatus |= mstatus::SPP;
            }
            self.privilege = Privilege::Supervisor;
            csr.stvec
        } else {
            csr.mepc = pc;
            csr.mcause = cause;
            csr.mtval = tval;
            let mie = csr.mstatus & mstatus::MIE != 0;
            csr.mstatus &= !(mstatus::MIE | mstatus::MPIE | mstatus::MPP);
            csr.mstatus |= (from as u64) << mstatus::MPP_SHIFT;
            if mie {
                csr.mstatus |= mstatus::MPIE;
            }
            self.privilege = Privilege::Machine;
            csr.mtvec
        };

        // Vectored mode sends interrupts to base + 4 * cause; exceptions
        // always go to the base.
        let vectored = interrupt && base & 0b11 == 1;
        self.pc = (base & !0b11) + if vectored { 4 * code } else { 0 };
        self.reservation = None;
        Trap {
            privilege: from,
            target: self.privilege,
            pc,
            cause,
            tval,
        }
    }

    fn reg(&self, r: u8) -> u64 {
        self.x[usize::from(r)]
    }

    #[allow(clippy::too_many_lines)] // one arm per instruction class reads best as a single match
    fn execute<B: Bus>(
        &mut self,
        bus: &mut B,
        pc: u64,
        raw: u32,
        decoded: Decoded,
    ) -> Result<Effect, Exception> {
        let next = pc.wrapping_add(u64::from(decoded.len));
        let advance = Effect {
            rd: None,
            fd: None,
            fflags: 0,
            next_pc: next,
        };
        let write = |rd: u8, value: u64| Effect {
            rd: (rd != 0).then_some((rd, value)),
            ..advance
        };
        let illegal = Exception::IllegalInstruction { raw };
        let privilege = self.privilege;
        let status = self.csr.mstatus;

        Ok(match decoded.op {
            Op::Lui { rd, imm } => write(rd, imm as u64),
            Op::Auipc { rd, imm } => write(rd, pc.wrapping_add(imm as u64)),
            Op::Jal { rd, offset } => Effect {
                next_pc: pc.wrapping_add(offset as u64),
                ..write(rd, next)
            },
            Op::Jalr { rd, rs1, offset } => {
                let target = self.reg(rs1).wrapping_add(offset as u64) & !1;
                Effect {
                    next_pc: target,
                    ..write(rd, next)
                }
            }
            Op::Branch {
                op,
                rs1,
                rs2,
                offset,
            } => {
                let (a, b) = (self.reg(rs1), self.reg(rs2));
                let taken = match op {
                    BranchOp::Eq => a == b,
                    BranchOp::Ne => a != b,
                    BranchOp::Lt => (a as i64) < (b as i64),
                    BranchOp::Ge => (a as i64) >= (b as i64),
                    BranchOp::Ltu => a < b,
                    BranchOp::Geu => a >= b,
                };
                Effect {
                    next_pc: if taken {
                        pc.wrapping_add(offset as u64)
                    } else {
                        next
                    },
                    ..advance
                }
            }
            Op::Load {
                op: LoadOp { size, signed },
                rd,
                rs1,
                offset,
            } => {
                let addr = self.reg(rs1).wrapping_add(offset as u64);
                let value = self.load(bus, addr, size, Access::Load)?;
                write(
                    rd,
                    if signed {
                        sign_extend(value, size)
                    } else {
                        value
                    },
                )
            }
            Op::Store {
                size,
                rs1,
                rs2,
                offset,
            } => {
                let addr = self.reg(rs1).wrapping_add(offset as u64);
                self.store(bus, addr, size, self.reg(rs2))?;
                advance
            }
            Op::OpImm { op, rd, rs1, imm } => write(rd, alu(op, self.reg(rs1), imm as u64)),
            Op::OpImm32 { op, rd, rs1, imm } => write(rd, alu32(op, self.reg(rs1), imm as u64)),
            Op::Op { op, rd, rs1, rs2 } => write(rd, alu(op, self.reg(rs1), self.reg(rs2))),
            Op::Op32 { op, rd, rs1, rs2 } => write(rd, alu32(op, self.reg(rs1), self.reg(rs2))),
            Op::Amo {
                op,
                size,
                rd,
                rs1,
                rs2,
            } => write(rd, self.amo(bus, op, size, self.reg(rs1), self.reg(rs2))?),
            Op::Csr { op, rd, src, csr } => {
                let (operand, writes) = match src {
                    CsrSrc::Reg(r) => (self.reg(r), op == CsrOp::Write || r != 0),
                    CsrSrc::Imm(imm) => (u64::from(imm), op == CsrOp::Write || imm != 0),
                };
                // CSRRW/CSRRWI with rd = x0 must not read the CSR, so a
                // read side effect or read-only access check cannot fire.
                let reads = !(op == CsrOp::Write && rd == 0);
                self.csr
                    .check_access(csr, privilege)
                    .map_err(|IllegalCsr| illegal)?;
                if writes && is_read_only(csr) {
                    return Err(illegal);
                }
                let old = if reads {
                    self.csr
                        .read(csr, privilege)
                        .map_err(|IllegalCsr| illegal)?
                } else {
                    0
                };
                if writes {
                    let new = match op {
                        CsrOp::Write => operand,
                        CsrOp::Set => old | operand,
                        CsrOp::Clear => old & !operand,
                    };
                    if self.csr.write(csr, new) {
                        self.tlb.flush();
                    }
                }
                write(rd, old)
            }
            Op::Fence => advance,
            Op::FenceI => {
                self.cache.flush();
                advance
            }
            Op::SfenceVma { .. } => {
                if privilege == Privilege::User
                    || (privilege == Privilege::Supervisor && status & mstatus::TVM != 0)
                {
                    return Err(illegal);
                }
                // The TLB is flushed whole; the operands only narrow what the
                // guest needs flushed. The decode cache is physically keyed.
                self.tlb.flush();
                advance
            }
            Op::Ecall => return Err(Exception::EnvironmentCall),
            Op::Ebreak => return Err(Exception::Breakpoint),
            Op::Mret => {
                if privilege != Privilege::Machine {
                    return Err(illegal);
                }
                let target = self.csr.mpp();
                let s = &mut self.csr.mstatus;
                let mpie = *s & mstatus::MPIE != 0;
                *s &= !(mstatus::MIE | mstatus::MPP);
                *s |= mstatus::MPIE;
                if mpie {
                    *s |= mstatus::MIE;
                }
                if target != Privilege::Machine {
                    *s &= !mstatus::MPRV;
                }
                self.return_to(target);
                Effect {
                    next_pc: self.csr.mepc,
                    ..advance
                }
            }
            Op::Sret => {
                let allowed = privilege == Privilege::Machine
                    || (privilege == Privilege::Supervisor && status & mstatus::TSR == 0);
                if !allowed {
                    return Err(illegal);
                }
                let target = self.csr.spp();
                let s = &mut self.csr.mstatus;
                let spie = *s & mstatus::SPIE != 0;
                *s &= !(mstatus::SIE | mstatus::SPP | mstatus::MPRV);
                *s |= mstatus::SPIE;
                if spie {
                    *s |= mstatus::SIE;
                }
                self.return_to(target);
                Effect {
                    next_pc: self.csr.sepc,
                    ..advance
                }
            }
            // WFI retires at once and tells the host the hart is idle, so it
            // can skip ahead to the next interrupt. U-mode may never wait,
            // and S-mode may not while TW is set.
            Op::Wfi => {
                if privilege == Privilege::User
                    || (privilege == Privilege::Supervisor && status & mstatus::TW != 0)
                {
                    return Err(illegal);
                }
                self.waiting = true;
                advance
            }
            Op::FpLoad {
                double,
                rd,
                rs1,
                offset,
            } => {
                if !self.csr.fp_enabled() {
                    return Err(illegal);
                }
                let addr = self.reg(rs1).wrapping_add(offset as u64);
                let size = if double { Size::Double } else { Size::Word };
                let value = self.load(bus, addr, size, Access::Load)?;
                Effect {
                    fd: Some((rd, if double { value } else { nan_box(value) })),
                    ..advance
                }
            }
            Op::FpStore {
                double,
                rs1,
                rs2,
                offset,
            } => {
                if !self.csr.fp_enabled() {
                    return Err(illegal);
                }
                // The raw register bits: FSW stores the low half whether or
                // not the value is properly boxed.
                let addr = self.reg(rs1).wrapping_add(offset as u64);
                let size = if double { Size::Double } else { Size::Word };
                self.store(bus, addr, size, self.f[usize::from(rs2)])?;
                advance
            }
            Op::Fp {
                op,
                double,
                rd,
                rs1,
                rs2,
                rs3,
                rm,
            } => {
                if !self.csr.fp_enabled() {
                    return Err(illegal);
                }
                let rm = if op.rounds() {
                    let rm = if rm == 7 { self.csr.frm } else { rm };
                    Rounding::from_bits(rm).ok_or(illegal)?
                } else {
                    Rounding::NearestEven // unused
                };
                let operands = FpOperands {
                    f1: self.f[usize::from(rs1)],
                    f2: self.f[usize::from(rs2)],
                    f3: self.f[usize::from(rs3)],
                    x1: self.reg(rs1),
                };
                let (result, fflags) = if double {
                    fp_execute::<Double>(op, operands, rm)
                } else {
                    fp_execute::<Single>(op, operands, rm)
                };
                let mut effect = Effect { fflags, ..advance };
                match result {
                    FpResult::Int(value) => effect.rd = (rd != 0).then_some((rd, value)),
                    FpResult::Float(value) => effect.fd = Some((rd, value)),
                }
                effect
            }
            Op::Illegal => return Err(illegal),
        })
    }

    /// Switches privilege on `MRET`/`SRET`. TLB entries re-check privilege
    /// on every hit, so nothing needs flushing.
    fn return_to(&mut self, target: Privilege) {
        self.privilege = target;
        self.reservation = None;
    }

    /// `LR`, `SC` and the AMOs. Returns the value for `rd`.
    fn amo<B: Bus>(
        &mut self,
        bus: &mut B,
        op: AmoOp,
        size: Size,
        addr: u64,
        src: u64,
    ) -> Result<u64, Exception> {
        if !addr.is_multiple_of(size.bytes() as u64) {
            return Err(if op == AmoOp::Lr {
                Exception::LoadAddressMisaligned { addr }
            } else {
                Exception::StoreAddressMisaligned { addr }
            });
        }
        let word = size == Size::Word;

        match op {
            AmoOp::Lr => {
                let paddr = self.translate(bus, addr, Access::Load)?;
                let value = bus
                    .load(paddr, size)
                    .map_err(|_| Exception::LoadAccessFault { addr })?;
                self.reservation = Some(paddr);
                Ok(sign_extend(value, size))
            }
            AmoOp::Sc => {
                let paddr = self.translate(bus, addr, Access::Store)?;
                let reserved = self.reservation.take() == Some(paddr);
                if reserved {
                    self.store(bus, addr, size, src)?;
                }
                Ok(u64::from(!reserved))
            }
            _ => {
                // AMOs report every fault as a store/AMO fault.
                let old = sign_extend(self.load(bus, addr, size, Access::Store)?, size);
                let src = if word {
                    sign_extend(src, Size::Word)
                } else {
                    src
                };
                let unsigned = |v: u64| if word { u64::from(v as u32) } else { v };
                let new = match op {
                    AmoOp::Swap => src,
                    AmoOp::Add => old.wrapping_add(src),
                    AmoOp::Xor => old ^ src,
                    AmoOp::And => old & src,
                    AmoOp::Or => old | src,
                    AmoOp::Min => (old as i64).min(src as i64) as u64,
                    AmoOp::Max => (old as i64).max(src as i64) as u64,
                    AmoOp::Minu => {
                        if unsigned(old) <= unsigned(src) {
                            old
                        } else {
                            src
                        }
                    }
                    AmoOp::Maxu => {
                        if unsigned(old) >= unsigned(src) {
                            old
                        } else {
                            src
                        }
                    }
                    AmoOp::Lr | AmoOp::Sc => unreachable!("handled above"),
                };
                self.store(bus, addr, size, new)?;
                Ok(old)
            }
        }
    }
}

/// The register values a floating-point operation may read.
#[derive(Clone, Copy)]
struct FpOperands {
    /// `f[rs1]`, `f[rs2]` and `f[rs3]`, raw (still NaN-boxed).
    f1: u64,
    f2: u64,
    f3: u64,
    /// `x[rs1]`, for moves and conversions from integers.
    x1: u64,
}

/// Where a floating-point result goes.
enum FpResult {
    /// To `x[rd]`.
    Int(u64),
    /// To `f[rd]`, already NaN-boxed.
    Float(u64),
}

/// The format a value in an `f` register is read and written in.
trait RegisterFormat: Format {
    /// The other format, the source of a `Convert`.
    type Other: RegisterFormat;
    fn read(reg: u64) -> u64;
    fn write(value: u64) -> u64;
}

impl RegisterFormat for Single {
    type Other = Double;
    fn read(reg: u64) -> u64 {
        unbox(reg)
    }
    fn write(value: u64) -> u64 {
        nan_box(value)
    }
}

impl RegisterFormat for Double {
    type Other = Single;
    fn read(reg: u64) -> u64 {
        reg
    }
    fn write(value: u64) -> u64 {
        value
    }
}

/// Executes a floating-point operation in format `F`, returning the
/// result and the exception flags it raised.
fn fp_execute<F: RegisterFormat>(op: FpOp, v: FpOperands, rm: Rounding) -> (FpResult, u8) {
    let (a, b, c) = (F::read(v.f1), F::read(v.f2), F::read(v.f3));
    let float = |(value, flags): (u64, u8)| (FpResult::Float(F::write(value)), flags);
    let boolean = |(value, flags): (bool, u8)| (FpResult::Int(u64::from(value)), flags);
    match op {
        FpOp::MulAdd => float(fpu::mul_add::<F>(a, b, c, false, false, rm)),
        FpOp::MulSub => float(fpu::mul_add::<F>(a, b, c, false, true, rm)),
        FpOp::NegMulSub => float(fpu::mul_add::<F>(a, b, c, true, false, rm)),
        FpOp::NegMulAdd => float(fpu::mul_add::<F>(a, b, c, true, true, rm)),
        FpOp::Add => float(fpu::add::<F>(a, b, rm)),
        FpOp::Sub => float(fpu::sub::<F>(a, b, rm)),
        FpOp::Mul => float(fpu::mul::<F>(a, b, rm)),
        FpOp::Div => float(fpu::div::<F>(a, b, rm)),
        FpOp::Sqrt => float(fpu::sqrt::<F>(a, rm)),
        FpOp::SignInject(kind) => float((fpu::sign_inject::<F>(a, b, kind), 0)),
        FpOp::Min => float(fpu::min_max::<F>(a, b, false)),
        FpOp::Max => float(fpu::min_max::<F>(a, b, true)),
        FpOp::Convert => float(fpu::convert::<F::Other, F>(F::Other::read(v.f1), rm)),
        FpOp::ToInt(int) => {
            let (value, flags) = fpu::to_int::<F>(a, int, rm);
            (FpResult::Int(value), flags)
        }
        FpOp::FromInt(int) => float(fpu::from_int::<F>(v.x1, int, rm)),
        FpOp::Eq => boolean(fpu::eq::<F>(a, b)),
        FpOp::Lt => boolean(fpu::lt::<F>(a, b)),
        FpOp::Le => boolean(fpu::le::<F>(a, b)),
        FpOp::Class => (FpResult::Int(fpu::classify::<F>(a)), 0),
        // FMV.X.W moves the low 32 bits as they are, boxed or not.
        FpOp::MoveToInt => {
            let raw = if F::BITS == 32 {
                i64::from(v.f1 as i32) as u64
            } else {
                v.f1
            };
            (FpResult::Int(raw), 0)
        }
        FpOp::MoveFromInt => (FpResult::Float(F::write(v.x1)), 0),
    }
}

fn sign_extend(value: u64, size: Size) -> u64 {
    match size {
        Size::Byte => value as u8 as i8 as u64,
        Size::Half => value as u16 as i16 as u64,
        Size::Word => value as u32 as i32 as u64,
        Size::Double => value,
    }
}

/// A 64-bit ALU operation. Shifts use the low 6 bits of `b`.
#[allow(clippy::match_same_arms)] // one arm per row of the spec's table
fn alu(op: AluOp, a: u64, b: u64) -> u64 {
    match op {
        AluOp::Add => a.wrapping_add(b),
        AluOp::Sub => a.wrapping_sub(b),
        AluOp::Sll => a << (b & 63),
        AluOp::Slt => u64::from((a as i64) < (b as i64)),
        AluOp::Sltu => u64::from(a < b),
        AluOp::Xor => a ^ b,
        AluOp::Srl => a >> (b & 63),
        AluOp::Sra => ((a as i64) >> (b & 63)) as u64,
        AluOp::Or => a | b,
        AluOp::And => a & b,
        AluOp::Mul => a.wrapping_mul(b),
        AluOp::Mulh => ((i128::from(a as i64) * i128::from(b as i64)) >> 64) as u64,
        AluOp::Mulhsu => ((i128::from(a as i64) * i128::from(b)) >> 64) as u64,
        AluOp::Mulhu => ((u128::from(a) * u128::from(b)) >> 64) as u64,
        // Division by zero and signed overflow do not trap; see the M spec.
        AluOp::Div if b == 0 => u64::MAX,
        AluOp::Div => (a as i64).wrapping_div(b as i64) as u64,
        AluOp::Divu if b == 0 => u64::MAX,
        AluOp::Divu => a / b,
        AluOp::Rem if b == 0 => a,
        AluOp::Rem => (a as i64).wrapping_rem(b as i64) as u64,
        AluOp::Remu if b == 0 => a,
        AluOp::Remu => a % b,
    }
}

/// A 32-bit (`*W`) ALU operation, sign-extended to 64 bits. Shifts use the
/// low 5 bits of `b`.
#[allow(clippy::match_same_arms)] // one arm per row of the spec's table
fn alu32(op: AluOp, a: u64, b: u64) -> u64 {
    let (a, b) = (a as u32, b as u32);
    let result = match op {
        AluOp::Add => a.wrapping_add(b),
        AluOp::Sub => a.wrapping_sub(b),
        AluOp::Sll => a << (b & 31),
        AluOp::Srl => a >> (b & 31),
        AluOp::Sra => ((a as i32) >> (b & 31)) as u32,
        AluOp::Mul => a.wrapping_mul(b),
        AluOp::Div if b == 0 => u32::MAX,
        AluOp::Div => (a as i32).wrapping_div(b as i32) as u32,
        AluOp::Divu if b == 0 => u32::MAX,
        AluOp::Divu => a / b,
        AluOp::Rem if b == 0 => a,
        AluOp::Rem => (a as i32).wrapping_rem(b as i32) as u32,
        AluOp::Remu if b == 0 => a,
        AluOp::Remu => a % b,
        AluOp::Slt
        | AluOp::Sltu
        | AluOp::Xor
        | AluOp::Or
        | AluOp::And
        | AluOp::Mulh
        | AluOp::Mulhsu
        | AluOp::Mulhu => {
            unreachable!("the decoder never produces {op:?} as a word operation")
        }
    };
    result as i32 as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BusFault;
    use alloc::vec::Vec;

    /// Flat little-endian memory at address 0 for unit tests.
    struct Flat(Vec<u8>);

    impl Flat {
        fn with_program(words: &[u32]) -> Self {
            let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            bytes.resize(256, 0);
            Self(bytes)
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

        fn store(&mut self, addr: u64, size: Size, value: u64) -> Result<(), BusFault> {
            let start = usize::try_from(addr).map_err(|_| BusFault { addr })?;
            let bytes = self
                .0
                .get_mut(start..start + size.bytes())
                .ok_or(BusFault { addr })?;
            bytes.copy_from_slice(&value.to_le_bytes()[..size.bytes()]);
            Ok(())
        }
    }

    fn retired(event: Event) -> Retired {
        match event {
            Event::Retired(r) => r,
            Event::Trap(t) => panic!("unexpected trap {t}"),
        }
    }

    #[test]
    fn lui_then_addi_builds_a_constant() {
        // lui a0, 0x12345; addi a0, a0, 0x678
        let mut bus = Flat::with_program(&[0x1234_5537, 0x6785_0513]);
        let mut hart = Hart::new(0);
        assert_eq!(
            retired(hart.step(&mut bus).unwrap()).rd,
            Some((10, 0x1234_5000))
        );
        assert_eq!(
            retired(hart.step(&mut bus).unwrap()).rd,
            Some((10, 0x1234_5678))
        );
        assert_eq!(hart.instret, 2);
        assert_eq!(hart.csr.minstret, 2);
    }

    // fadd.s f1, f2, f3 with rm = RNE, dynamic, and the reserved 5.
    const FADD_S: u32 = 0x0031_00d3;
    const FADD_S_DYN: u32 = 0x0031_70d3;
    const FADD_S_RM5: u32 = 0x0031_50d3;
    const ONE_S: u64 = 0x3f80_0000;

    fn fp_hart() -> Hart {
        let mut hart = Hart::new(0);
        hart.csr.mstatus |= 1 << 13; // FS = Initial
        hart
    }

    fn trap_cause(event: Event) -> u64 {
        match event {
            Event::Trap(t) => t.cause,
            Event::Retired(r) => panic!("expected a trap, retired {r}"),
        }
    }

    #[test]
    fn fp_instructions_and_csrs_are_illegal_while_fs_is_off() {
        let mut hart = Hart::new(0);
        assert_eq!(
            trap_cause(hart.step(&mut Flat::with_program(&[FADD_S])).unwrap()),
            2
        );
        // csrr a0, fflags
        let mut hart = Hart::new(0);
        assert_eq!(
            trap_cause(hart.step(&mut Flat::with_program(&[0x0010_2573])).unwrap()),
            2
        );
        // flw f1, 64(x0)
        let mut hart = Hart::new(0);
        assert_eq!(
            trap_cause(hart.step(&mut Flat::with_program(&[0x0400_2087])).unwrap()),
            2
        );
    }

    #[test]
    fn fp_writes_mark_fs_dirty_and_set_sd() {
        let mut hart = fp_hart();
        hart.f[2] = nan_box(ONE_S);
        hart.f[3] = nan_box(ONE_S);
        let r = retired(hart.step(&mut Flat::with_program(&[FADD_S])).unwrap());
        assert_eq!(r.fd, Some((1, nan_box(0x4000_0000))));
        assert_eq!(hart.csr.mstatus & mstatus::FS, mstatus::FS_DIRTY);
        let read = |csr| hart.csr.read(csr, Privilege::Machine).unwrap();
        assert_ne!(read(crate::csr::addr::MSTATUS) & mstatus::SD, 0);
        assert_ne!(read(crate::csr::addr::SSTATUS) & mstatus::SD, 0);
        assert_eq!(hart.csr.fflags, 0);
    }

    #[test]
    fn an_improperly_boxed_single_reads_as_the_canonical_nan() {
        let mut hart = fp_hart();
        hart.f[2] = ONE_S; // upper half not all ones
        hart.f[3] = nan_box(ONE_S);
        let r = retired(hart.step(&mut Flat::with_program(&[FADD_S])).unwrap());
        assert_eq!(r.fd, Some((1, nan_box(Single::CANONICAL_NAN))));
        assert_eq!(hart.csr.fflags, 0, "a quiet NaN raises nothing");
    }

    #[test]
    fn fmv_x_w_moves_raw_bits_and_flw_boxes() {
        // fmv.x.w a0, f1: the low half, sign-extended, boxed or not.
        let mut hart = fp_hart();
        hart.f[1] = 0x1234_5678_8000_0001;
        let r = retired(hart.step(&mut Flat::with_program(&[0xe000_8553])).unwrap());
        assert_eq!(r.rd, Some((10, 0xffff_ffff_8000_0001)));
        // flw f1, 64(x0)
        let mut bus = Flat::with_program(&[0x0400_2087]);
        bus.store(64, Size::Word, ONE_S).unwrap();
        let mut hart = fp_hart();
        let r = retired(hart.step(&mut bus).unwrap());
        assert_eq!(r.fd, Some((1, nan_box(ONE_S))));
    }

    #[test]
    fn reserved_rounding_modes_are_illegal_and_flags_accrue() {
        let mut hart = fp_hart();
        assert_eq!(
            trap_cause(hart.step(&mut Flat::with_program(&[FADD_S_RM5])).unwrap()),
            2
        );

        let mut hart = fp_hart();
        hart.csr.frm = 5;
        assert_eq!(
            trap_cause(hart.step(&mut Flat::with_program(&[FADD_S_DYN])).unwrap()),
            2
        );

        // 1 + 2^-30 is inexact in single precision; rounding up (frm = RUP)
        // gives the next value above 1.
        let mut hart = fp_hart();
        hart.csr.frm = 3;
        hart.f[2] = nan_box(ONE_S);
        hart.f[3] = nan_box(0x3080_0000); // 2^-30
        let r = retired(hart.step(&mut Flat::with_program(&[FADD_S_DYN])).unwrap());
        assert_eq!(r.fd, Some((1, nan_box(ONE_S + 1))));
        assert_eq!(hart.csr.fflags, fpu::flags::NX);
        assert_eq!(
            hart.csr
                .read(crate::csr::addr::FCSR, Privilege::User)
                .unwrap(),
            3 << 5 | 1
        );
    }

    #[test]
    fn x0_is_hardwired_to_zero() {
        // addi x0, x0, 5
        let mut bus = Flat::with_program(&[0x0050_0013]);
        let mut hart = Hart::new(0);
        assert_eq!(retired(hart.step(&mut bus).unwrap()).rd, None);
        assert_eq!(hart.x[0], 0);
    }

    #[test]
    fn division_edge_cases() {
        assert_eq!(alu(AluOp::Div, 7, 0), u64::MAX);
        assert_eq!(alu(AluOp::Rem, 7, 0), 7);
        assert_eq!(alu(AluOp::Div, i64::MIN as u64, u64::MAX), i64::MIN as u64);
        assert_eq!(alu(AluOp::Rem, i64::MIN as u64, u64::MAX), 0);
        assert_eq!(alu32(AluOp::Divu, 0, 0), u64::MAX);
        assert_eq!(
            alu32(AluOp::Div, 0x8000_0000, u64::MAX),
            0xffff_ffff_8000_0000
        );
        assert_eq!(alu(AluOp::Mulhsu, u64::MAX, u64::MAX), u64::MAX); // -1 * (2^64 - 1)
        assert_eq!(alu(AluOp::Mulhu, u64::MAX, u64::MAX), u64::MAX - 1);
    }

    #[test]
    fn illegal_instruction_traps_to_mtvec() {
        // csrw mtvec, x0 is fine; 0xffffffff is not an instruction.
        let mut bus = Flat::with_program(&[0xffff_ffff]);
        let mut hart = Hart::new(0);
        hart.csr.mtvec = 0x40;
        hart.privilege = Privilege::User;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a trap")
        };
        assert_eq!(trap.cause, 2);
        assert_eq!(trap.tval, 0xffff_ffff);
        assert_eq!(hart.pc, 0x40);
        assert_eq!(hart.privilege, Privilege::Machine);
        assert_eq!(hart.csr.mepc, 0);
        assert_eq!(hart.csr.mpp(), Privilege::User);
        assert_eq!(hart.instret, 0);
    }

    #[test]
    fn ecall_and_mret_round_trip() {
        // 0x00: ecall (from U)   0x40: mret
        let mut words = [0u32; 17];
        words[0] = 0x0000_0073;
        words[16] = 0x3020_0073;
        let mut bus = Flat::with_program(&words);
        let mut hart = Hart::new(0);
        hart.privilege = Privilege::User;
        hart.csr.mtvec = 0x40;

        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a trap")
        };
        assert_eq!(trap.cause, 8);
        assert_eq!(trap.privilege, Privilege::User);
        hart.csr.mepc += 4;
        // MRET executes in M-mode, so the trace must say so even though it
        // returns to U-mode.
        let mret = retired(hart.step(&mut bus).unwrap());
        assert_eq!(mret.privilege, Privilege::Machine);
        assert_eq!((hart.pc, hart.privilege), (4, Privilege::User));
    }

    #[test]
    fn state_round_trips_and_a_restored_hart_carries_on_identically() {
        // addi a0, a0, 1 ; sw a0, 64(x0) ; lr.d a1, (x0) ; jal x0, -12
        let words = [0x0015_0513, 0x04a0_2023, 0x1000_35af, 0xff5f_f06f];
        let mut bus = Flat::with_program(&words);
        let mut hart = Hart::new(0);
        hart.privilege = Privilege::Supervisor;
        hart.f[3] = 0x4000_0000_0000_0000;
        for _ in 0..7 {
            hart.step(&mut bus).unwrap();
        }
        let mut w = Writer::new();
        hart.save_state(&mut w);
        let bytes = w.into_vec();

        let mut other = Hart::new(0x1234);
        other.load_state(&mut Reader::new(&bytes)).unwrap();
        let mut again = Writer::new();
        other.save_state(&mut again);
        assert_eq!(again.as_bytes(), &bytes[..], "save, load, save is stable");
        assert_eq!(other.reservation, hart.reservation);

        let mut bus2 = Flat::with_program(&words);
        bus2.0.clone_from(&bus.0);
        for _ in 0..9 {
            hart.step(&mut bus).unwrap();
            other.step(&mut bus2).unwrap();
        }
        assert_eq!(
            (hart.pc, hart.x, hart.instret),
            (other.pc, other.x, other.instret)
        );
    }

    #[test]
    fn a_bad_hart_state_changes_nothing() {
        let mut hart = Hart::new(0);
        hart.x[5] = 77;
        let mut w = Writer::new();
        hart.save_state(&mut w);
        let mut bytes = w.into_vec();
        // The privilege byte follows 64 registers and pc.
        bytes[64 * 8 + 8] = 2;
        let mut victim = Hart::new(0x40);
        assert!(victim.load_state(&mut Reader::new(&bytes)).is_err());
        assert_eq!((victim.pc, victim.x[5]), (0x40, 0));
        assert!(victim.load_state(&mut Reader::new(&bytes[..100])).is_err());
    }

    #[test]
    fn csrrw_to_x0_writes_without_reading() {
        // csrrw x0, mscratch, a0; csrrw x0, mnstatus, a0
        let mut bus = Flat::with_program(&[0x3405_1073, 0x7445_1073]);
        let mut hart = Hart::new(0);
        hart.x[10] = 0x1234;
        assert_eq!(retired(hart.step(&mut bus).unwrap()).rd, None);
        assert_eq!(hart.csr.mscratch, 0x1234);
        // A CSR that does not exist is still illegal, even with no read.
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a trap")
        };
        assert_eq!(trap.cause, 2);
    }

    #[test]
    fn self_modifying_code_sees_the_new_instruction() {
        // 0x00: sw a1, 8(x0)   0x04: nop   0x08: addi a0, x0, 1 (overwritten)
        let mut bus = Flat::with_program(&[0x00b0_2423, 0x0000_0013, 0x0010_0513]);
        let mut hart = Hart::new(0);
        // Cache the original instruction at 0x08 first.
        hart.pc = 8;
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[10], 1);
        // addi a0, x0, 2
        hart.x[11] = 0x0020_0513;
        hart.pc = 0;
        for _ in 0..3 {
            retired(hart.step(&mut bus).unwrap());
        }
        assert_eq!(hart.x[10], 2);
    }

    #[test]
    fn sc_fails_without_a_reservation() {
        // sc.w a0, a2, (a1); lr.w a3, (a1); sc.w a0, a2, (a1)
        let mut bus = Flat::with_program(&[0x18c5_a52f, 0x1005_a6af, 0x18c5_a52f]);
        let mut hart = Hart::new(0);
        hart.x[11] = 0x80;
        hart.x[12] = 42;
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[10], 1);
        retired(hart.step(&mut bus).unwrap());
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[10], 0);
        assert_eq!(bus.load(0x80, Size::Word).unwrap(), 42);
    }

    #[test]
    fn machine_timer_interrupt_uses_vectored_mtvec() {
        let mut bus = Flat::with_program(&[0x0000_0013; 32]);
        let mut hart = Hart::new(0);
        hart.csr.mtvec = 0x40 | 1; // vectored
        hart.csr.mie = 1 << irq::MTI;
        hart.csr.mip_hw = 1 << irq::MTI;
        // Masked in M-mode until MIE is set.
        retired(hart.step(&mut bus).unwrap());
        hart.csr.mstatus |= mstatus::MIE;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected an interrupt")
        };
        assert_eq!(trap.cause, INTERRUPT | irq::MTI);
        assert_eq!(hart.pc, 0x40 + 4 * irq::MTI);
        assert_eq!(hart.csr.mepc, 4);
        assert_eq!(hart.csr.mstatus & mstatus::MIE, 0);
        assert_ne!(hart.csr.mstatus & mstatus::MPIE, 0);
    }

    #[test]
    fn delegated_interrupts_go_to_s_mode_and_never_preempt_m_mode() {
        let mut bus = Flat::with_program(&[0x0000_0013; 32]);
        let mut hart = Hart::new(0);
        hart.csr.stvec = 0x80;
        hart.csr.mideleg = 1 << irq::STI;
        hart.csr.mie = 1 << irq::STI;
        hart.csr.mip_sw = 1 << irq::STI;
        hart.csr.mstatus |= mstatus::MIE | mstatus::SIE;
        // A delegated interrupt is never taken in M-mode.
        retired(hart.step(&mut bus).unwrap());
        // In U-mode it is taken regardless of SIE.
        hart.privilege = Privilege::User;
        hart.csr.mstatus &= !mstatus::SIE;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected an interrupt")
        };
        assert_eq!(
            (trap.cause, trap.target),
            (INTERRUPT | irq::STI, Privilege::Supervisor)
        );
        assert_eq!((hart.pc, hart.privilege), (0x80, Privilege::Supervisor));
        assert_eq!(hart.csr.sepc, 4);
        assert_eq!(hart.csr.spp(), Privilege::User);
    }

    #[test]
    fn machine_interrupts_outrank_supervisor_ones() {
        let mut bus = Flat::with_program(&[0x0000_0013; 32]);
        let mut hart = Hart::new(0);
        hart.privilege = Privilege::Supervisor;
        hart.csr.mideleg = 1 << irq::SEI;
        hart.csr.mie = 1 << irq::SEI | 1 << irq::MTI;
        hart.csr.mip_sw = 1 << irq::SEI;
        hart.csr.mip_hw = 1 << irq::MTI;
        hart.csr.mstatus |= mstatus::SIE;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected an interrupt")
        };
        assert_eq!(
            (trap.cause, trap.target),
            (INTERRUPT | irq::MTI, Privilege::Machine)
        );
    }

    #[test]
    fn delegated_exception_from_u_mode_and_sret() {
        // 0x00: ecall (from U)   0x80: sret
        let mut words = [0u32; 33];
        words[0] = 0x0000_0073;
        words[32] = 0x1020_0073;
        let mut bus = Flat::with_program(&words);
        let mut hart = Hart::new(0);
        hart.privilege = Privilege::User;
        hart.csr.medeleg = 1 << 8;
        hart.csr.stvec = 0x80;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a trap")
        };
        assert_eq!((trap.cause, trap.target), (8, Privilege::Supervisor));
        hart.csr.sepc += 4;
        let sret = retired(hart.step(&mut bus).unwrap());
        assert_eq!(sret.privilege, Privilege::Supervisor);
        assert_eq!((hart.pc, hart.privilege), (4, Privilege::User));
    }

    #[test]
    fn ecall_from_m_mode_is_never_delegated() {
        let mut bus = Flat::with_program(&[0x0000_0073]);
        let mut hart = Hart::new(0);
        hart.csr.medeleg = u64::MAX;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a trap")
        };
        assert_eq!((trap.cause, trap.target), (11, Privilege::Machine));
    }

    // Sv39 fixtures: a root table at 0x1000, a middle table at 0x2000 and a
    // leaf table at 0x3000 mapping virtual 0x40_0000 + n * 4 KiB to the
    // physical pages in `pages`.
    const SV39_ROOT: u64 = 0x1000;
    const PTE_RWXAD: u64 = 0b1100_1111; // V, R, W, X, A, D
    const PTE_U: u64 = 1 << 4;

    fn sv39_memory(pages: &[(u64, u64)]) -> Flat {
        let mut bus = Flat(alloc::vec![0; 0x10000]);
        let pointer = |ppn: u64| ppn << 10 | 1;
        bus.store(SV39_ROOT, Size::Double, pointer(0x2)).unwrap();
        bus.store(0x2000 + 2 * 8, Size::Double, pointer(0x3))
            .unwrap();
        for (i, &(ppn, flags)) in pages.iter().enumerate() {
            bus.store(0x3000 + 8 * i as u64, Size::Double, ppn << 10 | flags)
                .unwrap();
        }
        bus
    }

    fn supervisor_with_sv39() -> Hart {
        let mut hart = Hart::new(0);
        hart.privilege = Privilege::Supervisor;
        hart.csr.satp = crate::mmu::SATP_MODE_SV39 << 60 | SV39_ROOT >> 12;
        hart
    }

    fn put_words(bus: &mut Flat, at: u64, words: &[u32]) {
        for (i, &w) in words.iter().enumerate() {
            bus.store(at + 4 * i as u64, Size::Word, u64::from(w))
                .unwrap();
        }
    }

    #[test]
    fn page_crossing_store_and_load_split_across_physical_pages() {
        // Virtual 0x40_0000 -> 0x8000, 0x40_1000 -> 0xa000 (not adjacent),
        // code at 0x40_2000 -> 0xc000.
        let mut bus = sv39_memory(&[(0x8, PTE_RWXAD), (0xa, PTE_RWXAD), (0xc, PTE_RWXAD)]);
        // sd a1, 0(a0); ld a2, 0(a0)
        put_words(&mut bus, 0xc000, &[0x00b5_3023, 0x0005_3603]);
        let mut hart = supervisor_with_sv39();
        hart.pc = 0x40_2000;
        hart.x[10] = 0x40_0ffc;
        hart.x[11] = 0x1122_3344_5566_7788;

        retired(hart.step(&mut bus).unwrap());
        assert_eq!(bus.load(0x8ffc, Size::Word).unwrap(), 0x5566_7788);
        assert_eq!(bus.load(0xa000, Size::Word).unwrap(), 0x1122_3344);
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[12], 0x1122_3344_5566_7788);
    }

    #[test]
    fn page_crossing_store_with_an_unmapped_second_page_writes_nothing() {
        let mut bus = sv39_memory(&[(0x8, PTE_RWXAD), (0xa, 0), (0xc, PTE_RWXAD)]);
        put_words(&mut bus, 0xc000, &[0x00b5_3023]);
        let mut hart = supervisor_with_sv39();
        hart.pc = 0x40_2000;
        hart.x[10] = 0x40_0ffc;
        hart.x[11] = u64::MAX;
        hart.csr.mtvec = 0x100;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a page fault")
        };
        assert_eq!((trap.cause, trap.tval), (15, 0x40_1000));
        assert_eq!(bus.load(0x8ffc, Size::Word).unwrap(), 0);
    }

    #[test]
    fn fetch_straddling_a_page_is_never_cached() {
        // Code page 0x40_0000 -> 0xc000 and its successor -> 0xe000.
        let mut bus = sv39_memory(&[(0xc, PTE_RWXAD), (0xe, PTE_RWXAD)]);
        // addi a3, x0, 0x123 split across the page boundary.
        bus.store(0xcffe, Size::Half, 0x0693).unwrap();
        bus.store(0xe000, Size::Half, 0x1230).unwrap();
        let mut hart = supervisor_with_sv39();
        hart.pc = 0x40_0ffe;
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[13], 0x123);

        // Change the second half behind the hart's back: a cached copy
        // would still say 0x123.
        bus.store(0xe000, Size::Half, 0x4560).unwrap();
        hart.pc = 0x40_0ffe;
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[13], 0x456);
    }

    #[test]
    fn mprv_mpp_and_sum_changes_need_no_tlb_flush() {
        // A user data page; code runs untranslated in M-mode at 0x0.
        let mut bus = sv39_memory(&[(0x8, PTE_RWXAD | PTE_U)]);
        // ld a2, 0(a0); ld a2, 0(a0); ld a2, 0(a0)
        put_words(&mut bus, 0, &[0x0005_3603; 3]);
        bus.store(0x8000, Size::Double, 42).unwrap();
        let mut hart = Hart::new(0);
        hart.csr.satp = crate::mmu::SATP_MODE_SV39 << 60 | SV39_ROOT >> 12;
        hart.csr.mtvec = 0x100;
        hart.x[10] = 0x40_0000;

        // MPRV with MPP = U: the load is translated as U-mode and allowed.
        hart.csr.mstatus |= mstatus::MPRV;
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[12], 42);

        // MPP = S without SUM: the cached translation must not be reused.
        hart.csr.mstatus |= 1 << mstatus::MPP_SHIFT;
        let Event::Trap(trap) = hart.step(&mut bus).unwrap() else {
            panic!("expected a load page fault")
        };
        assert_eq!(trap.cause, 13);

        // With SUM, S-mode may load from the user page again. (The trap
        // left MPP = M, so set it afresh.)
        hart.pc = 8;
        hart.csr.mstatus &= !mstatus::MPP;
        hart.csr.mstatus |= mstatus::MPRV | 1 << mstatus::MPP_SHIFT | mstatus::SUM;
        hart.x[12] = 0;
        retired(hart.step(&mut bus).unwrap());
        assert_eq!(hart.x[12], 42);
    }

    #[test]
    fn ebreak_can_return_control_to_the_host() {
        let mut bus = Flat::with_program(&[0x0010_0073]);
        let mut hart = Hart::new(0);
        hart.ebreak_halts = true;
        assert_eq!(hart.step(&mut bus), Err(Stop::Breakpoint { pc: 0 }));
        assert_eq!(hart.pc, 0);
    }
}
