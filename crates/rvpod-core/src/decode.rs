//! Instruction decoding.
//!
//! `decode` turns a raw instruction into an [`Op`] with its operands already
//! extracted and immediates sign-extended, so execution never touches
//! instruction bits. Compressed instructions are expanded here into the same
//! `Op`s as their 32-bit equivalents (see [`crate::compressed`]).

use crate::bus::Size;
use crate::compressed;
pub use crate::fpu::{Int, SignInjection};

/// Integer ALU operations shared by the register-register and immediate
/// forms, and by the 32-bit `*W` forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluOp {
    Add,
    Sub,
    Sll,
    Slt,
    Sltu,
    Xor,
    Srl,
    Sra,
    Or,
    And,
    Mul,
    Mulh,
    Mulhsu,
    Mulhu,
    Div,
    Divu,
    Rem,
    Remu,
}

/// Conditional branch comparisons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchOp {
    Eq,
    Ne,
    Lt,
    Ge,
    Ltu,
    Geu,
}

/// A load's width and whether the value is sign-extended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadOp {
    pub size: Size,
    pub signed: bool,
}

/// Atomic memory operations (the A extension).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmoOp {
    Lr,
    Sc,
    Swap,
    Add,
    Xor,
    And,
    Or,
    Min,
    Max,
    Minu,
    Maxu,
}

/// CSR read-modify-write operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CsrOp {
    /// `CSRRW`/`CSRRWI`: write the source.
    Write,
    /// `CSRRS`/`CSRRSI`: set the source's bits.
    Set,
    /// `CSRRC`/`CSRRCI`: clear the source's bits.
    Clear,
}

/// The operand of a CSR instruction: a register, or a 5-bit immediate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CsrSrc {
    Reg(u8),
    Imm(u8),
}

/// Floating-point operations (the F and D extensions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpOp {
    /// `FMADD`: `rs1 × rs2 + rs3`.
    MulAdd,
    /// `FMSUB`: `rs1 × rs2 − rs3`.
    MulSub,
    /// `FNMSUB`: `−(rs1 × rs2) + rs3`.
    NegMulSub,
    /// `FNMADD`: `−(rs1 × rs2) − rs3`.
    NegMulAdd,
    Add,
    Sub,
    Mul,
    Div,
    Sqrt,
    /// `FSGNJ`, `FSGNJN`, `FSGNJX`.
    SignInject(SignInjection),
    Min,
    Max,
    /// `FCVT.S.D` (into single) or `FCVT.D.S` (into double): the
    /// instruction's format is the destination's.
    Convert,
    /// `FCVT.{W,WU,L,LU}.fmt`: to an integer register.
    ToInt(Int),
    /// `FCVT.fmt.{W,WU,L,LU}`: from an integer register.
    FromInt(Int),
    Eq,
    Lt,
    Le,
    Class,
    /// `FMV.X.W`/`FMV.X.D`: the raw bits, to an integer register.
    MoveToInt,
    /// `FMV.W.X`/`FMV.D.X`: the raw bits, from an integer register.
    MoveFromInt,
}

impl FpOp {
    /// Whether the operation reads a rounding mode (and so is illegal with
    /// a reserved one).
    #[must_use]
    pub const fn rounds(self) -> bool {
        matches!(
            self,
            Self::MulAdd
                | Self::MulSub
                | Self::NegMulSub
                | Self::NegMulAdd
                | Self::Add
                | Self::Sub
                | Self::Mul
                | Self::Div
                | Self::Sqrt
                | Self::Convert
                | Self::ToInt(_)
                | Self::FromInt(_)
        )
    }

    /// Whether the result goes to an integer register.
    #[must_use]
    pub const fn writes_int(self) -> bool {
        matches!(
            self,
            Self::ToInt(_) | Self::Eq | Self::Lt | Self::Le | Self::Class | Self::MoveToInt
        )
    }
}

