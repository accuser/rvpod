//! Instruction decoding.
//!
//! `decode` turns a raw instruction into an [`Op`] with its operands already
//! extracted and immediates sign-extended, so execution never touches
//! instruction bits. Compressed instructions are expanded here into the same
//! `Op`s as their 32-bit equivalents (see [`crate::compressed`]).

use crate::bus::Size;
use crate::compressed;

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
        _ => Op::Illegal,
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
}
