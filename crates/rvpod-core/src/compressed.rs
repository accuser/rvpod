//! Expansion of 16-bit compressed (RVC) instructions for RV64C.
//!
//! Each compressed instruction becomes the [`Op`] of its 32-bit equivalent.
//! The floating-point forms (`C.FLD`, `C.FSD`, `C.FLDSP`, `C.FSDSP`) are
//! illegal until the D extension arrives in phase 3.

use crate::bus::Size;
use crate::decode::{AluOp, BranchOp, LoadOp, Op};

const SP: u8 = 2;
const RA: u8 = 1;

/// Expands one compressed instruction.
#[must_use]
pub fn expand(c: u16) -> Op {
    let c = u32::from(c);
    // The all-zero instruction is defined to be illegal.
    if c == 0 {
        return Op::Illegal;
    }
    match (c & 0b11, c >> 13) {
        (0b00, f) => quadrant0(c, f),
        (0b01, f) => quadrant1(c, f),
        (0b10, f) => quadrant2(c, f),
        _ => Op::Illegal,
    }
}

fn quadrant0(c: u32, funct3: u32) -> Op {
    let rd_p = reg_p(c >> 2);
    let rs1_p = reg_p(c >> 7);
    // C.LW / C.SW offset: uimm[5:3] = c[12:10], uimm[2] = c[6], uimm[6] = c[5].
    let off_w = i64::from(bits(c, 12, 10) << 3 | bits(c, 6, 6) << 2 | bits(c, 5, 5) << 6);
    // C.LD / C.SD offset: uimm[5:3] = c[12:10], uimm[7:6] = c[6:5].
    let off_d = i64::from(bits(c, 12, 10) << 3 | bits(c, 6, 5) << 6);

    match funct3 {
        0b000 => {
            // C.ADDI4SPN: nzuimm[5:4|9:6|2|3] = c[12:5].
            let imm = bits(c, 12, 11) << 4
                | bits(c, 10, 7) << 6
                | bits(c, 6, 6) << 2
                | bits(c, 5, 5) << 3;
            if imm == 0 {
                return Op::Illegal;
            }
            Op::OpImm {
                op: AluOp::Add,
                rd: rd_p,
                rs1: SP,
                imm: i64::from(imm),
            }
        }
        0b010 => load(Size::Word, rd_p, rs1_p, off_w),
        0b011 => load(Size::Double, rd_p, rs1_p, off_d),
        0b110 => Op::Store {
            size: Size::Word,
            rs1: rs1_p,
            rs2: rd_p,
            offset: off_w,
        },
        0b111 => Op::Store {
            size: Size::Double,
            rs1: rs1_p,
            rs2: rd_p,
            offset: off_d,
        },
        0b001 => Op::FpLoad {
            double: true,
            rd: rd_p,
            rs1: rs1_p,
            offset: off_d,
        },
        0b101 => Op::FpStore {
            double: true,
            rs1: rs1_p,
            rs2: rd_p,
            offset: off_d,
        },
        // 100 is reserved.
        _ => Op::Illegal,
    }
}

fn quadrant1(c: u32, funct3: u32) -> Op {
    let rd = reg(c >> 7);
    // The common 6-bit signed immediate: imm[5] = c[12], imm[4:0] = c[6:2].
    let imm6 = sext(bits(c, 12, 12) << 5 | bits(c, 6, 2), 6);

    match funct3 {
        // C.ADDI (C.NOP when rd = 0).
        0b000 => Op::OpImm {
            op: AluOp::Add,
            rd,
            rs1: rd,
            imm: imm6,
        },
        0b001 if rd != 0 => Op::OpImm32 {
            op: AluOp::Add,
            rd,
            rs1: rd,
            imm: imm6,
        },
        0b010 => Op::OpImm {
            op: AluOp::Add,
            rd,
            rs1: 0,
            imm: imm6,
        },
        0b011 if rd == SP => {
            // C.ADDI16SP: nzimm[9] = c[12], nzimm[4|6|8:7|5] = c[6:2].
            let imm = sext(
                bits(c, 12, 12) << 9
                    | bits(c, 6, 6) << 4
                    | bits(c, 5, 5) << 6
                    | bits(c, 4, 3) << 7
                    | bits(c, 2, 2) << 5,
                10,
            );
            if imm == 0 {
                return Op::Illegal;
            }
            Op::OpImm {
                op: AluOp::Add,
                rd: SP,
                rs1: SP,
                imm,
            }
        }
        0b011 => {
            // C.LUI: nzimm[17] = c[12], nzimm[16:12] = c[6:2].
            if imm6 == 0 {
                return Op::Illegal;
            }
            Op::Lui {
                rd,
                imm: imm6 << 12,
            }
        }
        0b100 => misc_alu(c),
        0b101 => Op::Jal {
            rd: 0,
            offset: cj_offset(c),
        },
        0b110 => Op::Branch {
            op: BranchOp::Eq,
            rs1: reg_p(c >> 7),
            rs2: 0,
            offset: cb_offset(c),
        },
        0b111 => Op::Branch {
            op: BranchOp::Ne,
            rs1: reg_p(c >> 7),
            rs2: 0,
            offset: cb_offset(c),
        },
        // C.ADDIW with rd = 0 is reserved.
        _ => Op::Illegal,
    }
}