/// A decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `LUI` — `imm` is already shifted left by 12 and sign-extended.
    Lui {
        rd: u8,
        imm: i64,
    },
    /// `AUIPC` — `imm` as for `LUI`.
    Auipc {
        rd: u8,
        imm: i64,
    },
    Jal {
        rd: u8,
        offset: i64,
    },
    Jalr {
        rd: u8,
        rs1: u8,
        offset: i64,
    },
    Branch {
        op: BranchOp,
        rs1: u8,
        rs2: u8,
        offset: i64,
    },
    Load {
        op: LoadOp,
        rd: u8,
        rs1: u8,
        offset: i64,
    },
    Store {
        size: Size,
        rs1: u8,
        rs2: u8,
        offset: i64,
    },
    /// Register-immediate ALU operation on 64 bits. Shift amounts are in `imm`.
    OpImm {
        op: AluOp,
        rd: u8,
        rs1: u8,
        imm: i64,
    },
    /// Register-immediate ALU operation on 32 bits, result sign-extended.
    OpImm32 {
        op: AluOp,
        rd: u8,
        rs1: u8,
        imm: i64,
    },
    /// Register-register ALU operation on 64 bits.
    Op {
        op: AluOp,
        rd: u8,
        rs1: u8,
        rs2: u8,
    },
    /// Register-register ALU operation on 32 bits, result sign-extended.
    Op32 {
        op: AluOp,
        rd: u8,
        rs1: u8,
        rs2: u8,
    },
    /// Atomic memory operation; `size` is `Word` or `Double`.
    Amo {
        op: AmoOp,
        size: Size,
        rd: u8,
        rs1: u8,
        rs2: u8,
    },
    Csr {
        op: CsrOp,
        rd: u8,
        src: CsrSrc,
        csr: u16,
    },
    Fence,
    FenceI,
    Ecall,
    Ebreak,
    Mret,
    Sret,
    /// `SFENCE.VMA rs1, rs2`; flushes address translation caches.
    SfenceVma {
        rs1: u8,
        rs2: u8,
    },
    Wfi,
    /// `FLW` (`double` false) or `FLD`.
    FpLoad {
        double: bool,
        rd: u8,
        rs1: u8,
        offset: i64,
    },
    /// `FSW` (`double` false) or `FSD`.
    FpStore {
        double: bool,
        rs1: u8,
        rs2: u8,
        offset: i64,
    },
    /// A floating-point computation. `double` is the instruction's format;
    /// `rm` is its rounding-mode field (meaningful when [`FpOp::rounds`]).
    /// Operands that the operation does not use are zero.
    Fp {
        op: FpOp,
        double: bool,
        rd: u8,
        rs1: u8,
        rs2: u8,
        rs3: u8,
        rm: u8,
    },
    /// An encoding this hart does not implement. Raises an
    /// illegal-instruction exception.
    Illegal,
}

/// A decoded instruction and its length in bytes (2 or 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub op: Op,
    pub len: u8,
}

const LOAD: u32 = 0x03;
const LOAD_FP: u32 = 0x07;
const STORE_FP: u32 = 0x27;
const MADD: u32 = 0x43;
const MSUB: u32 = 0x47;
const NMSUB: u32 = 0x4b;
const NMADD: u32 = 0x4f;
const OP_FP: u32 = 0x53;
const MISC_MEM: u32 = 0x0f;
const OP_IMM: u32 = 0x13;
const AUIPC: u32 = 0x17;
const OP_IMM_32: u32 = 0x1b;
const STORE: u32 = 0x23;
const AMO: u32 = 0x2f;
const OP: u32 = 0x33;
const LUI: u32 = 0x37;
const OP_32: u32 = 0x3b;
const BRANCH: u32 = 0x63;
const JALR: u32 = 0x67;
const JAL: u32 = 0x6f;
const SYSTEM: u32 = 0x73;

const RAW_ECALL: u32 = 0x0000_0073;
const RAW_EBREAK: u32 = 0x0010_0073;
const RAW_MRET: u32 = 0x3020_0073;
const RAW_WFI: u32 = 0x1050_0073;
const RAW_SRET: u32 = 0x1020_0073;
const FUNCT7_SFENCE_VMA: u32 = 0x09;

/// Returns `true` if `low` (the first 16 bits fetched) begins a 32-bit
/// instruction rather than a 16-bit compressed one.
#[must_use]
pub const fn is_32bit(low: u16) -> bool {
    low & 0b11 == 0b11
}

