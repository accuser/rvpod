//! Instruction decoding.
//!
//! `decode` turns a raw instruction into an [`Op`] with its operands already
//! extracted and immediates sign-extended, so execution never touches
//! instruction bits. In phase 1 decoded ops will be cached per physical page.

/// A decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `LUI rd, imm` — `imm` is already shifted left by 12 and sign-extended.
    Lui { rd: u8, imm: i64 },
    /// `ADDI rd, rs1, imm`
    Addi { rd: u8, rs1: u8, imm: i64 },
    /// `EBREAK`
    Ebreak,
    /// A valid-looking encoding that this phase does not implement yet.
    Unimplemented,
}

/// A decoded instruction and its length in bytes (2 or 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub op: Op,
    pub len: u8,
}

const OPCODE_LUI: u32 = 0b011_0111;
const OPCODE_OP_IMM: u32 = 0b001_0011;
const OPCODE_SYSTEM: u32 = 0b111_0011;

const RAW_EBREAK: u32 = 0x0010_0073;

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
    if !is_32bit(raw as u16) {
        // The C extension arrives in phase 1.
        return Decoded {
            op: Op::Unimplemented,
            len: 2,
        };
    }

    let op = match raw & 0x7f {
        OPCODE_LUI => Op::Lui {
            rd: rd(raw),
            imm: imm_u(raw),
        },
        OPCODE_OP_IMM if funct3(raw) == 0b000 => Op::Addi {
            rd: rd(raw),
            rs1: rs1(raw),
            imm: imm_i(raw),
        },
        OPCODE_SYSTEM if raw == RAW_EBREAK => Op::Ebreak,
        _ => Op::Unimplemented,
    };
    Decoded { op, len: 4 }
}

const fn rd(raw: u32) -> u8 {
    ((raw >> 7) & 0x1f) as u8
}

const fn rs1(raw: u32) -> u8 {
    ((raw >> 15) & 0x1f) as u8
}

const fn funct3(raw: u32) -> u32 {
    (raw >> 12) & 0b111
}

/// I-type immediate: bits 31:20, sign-extended.
const fn imm_i(raw: u32) -> i64 {
    ((raw as i32) >> 20) as i64
}

/// U-type immediate: bits 31:12 in place, sign-extended to 64 bits.
const fn imm_u(raw: u32) -> i64 {
    ((raw & 0xffff_f000) as i32) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_lui_with_sign_extension() {
        // lui a0, 0x80000
        assert_eq!(
            decode(0x8000_0537).op,
            Op::Lui {
                rd: 10,
                imm: -0x8000_0000
            }
        );
        // lui t0, 0x12345
        assert_eq!(
            decode(0x1234_52b7).op,
            Op::Lui {
                rd: 5,
                imm: 0x1234_5000
            }
        );
    }

    #[test]
    fn decodes_addi_with_negative_immediate() {
        // addi a1, a0, -1
        assert_eq!(
            decode(0xfff5_0593).op,
            Op::Addi {
                rd: 11,
                rs1: 10,
                imm: -1
            }
        );
        // addi sp, sp, 2047
        assert_eq!(
            decode(0x7ff1_0113).op,
            Op::Addi {
                rd: 2,
                rs1: 2,
                imm: 2047
            }
        );
    }

    #[test]
    fn decodes_ebreak() {
        assert_eq!(
            decode(RAW_EBREAK),
            Decoded {
                op: Op::Ebreak,
                len: 4
            }
        );
    }

    #[test]
    fn compressed_encodings_report_two_bytes() {
        // c.nop
        assert_eq!(
            decode(0x0001),
            Decoded {
                op: Op::Unimplemented,
                len: 2
            }
        );
    }

    #[test]
    fn other_encodings_are_unimplemented() {
        // add a0, a0, a1
        assert_eq!(decode(0x00b5_0533).op, Op::Unimplemented);
        // ecall
        assert_eq!(decode(0x0000_0073).op, Op::Unimplemented);
    }
}
