//! Hart state, the interpreter step and trap entry.

use crate::bus::{Bus, Size};
use crate::cache::DecodeCache;
use crate::csr::{self, Csrs, IllegalCsr, mstatus};
use crate::decode::{AluOp, AmoOp, BranchOp, CsrOp, CsrSrc, Decoded, LoadOp, Op, decode, is_32bit};
use crate::trace::Privilege;
use crate::trap::{Exception, Trap};

/// Architectural state of one hart.
#[derive(Clone, Debug)]
pub struct Hart {
    /// Integer registers. `x[0]` is always zero.
    pub x: [u64; 32],
    pub pc: u64,
    pub privilege: Privilege,
    pub csr: Csrs,
    /// Instructions retired since reset. Unlike `minstret`, the guest cannot
    /// write this, so it is safe to use for step budgets and statistics.
    pub instret: u64,
    /// When set, `EBREAK` stops the hart and returns control to the host
    /// instead of trapping. A debugging aid for hand-written test programs.
    pub ebreak_halts: bool,
    /// The address reserved by the last `LR`, if the reservation still holds.
    reservation: Option<u64>,
    cache: DecodeCache,
}

/// Why the hart returned control to the host instead of stepping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// `EBREAK` executed while [`Hart::ebreak_halts`] is set. `pc` points at
    /// the `EBREAK`.
    Breakpoint { pc: u64 },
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

/// The result of one step: an instruction retired, or a trap was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Retired(Retired),
    Trap(Trap),
}

/// What executing an instruction did, before it is committed.
struct Effect {
    rd: Option<(u8, u64)>,
    next_pc: u64,
}

impl Hart {
    /// A hart reset to `pc` in machine mode with all registers zero.
    #[must_use]
    pub fn new(pc: u64) -> Self {
        Self {
            x: [0; 32],
            pc,
            privilege: Privilege::Machine,
            csr: Csrs::default(),
            instret: 0,
            ebreak_halts: false,
            reservation: None,
            cache: DecodeCache::new(),
        }
    }