/// Decodes one instruction.
///
/// `raw` holds the instruction in its low bits; for a compressed instruction
/// only the low 16 bits are meaningful.
#[must_use]
pub fn decode(raw: u32) -> Decoded {
    if is_32bit(raw as u16) {
        Decoded {
            op: decode32(raw),
            len: 4,
        }
    } else {
        Decoded {
            op: compressed::expand(raw as u16),
            len: 2,
        }
    }
}

fn decode32(raw: u32) -> Op {
    let rd = rd(raw);
    let rs1 = rs1(raw);
    let rs2 = rs2(raw);
    let f3 = funct3(raw);
    let f7 = funct7(raw);

    match raw & 0x7f {
        LUI => Op::Lui {
            rd,
            imm: imm_u(raw),
        },
        AUIPC => Op::Auipc {
            rd,
            imm: imm_u(raw),
        },
        JAL => Op::Jal {
            rd,
            offset: imm_j(raw),
        },
        JALR if f3 == 0 => Op::Jalr {
            rd,
            rs1,
            offset: imm_i(raw),
        },
        BRANCH => match branch_op(f3) {
            Some(op) => Op::Branch {
                op,
                rs1,
                rs2,
                offset: imm_b(raw),
            },
            None => Op::Illegal,
        },
        LOAD => match load_op(f3) {
            Some(op) => Op::Load {
                op,
                rd,
                rs1,
                offset: imm_i(raw),
            },
            None => Op::Illegal,
        },
        STORE => match f3 {
            0 => Op::Store {
                size: Size::Byte,
                rs1,
                rs2,
                offset: imm_s(raw),
            },
            1 => Op::Store {
                size: Size::Half,
                rs1,
                rs2,
                offset: imm_s(raw),
            },
            2 => Op::Store {
                size: Size::Word,
                rs1,
                rs2,
                offset: imm_s(raw),
            },
            3 => Op::Store {
                size: Size::Double,
                rs1,
                rs2,
                offset: imm_s(raw),
            },
            _ => Op::Illegal,
        },
        OP_IMM => decode_op_imm(raw, rd, rs1, f3),
        OP_IMM_32 => decode_op_imm_32(raw, rd, rs1, f3, f7),
        OP => match alu_op(f3, f7, false) {
            Some(op) => Op::Op { op, rd, rs1, rs2 },
            None => Op::Illegal,
        },
        OP_32 => match alu_op(f3, f7, true) {
            Some(op) => Op::Op32 { op, rd, rs1, rs2 },
            None => Op::Illegal,
        },
        AMO => decode_amo(raw, rd, rs1, rs2, f3),
        MISC_MEM => match f3 {
            0 => Op::Fence,
            1 => Op::FenceI,
            _ => Op::Illegal,
        },
        SYSTEM => decode_system(raw, rd, rs1, f3),
        LOAD_FP | STORE_FP => decode_fp_memory(raw, rd, rs1, rs2, f3),
        MADD | MSUB | NMSUB | NMADD => decode_fused(raw, rd, rs1, rs2, f3),
        OP_FP => decode_op_fp(rd, rs1, rs2, f3, f7),
        _ => Op::Illegal,
    }
}

fn decode_fp_memory(raw: u32, rd: u8, rs1: u8, rs2: u8, f3: u32) -> Op {
    let double = match f3 {
        2 => false,
        3 => true,
        _ => return Op::Illegal,
    };
    if raw & 0x7f == LOAD_FP {
        Op::FpLoad {
            double,
            rd,
            rs1,
            offset: imm_i(raw),
        }
    } else {
        Op::FpStore {
            double,
            rs1,
            rs2,
            offset: imm_s(raw),
        }
    }
}

fn decode_fused(raw: u32, rd: u8, rs1: u8, rs2: u8, f3: u32) -> Op {
    let op = match raw & 0x7f {
        MADD => FpOp::MulAdd,
        MSUB => FpOp::MulSub,
        NMSUB => FpOp::NegMulSub,
        _ => FpOp::NegMulAdd,
    };
    match (raw >> 25) & 0b11 {
        fmt @ (0 | 1) => Op::Fp {
            op,
            double: fmt == 1,
            rd,
            rs1,
            rs2,
            rs3: (raw >> 27) as u8,
            rm: f3 as u8,
        },
        _ => Op::Illegal,
    }
}