/// `C.SRLI`, `C.SRAI`, `C.ANDI` and the register-register forms.
fn misc_alu(c: u32) -> Op {
    let rd = reg_p(c >> 7);
    let rs2 = reg_p(c >> 2);
    let shamt = i64::from(bits(c, 12, 12) << 5 | bits(c, 6, 2));
    match (bits(c, 11, 10), bits(c, 12, 12), bits(c, 6, 5)) {
        (0b00, _, _) => Op::OpImm {
            op: AluOp::Srl,
            rd,
            rs1: rd,
            imm: shamt,
        },
        (0b01, _, _) => Op::OpImm {
            op: AluOp::Sra,
            rd,
            rs1: rd,
            imm: shamt,
        },
        (0b10, _, _) => Op::OpImm {
            op: AluOp::And,
            rd,
            rs1: rd,
            imm: sext(bits(c, 12, 12) << 5 | bits(c, 6, 2), 6),
        },
        (0b11, 0, 0b00) => Op::Op {
            op: AluOp::Sub,
            rd,
            rs1: rd,
            rs2,
        },
        (0b11, 0, 0b01) => Op::Op {
            op: AluOp::Xor,
            rd,
            rs1: rd,
            rs2,
        },
        (0b11, 0, 0b10) => Op::Op {
            op: AluOp::Or,
            rd,
            rs1: rd,
            rs2,
        },
        (0b11, 0, 0b11) => Op::Op {
            op: AluOp::And,
            rd,
            rs1: rd,
            rs2,
        },
        (0b11, 1, 0b00) => Op::Op32 {
            op: AluOp::Sub,
            rd,
            rs1: rd,
            rs2,
        },
        (0b11, 1, 0b01) => Op::Op32 {
            op: AluOp::Add,
            rd,
            rs1: rd,
            rs2,
        },
        _ => Op::Illegal,
    }
}

