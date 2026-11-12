//! End-to-end check that a machine fetches from RAM, executes and stops.
//!
//! The program is hand-encoded rather than assembled, so this test needs no
//! RISC-V toolchain and runs unchanged under `wasm32-wasip1`.

use rvpod_core::Stop;
use rvpod_machine::{Machine, Outcome, RAM_BASE};

fn lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0b011_0111
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0b001_0011
}

const EBREAK: u32 = 0x0010_0073;

fn program(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn builds_constants_with_lui_and_addi() {
    let mut machine = Machine::new(4096);
    machine.hart.ebreak_halts = true;
    machine
        .load_raw(
            RAM_BASE,
            &program(&[
                lui(10, 0x12345),    // a0 = 0x12345000
                addi(10, 10, 0x678), // a0 = 0x12345678
                addi(11, 0, -1),     // a1 = -1
                lui(12, 0x80000),    // a2 = 0xffffffff80000000
                addi(13, 12, -2048), // a3 = a2 - 2048
                EBREAK,
            ]),
        )
        .unwrap();

    let mut trace = Vec::new();
    let outcome = machine.run(100, |retired| trace.push(retired.to_string()));

    assert_eq!(
        outcome,
        Outcome::Stopped(Stop::Breakpoint { pc: RAM_BASE + 20 })
    );
    assert_eq!(machine.hart.x[10], 0x1234_5678);
    assert_eq!(machine.hart.x[11], u64::MAX);
    assert_eq!(machine.hart.x[12], 0xffff_ffff_8000_0000);
    assert_eq!(machine.hart.x[13], 0xffff_ffff_7fff_f800);
    assert_eq!(machine.hart.instret, 5);
    assert_eq!(trace.len(), 5);
    assert_eq!(
        trace[1],
        "core   0: 3 0x0000000080000004 (0x67850513) x10 0x0000000012345678"
    );
}

#[test]
fn step_limit_is_reported() {
    let mut machine = Machine::new(4096);
    machine
        .load_raw(RAM_BASE, &program(&[addi(5, 5, 1); 8]))
        .unwrap();
    assert_eq!(machine.run(3, |_| {}), Outcome::StepLimit);
    assert_eq!(machine.hart.x[5], 3);
}