fn decode_op_fp(rd: u8, rs1: u8, rs2: u8, f3: u32, f7: u32) -> Op {
    let fmt = f7 & 0b11;
    if fmt > 1 {
        return Op::Illegal; // half and quad precision
    }
    let double = fmt == 1;
    // Operations that take no rs2 require it to be zero, apart from the
    // conversions, where it selects the source type.
    let (op, uses_rs2) = match (f7 >> 2, f3, rs2) {
        (0x00, _, _) => (FpOp::Add, true),
        (0x01, _, _) => (FpOp::Sub, true),
        (0x02, _, _) => (FpOp::Mul, true),
        (0x03, _, _) => (FpOp::Div, true),
        (0x0b, _, 0) => (FpOp::Sqrt, false),
        (0x04, 0, _) => (FpOp::SignInject(SignInjection::Copy), true),
        (0x04, 1, _) => (FpOp::SignInject(SignInjection::Negate), true),
        (0x04, 2, _) => (FpOp::SignInject(SignInjection::Xor), true),
        (0x05, 0, _) => (FpOp::Min, true),
        (0x05, 1, _) => (FpOp::Max, true),
        // FCVT.S.D (format S, source D) and FCVT.D.S (format D, source S).
        (0x08, _, 1) if !double => (FpOp::Convert, false),
        (0x08, _, 0) if double => (FpOp::Convert, false),
        (0x14, 2, _) => (FpOp::Eq, true),
        (0x14, 1, _) => (FpOp::Lt, true),
        (0x14, 0, _) => (FpOp::Le, true),
        (0x18, _, _) => match Int::from_bits(rs2) {
            Some(int) => (FpOp::ToInt(int), false),
            None => return Op::Illegal,
        },
        (0x1a, _, _) => match Int::from_bits(rs2) {
            Some(int) => (FpOp::FromInt(int), false),
            None => return Op::Illegal,
        },
        (0x1c, 0, 0) => (FpOp::MoveToInt, false),
        (0x1c, 1, 0) => (FpOp::Class, false),
        (0x1e, 0, 0) => (FpOp::MoveFromInt, false),
        _ => return Op::Illegal,
    };
    Op::Fp {
        op,
        double,
        rd,
        rs1,
        rs2: if uses_rs2 { rs2 } else { 0 },
        rs3: 0,
        rm: f3 as u8,
    }
}

fn decode_op_imm(raw: u32, rd: u8, rs1: u8, f3: u32) -> Op {
    let imm = imm_i(raw);
    let shamt = i64::from((raw >> 20) & 0x3f);
    let funct6 = raw >> 26;
    let op = match (f3, funct6) {
        (0, _) => AluOp::Add,
        (2, _) => AluOp::Slt,
        (3, _) => AluOp::Sltu,
        (4, _) => AluOp::Xor,
        (6, _) => AluOp::Or,
        (7, _) => AluOp::And,
        (1, 0x00) => {
            return Op::OpImm {
                op: AluOp::Sll,
                rd,
                rs1,
                imm: shamt,
            };
        }
        (5, 0x00) => {
            return Op::OpImm {
                op: AluOp::Srl,
                rd,
                rs1,
                imm: shamt,
            };
        }
        (5, 0x10) => {
            return Op::OpImm {
                op: AluOp::Sra,
                rd,
                rs1,
                imm: shamt,
            };
        }
        _ => return Op::Illegal,
    };
    Op::OpImm { op, rd, rs1, imm }
}

fn decode_op_imm_32(raw: u32, rd: u8, rs1: u8, f3: u32, f7: u32) -> Op {
    let shamt = i64::from((raw >> 20) & 0x1f);
    match (f3, f7) {
        (0, _) => Op::OpImm32 {
            op: AluOp::Add,
            rd,
            rs1,
            imm: imm_i(raw),
        },
        (1, 0x00) => Op::OpImm32 {
            op: AluOp::Sll,
            rd,
            rs1,
            imm: shamt,
        },
        (5, 0x00) => Op::OpImm32 {
            op: AluOp::Srl,
            rd,
            rs1,
            imm: shamt,
        },
        (5, 0x20) => Op::OpImm32 {
            op: AluOp::Sra,
            rd,
            rs1,
            imm: shamt,
        },
        _ => Op::Illegal,
    }
}