fn quadrant2(c: u32, funct3: u32) -> Op {
    let rd = reg(c >> 7);
    let rs2 = reg(c >> 2);
    match funct3 {
        0b000 => Op::OpImm {
            op: AluOp::Sll,
            rd,
            rs1: rd,
            imm: i64::from(bits(c, 12, 12) << 5 | bits(c, 6, 2)),
        },
        // C.LWSP: uimm[5] = c[12], uimm[4:2] = c[6:4], uimm[7:6] = c[3:2].
        0b010 if rd != 0 => load(
            Size::Word,
            rd,
            SP,
            i64::from(bits(c, 12, 12) << 5 | bits(c, 6, 4) << 2 | bits(c, 3, 2) << 6),
        ),
        // C.LDSP: uimm[5] = c[12], uimm[4:3] = c[6:5], uimm[8:6] = c[4:2].
        0b011 if rd != 0 => load(
            Size::Double,
            rd,
            SP,
            i64::from(bits(c, 12, 12) << 5 | bits(c, 6, 5) << 3 | bits(c, 4, 2) << 6),
        ),
        // C.FLDSP: as C.LDSP, but f0 is a valid destination.
        0b001 => Op::FpLoad {
            double: true,
            rd,
            rs1: SP,
            offset: i64::from(bits(c, 12, 12) << 5 | bits(c, 6, 5) << 3 | bits(c, 4, 2) << 6),
        },
        0b100 => match (bits(c, 12, 12), rd, rs2) {
            (0, 0, 0) => Op::Illegal,
            (0, rs1, 0) => Op::Jalr {
                rd: 0,
                rs1,
                offset: 0,
            },
            (0, rd, rs2) => Op::Op {
                op: AluOp::Add,
                rd,
                rs1: 0,
                rs2,
            },
            (_, 0, 0) => Op::Ebreak,
            (_, rs1, 0) => Op::Jalr {
                rd: RA,
                rs1,
                offset: 0,
            },
            (_, rd, rs2) => Op::Op {
                op: AluOp::Add,
                rd,
                rs1: rd,
                rs2,
            },
        },
        // C.SWSP: uimm[5:2] = c[12:9], uimm[7:6] = c[8:7].
        0b110 => Op::Store {
            size: Size::Word,
            rs1: SP,
            rs2,
            offset: i64::from(bits(c, 12, 9) << 2 | bits(c, 8, 7) << 6),
        },
        // C.SDSP: uimm[5:3] = c[12:10], uimm[8:6] = c[9:7].
        0b111 => Op::Store {
            size: Size::Double,
            rs1: SP,
            rs2,
            offset: i64::from(bits(c, 12, 10) << 3 | bits(c, 9, 7) << 6),
        },
        // C.FSDSP: as C.SDSP.
        0b101 => Op::FpStore {
            double: true,
            rs1: SP,
            rs2,
            offset: i64::from(bits(c, 12, 10) << 3 | bits(c, 9, 7) << 6),
        },
        // C.LWSP/C.LDSP with rd = 0 are reserved.
        _ => Op::Illegal,
    }
}

/// `C.J` offset: imm[11|4|9:8|10|6|7|3:1|5] = c[12:2].
fn cj_offset(c: u32) -> i64 {
    sext(
        bits(c, 12, 12) << 11
            | bits(c, 11, 11) << 4
            | bits(c, 10, 9) << 8
            | bits(c, 8, 8) << 10
            | bits(c, 7, 7) << 6
            | bits(c, 6, 6) << 7
            | bits(c, 5, 3) << 1
            | bits(c, 2, 2) << 5,
        12,
    )
}

/// `C.BEQZ`/`C.BNEZ` offset: imm[8|4:3] = c[12:10], imm[7:6|2:1|5] = c[6:2].
fn cb_offset(c: u32) -> i64 {
    sext(
        bits(c, 12, 12) << 8
            | bits(c, 11, 10) << 3
            | bits(c, 6, 5) << 6
            | bits(c, 4, 3) << 1
            | bits(c, 2, 2) << 5,
        9,
    )
}

/// `C.LW`, `C.LD` and their stack-pointer forms; RVC has no unsigned loads.
fn load(size: Size, rd: u8, rs1: u8, offset: i64) -> Op {
    Op::Load {
        op: LoadOp { size, signed: true },
        rd,
        rs1,
        offset,
    }
}

/// Bits `hi..=lo` of `c`, shifted down to bit 0.
const fn bits(c: u32, hi: u32, lo: u32) -> u32 {
    (c >> lo) & ((1 << (hi - lo + 1)) - 1)
}

/// Sign-extends the low `width` bits of `value`.
const fn sext(value: u32, width: u32) -> i64 {
    let shift = 64 - width;
    ((value as i64) << shift) >> shift
}

/// A full 5-bit register field.
const fn reg(field: u32) -> u8 {
    (field & 0x1f) as u8
}

