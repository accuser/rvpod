//! Conformance harness for the `riscv-tests` ISA suites.
//!
//! Build the suites first with `scripts/build-riscv-tests.sh`, which writes
//! the test ELFs to `target/riscv-tests/`. Set `RVPOD_RISCV_TESTS_DIR` to use
//! another directory. If the directory is missing the harness prints a note
//! and passes, so `cargo test` works on machines without a RISC-V toolchain;
//! CI always builds the suites.
//!
//! `riscv-tests.pass` lists the tests that must pass. The harness fails if
//! any of them fails, and reports tests that pass but are not yet listed so
//! they can be added: the list only ever grows.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use rvpod_core::Stop;
use rvpod_machine::{Machine, Outcome};

const RAM_SIZE: usize = 16 << 20;
const MAX_STEPS: u64 = 5_000_000;

fn tests_dir() -> PathBuf {
    std::env::var_os("RVPOD_RISCV_TESTS_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/riscv-tests"),
        PathBuf::from,
    )
}

fn expected_passes() -> BTreeSet<String> {
    include_str!("riscv-tests.pass")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect()
}

fn describe(outcome: Outcome) -> String {
    match outcome {
        Outcome::Exited { code: 0 } => "pass".into(),
        Outcome::Exited { code } => format!("failed test case {code}"),
        Outcome::UnsupportedHostCall { value } => format!("unsupported HTIF call {value:#x}"),
        Outcome::Stopped(stop) => format!("{stop:x?}"),
        Outcome::StepLimit => format!("no result after {MAX_STEPS} instructions"),
    }
}

#[test]
fn riscv_tests() {
    let dir = tests_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        eprintln!(
            "skipping: no riscv-tests at {} (run scripts/build-riscv-tests.sh)",
            dir.display()
        );
        return;
    };

    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        // Test binaries have no extension; skip `.dump` disassembly and the like.
        .filter(|name| name.starts_with("rv64") && !name.contains('.'))
        .collect();
    names.sort();
    assert!(
        !names.is_empty(),
        "{} contains no riscv-tests binaries",
        dir.display()
    );

    let expected = expected_passes();
    let mut passed = BTreeSet::new();
    let mut regressions = Vec::new();
    let mut blockers: BTreeMap<String, usize> = BTreeMap::new();

    for name in &names {
        let image = fs::read(dir.join(name)).expect("readable test binary");
        let mut machine = Machine::new(RAM_SIZE);
        let outcome = match machine.load_elf(&image) {
            Ok(()) => machine.run(MAX_STEPS, |_| {}),
            Err(e) => panic!("{name}: {e}"),
        };

        if let Outcome::Stopped(Stop::Unimplemented { raw, len, .. }) = outcome {
            let key = if len == 2 {
                format!("compressed, quadrant {}", raw & 0b11)
            } else {
                format!("opcode {:#04x}", raw & 0x7f)
            };
            *blockers.entry(key).or_insert(0) += 1;
        }

        if outcome == (Outcome::Exited { code: 0 }) {
            passed.insert(name.clone());
        } else if expected.contains(name) {
            regressions.push(format!("{name}: {}", describe(outcome)));
        }
    }

    let missing: Vec<_> = expected
        .iter()
        .filter(|name| !names.contains(name))
        .collect();
    let newly_passing: Vec<_> = passed.difference(&expected).collect();

    eprintln!("riscv-tests: {} of {} pass", passed.len(), names.len());
    if !blockers.is_empty() {
        eprintln!("first unimplemented instruction, by major opcode:");
        for (key, count) in &blockers {
            eprintln!("  {key}: {count} tests");
        }
    }
    if !newly_passing.is_empty() {
        eprintln!("now passing, add to crates/rvpod-machine/tests/riscv-tests.pass:");
        for name in &newly_passing {
            eprintln!("  {name}");
        }
    }

    assert!(
        missing.is_empty(),
        "expected tests not found in {}: {missing:?}",
        dir.display()
    );
    assert!(
        regressions.is_empty(),
        "expected-pass tests failed:\n  {}",
        regressions.join("\n  ")
    );
}