fn alu_op(f3: u32, f7: u32, word: bool) -> Option<AluOp> {
    use AluOp::{
        Add, And, Div, Divu, Mul, Mulh, Mulhsu, Mulhu, Or, Rem, Remu, Sll, Slt, Sltu, Sra, Srl,
        Sub, Xor,
    };
    let op = match (f7, f3) {
        (0x00, 0) => Add,
        (0x20, 0) => Sub,
        (0x00, 1) => Sll,
        (0x00, 2) => Slt,
        (0x00, 3) => Sltu,
        (0x00, 4) => Xor,
        (0x00, 5) => Srl,
        (0x20, 5) => Sra,
        (0x00, 6) => Or,
        (0x00, 7) => And,
        (0x01, 0) => Mul,
        (0x01, 1) => Mulh,
        (0x01, 2) => Mulhsu,
        (0x01, 3) => Mulhu,
        (0x01, 4) => Div,
        (0x01, 5) => Divu,
        (0x01, 6) => Rem,
        (0x01, 7) => Remu,
        _ => return None,
    };
    // The *W forms exist only for these operations.
    let valid_word = matches!(
        op,
        Add | Sub | Sll | Srl | Sra | Mul | Div | Divu | Rem | Remu
    );
    (!word || valid_word).then_some(op)
}

fn branch_op(f3: u32) -> Option<BranchOp> {
    Some(match f3 {
        0 => BranchOp::Eq,
        1 => BranchOp::Ne,
        4 => BranchOp::Lt,
        5 => BranchOp::Ge,
        6 => BranchOp::Ltu,
        7 => BranchOp::Geu,
        _ => return None,
    })
}

fn load_op(f3: u32) -> Option<LoadOp> {
    let (size, signed) = match f3 {
        0 => (Size::Byte, true),
        1 => (Size::Half, true),
        2 => (Size::Word, true),
        3 => (Size::Double, true),
        4 => (Size::Byte, false),
        5 => (Size::Half, false),
        6 => (Size::Word, false),
        _ => return None,
    };
    Some(LoadOp { size, signed })
}

fn decode_amo(raw: u32, rd: u8, rs1: u8, rs2: u8, f3: u32) -> Op {
    let size = match f3 {
        2 => Size::Word,
        3 => Size::Double,
        _ => return Op::Illegal,
    };
    let op = match raw >> 27 {
        0x02 if rs2 == 0 => AmoOp::Lr,
        0x03 => AmoOp::Sc,
        0x01 => AmoOp::Swap,
        0x00 => AmoOp::Add,
        0x04 => AmoOp::Xor,
        0x0c => AmoOp::And,
        0x08 => AmoOp::Or,
        0x10 => AmoOp::Min,
        0x14 => AmoOp::Max,
        0x18 => AmoOp::Minu,
        0x1c => AmoOp::Maxu,
        _ => return Op::Illegal,
    };
    Op::Amo {
        op,
        size,
        rd,
        rs1,
        rs2,
    }
}

fn decode_system(raw: u32, rd: u8, rs1: u8, f3: u32) -> Op {
    let csr = (raw >> 20) as u16;
    let (op, src) = match f3 {
        0 => {
            return match raw {
                RAW_ECALL => Op::Ecall,
                RAW_EBREAK => Op::Ebreak,
                RAW_MRET => Op::Mret,
                RAW_SRET => Op::Sret,
                RAW_WFI => Op::Wfi,
                _ if raw >> 25 == FUNCT7_SFENCE_VMA && rd == 0 => Op::SfenceVma {
                    rs1,
                    rs2: ((raw >> 20) & 0x1f) as u8,
                },
                _ => Op::Illegal,
            };
        }
        1 => (CsrOp::Write, CsrSrc::Reg(rs1)),
        2 => (CsrOp::Set, CsrSrc::Reg(rs1)),
        3 => (CsrOp::Clear, CsrSrc::Reg(rs1)),
        5 => (CsrOp::Write, CsrSrc::Imm(rs1)),
        6 => (CsrOp::Set, CsrSrc::Imm(rs1)),
        7 => (CsrOp::Clear, CsrSrc::Imm(rs1)),
        _ => return Op::Illegal,
    };
    Op::Csr { op, rd, src, csr }
}

const fn rd(raw: u32) -> u8 {
    ((raw >> 7) & 0x1f) as u8
}