/// A 3-bit compressed register field, naming x8–x15.
const fn reg_p(field: u32) -> u8 {
    (field & 0x7) as u8 + 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_forms() {
        // c.addi4spn a0, sp, 16
        assert_eq!(
            expand(0x0808),
            Op::OpImm {
                op: AluOp::Add,
                rd: 10,
                rs1: SP,
                imm: 16
            }
        );
        // c.addi16sp sp, -64
        assert_eq!(
            expand(0x7139),
            Op::OpImm {
                op: AluOp::Add,
                rd: SP,
                rs1: SP,
                imm: -64
            }
        );
        // c.sdsp ra, 8(sp)
        assert_eq!(
            expand(0xe406),
            Op::Store {
                size: Size::Double,
                rs1: SP,
                rs2: RA,
                offset: 8
            }
        );
        // c.ldsp ra, 8(sp)
        assert_eq!(expand(0x60a2), load(Size::Double, RA, SP, 8));
        // c.lwsp a0, 4(sp)
        assert_eq!(expand(0x4512), load(Size::Word, 10, SP, 4));
    }

    #[test]
    fn immediates_and_registers() {
        // c.li a0, -1
        assert_eq!(
            expand(0x557d),
            Op::OpImm {
                op: AluOp::Add,
                rd: 10,
                rs1: 0,
                imm: -1
            }
        );
        // c.lui a0, 0xfffff (imm = -1 << 12)
        assert_eq!(
            expand(0x757d),
            Op::Lui {
                rd: 10,
                imm: -0x1000
            }
        );
        // c.addiw a0, 1
        assert_eq!(
            expand(0x2505),
            Op::OpImm32 {
                op: AluOp::Add,
                rd: 10,
                rs1: 10,
                imm: 1
            }
        );
        // c.srai a0, 63
        assert_eq!(
            expand(0x957d),
            Op::OpImm {
                op: AluOp::Sra,
                rd: 10,
                rs1: 10,
                imm: 63
            }
        );
        // c.subw a0, a1
        assert_eq!(
            expand(0x9d0d),
            Op::Op32 {
                op: AluOp::Sub,
                rd: 10,
                rs1: 10,
                rs2: 11
            }
        );
        // c.mv a0, a1 / c.add a0, a1
        assert_eq!(
            expand(0x852e),
            Op::Op {
                op: AluOp::Add,
                rd: 10,
                rs1: 0,
                rs2: 11
            }
        );
        assert_eq!(
            expand(0x952e),
            Op::Op {
                op: AluOp::Add,
                rd: 10,
                rs1: 10,
                rs2: 11
            }
        );
    }

    #[test]
    fn control_flow() {
        // c.j -2
        assert_eq!(expand(0xbffd), Op::Jal { rd: 0, offset: -2 });
        // c.beqz a0, +8
        assert_eq!(
            expand(0xc501),
            Op::Branch {
                op: BranchOp::Eq,
                rs1: 10,
                rs2: 0,
                offset: 8
            }
        );
        // c.jr ra / c.jalr a0 / c.ebreak
        assert_eq!(
            expand(0x8082),
            Op::Jalr {
                rd: 0,
                rs1: RA,
                offset: 0
            }
        );
        assert_eq!(
            expand(0x9502),
            Op::Jalr {
                rd: RA,
                rs1: 10,
                offset: 0
            }
        );
        assert_eq!(expand(0x9002), Op::Ebreak);
    }

    #[test]
    fn double_precision_loads_and_stores() {
        // c.fld fs0, 8(a0) and c.fsd fs0, 8(a0)
        assert_eq!(
            expand(0x2500),
            Op::FpLoad {
                double: true,
                rd: 8,
                rs1: 10,
                offset: 8
            }
        );
        assert_eq!(
            expand(0xa500),
            Op::FpStore {
                double: true,
                rs1: 10,
                rs2: 8,
                offset: 8
            }
        );
        // c.fldsp f0, 0(sp) is legal, unlike c.ldsp x0.
        assert_eq!(
            expand(0x2002),
            Op::FpLoad {
                double: true,
                rd: 0,
                rs1: SP,
                offset: 0
            }
        );
        // c.fsdsp fa0, 16(sp)
        assert_eq!(
            expand(0xa82a),
            Op::FpStore {
                double: true,
                rs1: SP,
                rs2: 10,
                offset: 16
            }
        );
    }

    #[test]
    fn reserved_forms_are_illegal() {
        assert_eq!(expand(0x0000), Op::Illegal); // all zeros
        assert_eq!(expand(0x0001 | 0x2000), Op::Illegal); // c.addiw x0
        assert_eq!(expand(0x6101), Op::Illegal); // c.addi16sp 0
        assert_eq!(expand(0x8002), Op::Illegal); // c.jr x0
    }
}