    /// Discards every cached decoded instruction. The host must call this
    /// after writing guest memory behind the hart's back.
    pub fn flush_decode_cache(&mut self) {
        self.cache.flush();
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
        let (raw, decoded) = match self.cache.get(pc) {
            Some(hit) => hit,
            None => match Self::fetch(bus, pc) {
                Ok(raw) => {
                    let decoded = decode(raw);
                    self.cache.insert(pc, raw, decoded);
                    (raw, decoded)
                }
                Err(exception) => return Ok(Event::Trap(self.take_trap(exception, pc))),
            },
        };

        match self.execute(bus, pc, raw, decoded) {
            Ok(effect) => {
                if let Some((rd, value)) = effect.rd {
                    self.x[usize::from(rd)] = value;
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
                }))
            }
            Err(Exception::Breakpoint) if self.ebreak_halts => {
                self.csr.discard_step();
                Err(Stop::Breakpoint { pc })
            }
            Err(exception) => {
                self.csr.discard_step();
                Ok(Event::Trap(self.take_trap(exception, pc)))
            }
        }
    }

    /// Fetches 16 bits, then the second half only for a 32-bit instruction,
    /// so a compressed instruction at the end of memory does not fault.
    fn fetch<B: Bus>(bus: &mut B, pc: u64) -> Result<u32, Exception> {
        let half = |bus: &mut B, addr: u64| {
            bus.load(addr, Size::Half)
                .map(|v| v as u16)
                .map_err(|_| Exception::InstructionAccessFault { addr })
        };
        let low = half(bus, pc)?;
        if !is_32bit(low) {
            return Ok(u32::from(low));
        }
        let high = half(bus, pc.wrapping_add(2))?;
        Ok(u32::from(low) | u32::from(high) << 16)
    }

    /// Enters the machine-mode trap handler.
    fn take_trap(&mut self, exception: Exception, pc: u64) -> Trap {
        let from = self.privilege;
        let trap = Trap {
            privilege: from,
            pc,
            cause: exception.cause(from),
            tval: exception.tval(pc),
        };

        let csr = &mut self.csr;
        csr.mepc = pc;
        csr.mcause = trap.cause;
        csr.mtval = trap.tval;
        let mie = csr.mstatus & mstatus::MIE != 0;
        csr.mstatus &= !(mstatus::MIE | mstatus::MPIE | mstatus::MPP);
        csr.mstatus |= if mie { mstatus::MPIE } else { 0 } | (from as u64) << mstatus::MPP_SHIFT;

        self.privilege = Privilege::Machine;
        // Exceptions always go to the base address, even in vectored mode.
        self.pc = csr.mtvec & !0b11;
        self.reservation = None;
        trap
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
        let write = |rd: u8, value: u64| Effect {
            rd: (rd != 0).then_some((rd, value)),
            next_pc: next,
        };
        let illegal = Exception::IllegalInstruction { raw };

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
                    rd: None,
                    next_pc: if taken {
                        pc.wrapping_add(offset as u64)
                    } else {
                        next
                    },
                }
            }
            Op::Load {
                op: LoadOp { size, signed },
                rd,
                rs1,
                offset,
            } => {
                let addr = self.reg(rs1).wrapping_add(offset as u64);
                let value = bus
                    .load(addr, size)
                    .map_err(|_| Exception::LoadAccessFault { addr })?;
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
                Effect {
                    rd: None,
                    next_pc: next,
                }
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
                csr::check_access(csr, self.privilege).map_err(|IllegalCsr| illegal)?;
                if writes && csr::is_read_only(csr) {
                    return Err(illegal);
                }
                let old = if reads {
                    self.csr
                        .read(csr, self.privilege)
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
                    self.csr.write(csr, new);
                }
                write(rd, old)
            }
            Op::Fence => Effect {
                rd: None,
                next_pc: next,
            },
            Op::FenceI => {
                self.cache.flush();
                Effect {
                    rd: None,
                    next_pc: next,
                }
            }
            Op::Ecall => return Err(Exception::EnvironmentCall),
            Op::Ebreak => return Err(Exception::Breakpoint),
            Op::Mret => {
                if self.privilege != Privilege::Machine {
                    return Err(illegal);
                }
                let target = self.csr.mpp();
                let s = &mut self.csr.mstatus;
                let mpie = *s & mstatus::MPIE != 0;
                *s &= !(mstatus::MIE | mstatus::MPP);
                *s |= if mpie { mstatus::MIE } else { 0 } | mstatus::MPIE;
                if target != Privilege::Machine {
                    *s &= !mstatus::MPRV;
                }
                self.privilege = target;
                self.reservation = None;
                Effect {
                    rd: None,
                    next_pc: self.csr.mepc,
                }
            }
            // No interrupt sources exist yet, so WFI is a no-op in M-mode.
            // Without S-mode, U-mode may not wait.
            Op::Wfi if self.privilege == Privilege::Machine => Effect {
                rd: None,
                next_pc: next,
            },
            Op::Wfi | Op::Illegal => return Err(illegal),
        })
    }

    fn store<B: Bus>(
        &mut self,
        bus: &mut B,
        addr: u64,
        size: Size,
        value: u64,
    ) -> Result<(), Exception> {
        bus.store(addr, size, value)
            .map_err(|_| Exception::StoreAccessFault { addr })?;
        self.cache.invalidate(addr, size.bytes());
        Ok(())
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
                let value = bus
                    .load(addr, size)
                    .map_err(|_| Exception::LoadAccessFault { addr })?;
                self.reservation = Some(addr);
                Ok(sign_extend(value, size))
            }
            AmoOp::Sc => {
                let reserved = self.reservation.take() == Some(addr);
                if reserved {
                    self.store(bus, addr, size, src)?;
                }
                Ok(u64::from(!reserved))
            }
            _ => {
                // AMOs report every fault as a store/AMO fault.
                let old = bus
                    .load(addr, size)
                    .map_err(|_| Exception::StoreAccessFault { addr })?;
                let old = sign_extend(old, size);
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
    fn csrrw_to_x0_writes_without_reading() {
        // csrrw x0, mscratch, a0; csrrw x0, satp, a0
        let mut bus = Flat::with_program(&[0x3405_1073, 0x1805_1073]);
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
    fn ebreak_can_return_control_to_the_host() {
        let mut bus = Flat::with_program(&[0x0010_0073]);
        let mut hart = Hart::new(0);
        hart.ebreak_halts = true;
        assert_eq!(hart.step(&mut bus), Err(Stop::Breakpoint { pc: 0 }));
        assert_eq!(hart.pc, 0);
    }
}