const fn rs1(raw: u32) -> u8 {
    ((raw >> 15) & 0x1f) as u8
}

const fn rs2(raw: u32) -> u8 {
    ((raw >> 20) & 0x1f) as u8
}

const fn funct3(raw: u32) -> u32 {
    (raw >> 12) & 0b111
}

const fn funct7(raw: u32) -> u32 {
    raw >> 25
}

/// I-type immediate: bits 31:20, sign-extended.
const fn imm_i(raw: u32) -> i64 {
    ((raw as i32) >> 20) as i64
}

/// S-type immediate: bits 31:25 and 11:7, sign-extended.
const fn imm_s(raw: u32) -> i64 {
    ((((raw & 0xfe00_0000) as i32) >> 20) | ((raw >> 7) & 0x1f) as i32) as i64
}

/// B-type immediate: a signed, even byte offset of up to ±4 KiB.
const fn imm_b(raw: u32) -> i64 {
    let sign = ((raw as i32) >> 31) << 12;
    let bits = ((raw >> 7) & 0x1) << 11 | ((raw >> 25) & 0x3f) << 5 | ((raw >> 8) & 0xf) << 1;
    (sign | bits as i32) as i64
}

/// U-type immediate: bits 31:12 in place, sign-extended to 64 bits.
const fn imm_u(raw: u32) -> i64 {
    ((raw & 0xffff_f000) as i32) as i64
}

/// J-type immediate: a signed, even byte offset of up to ±1 MiB.
const fn imm_j(raw: u32) -> i64 {
    let sign = ((raw as i32) >> 31) << 20;
    let bits = (raw & 0x000f_f000) | ((raw >> 20) & 0x1) << 11 | ((raw >> 21) & 0x3ff) << 1;
    (sign | bits as i32) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(raw: u32) -> Op {
        decode(raw).op
    }

    #[test]
    fn upper_immediates_are_sign_extended() {
        // lui a0, 0x80000
        assert_eq!(
            op(0x8000_0537),
            Op::Lui {
                rd: 10,
                imm: -0x8000_0000
            }
        );
        // auipc t0, 0x12345
        assert_eq!(
            op(0x1234_5297),
            Op::Auipc {
                rd: 5,
                imm: 0x1234_5000
            }
        );
    }

    #[test]
    fn immediates_of_every_format() {
        // addi a1, a0, -1
        assert_eq!(
            op(0xfff5_0593),
            Op::OpImm {
                op: AluOp::Add,
                rd: 11,
                rs1: 10,
                imm: -1
            }
        );
        // sd ra, -8(sp)
        assert_eq!(
            op(0xfe11_3c23),
            Op::Store {
                size: Size::Double,
                rs1: 2,
                rs2: 1,
                offset: -8
            }
        );
        // beq a0, a1, -4
        assert_eq!(
            op(0xfeb5_0ee3),
            Op::Branch {
                op: BranchOp::Eq,
                rs1: 10,
                rs2: 11,
                offset: -4
            }
        );
        // bgeu t0, t1, +2048
        assert_eq!(
            op(0x0062_f063 | (1 << 7)),
            Op::Branch {
                op: BranchOp::Geu,
                rs1: 5,
                rs2: 6,
                offset: 2048
            }
        );
        // jal ra, -2
        assert_eq!(op(0xffff_f0ef), Op::Jal { rd: 1, offset: -2 });
        // jal x0, +0x800 (bit 11 comes from instruction bit 20)
        assert_eq!(
            op(0x0010_006f),
            Op::Jal {
                rd: 0,
                offset: 0x800
            }
        );
    }

    #[test]
    fn shifts_and_word_forms() {
        // srai a0, a0, 63
        assert_eq!(
            op(0x43f5_5513),
            Op::OpImm {
                op: AluOp::Sra,
                rd: 10,
                rs1: 10,
                imm: 63
            }
        );
        // sraiw a0, a0, 31
        assert_eq!(
            op(0x41f5_551b),
            Op::OpImm32 {
                op: AluOp::Sra,
                rd: 10,
                rs1: 10,
                imm: 31
            }
        );
        // slliw with shamt[5] set is reserved
        assert_eq!(op(0x0205_151b), Op::Illegal);
        // mulw a0, a1, a2
        assert_eq!(
            op(0x02c5_853b),
            Op::Op32 {
                op: AluOp::Mul,
                rd: 10,
                rs1: 11,
                rs2: 12
            }
        );
        // mulhw does not exist
        assert_eq!(op(0x02c5_953b), Op::Illegal);
    }

    #[test]
    fn atomics() {
        // lr.d a0, (a1)
        assert_eq!(
            op(0x1005_b52f),
            Op::Amo {
                op: AmoOp::Lr,
                size: Size::Double,
                rd: 10,
                rs1: 11,
                rs2: 0
            }
        );
        // amoswap.w.aqrl a0, a2, (a1)
        assert_eq!(
            op(0x0ec5_a52f),
            Op::Amo {
                op: AmoOp::Swap,
                size: Size::Word,
                rd: 10,
                rs1: 11,
                rs2: 12
            }
        );
    }

    #[test]
    fn system_instructions() {
        assert_eq!(op(RAW_ECALL), Op::Ecall);
        assert_eq!(op(RAW_EBREAK), Op::Ebreak);
        assert_eq!(op(RAW_MRET), Op::Mret);
        assert_eq!(op(RAW_WFI), Op::Wfi);
        // csrrw t0, mtvec, t1
        assert_eq!(
            op(0x3053_12f3),
            Op::Csr {
                op: CsrOp::Write,
                rd: 5,
                src: CsrSrc::Reg(6),
                csr: 0x305
            }
        );
        // csrrsi x0, mstatus, 8
        assert_eq!(
            op(0x3004_6073),
            Op::Csr {
                op: CsrOp::Set,
                rd: 0,
                src: CsrSrc::Imm(8),
                csr: 0x300
            }
        );
        assert_eq!(op(RAW_SRET), Op::Sret);
        // sfence.vma a0, a1
        assert_eq!(op(0x12b5_0073), Op::SfenceVma { rs1: 10, rs2: 11 });
        // sfence.vma with rd != 0 is reserved
        assert_eq!(op(0x12b5_00f3), Op::Illegal);
    }

    #[test]
    fn lengths() {
        assert_eq!(decode(0x0000_0013).len, 4);
        assert_eq!(decode(0x0001).len, 2);
    }

    #[test]
    fn floating_point() {
        let fp = |op, double, rd, rs1, rs2, rs3, rm| Op::Fp {
            op,
            double,
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        };
        // fadd.d f1, f2, f3
        assert_eq!(decode(0x0231_00d3).op, fp(FpOp::Add, true, 1, 2, 3, 0, 0));
        // fmadd.s f1, f2, f3, f4
        assert_eq!(
            decode(0x2031_00c3).op,
            fp(FpOp::MulAdd, false, 1, 2, 3, 4, 0)
        );
        // fcvt.s.d f1, f2 (dynamic rounding)
        assert_eq!(
            decode(0x4011_70d3).op,
            fp(FpOp::Convert, false, 1, 2, 0, 0, 7)
        );
        // fcvt.w.d a0, f1, rtz
        assert_eq!(
            decode(0xc200_9553).op,
            fp(FpOp::ToInt(Int::I32), true, 10, 1, 0, 0, 1)
        );
        // fsqrt.d f1, f2
        assert_eq!(decode(0x5a01_00d3).op, fp(FpOp::Sqrt, true, 1, 2, 0, 0, 0));
        // fld f1, 8(sp) and fsw f3, 4(sp)
        assert_eq!(
            decode(0x0081_3087).op,
            Op::FpLoad {
                double: true,
                rd: 1,
                rs1: 2,
                offset: 8
            }
        );
        assert_eq!(
            decode(0x0031_2227).op,
            Op::FpStore {
                double: false,
                rs1: 2,
                rs2: 3,
                offset: 4
            }
        );
    }

    #[test]
    fn floating_point_reserved_encodings_are_illegal() {
        assert_eq!(decode(0x2431_00c3).op, Op::Illegal); // fmadd with fmt = H
        assert_eq!(decode(0x4001_70d3).op, Op::Illegal); // fcvt.s.s
        assert_eq!(decode(0x5a11_00d3).op, Op::Illegal); // fsqrt.d with rs2 != 0
        assert_eq!(decode(0x0081_1087).op, Op::Illegal); // flh (no Zfh)
    }
}
