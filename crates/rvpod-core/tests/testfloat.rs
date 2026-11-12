//! Berkeley `TestFloat` conformance for the soft-float layer ([`rvpod_core::fpu`]).
//!
//! `scripts/build-testfloat.sh` builds `testfloat_gen` with `SoftFloat`'s
//! RISC-V specialisation. For every operation the F and D extensions need,
//! and every rounding mode, this test generates `TestFloat`'s level-1 cases
//! (operands, expected result and expected flags) and checks each one.
//!
//! The test runs only in release builds (`cargo test --release -p rvpod-core
//! --test testfloat`), taking about half a minute for level 1's 63 million
//! cases. Without the generator it is skipped, unless `RVPOD_REQUIRE_TESTFLOAT`
//! is set, as it is in CI. `TESTFLOAT_LEVEL=2` runs the much longer level-2
//! suite.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rvpod_core::fpu::{self, Double, Int, Rounding, Single};

/// How many mismatches to print per function before summarising.
const SHOW: usize = 5;

#[derive(Clone, Copy)]
enum Kind {
    /// Rounds, so is run in every mode.
    Rounded,
    /// Exact or rounding-independent (comparisons, widening): one mode.
    Exact,
}

type Case = fn(&[u64], Rounding) -> (u64, u8);

fn bool_result((r, f): (bool, u8)) -> (u64, u8) {
    (u64::from(r), f)
}

#[allow(clippy::too_many_lines)] // a table, one row per function
fn cases() -> Vec<(&'static str, Kind, Case)> {
    use Kind::{Exact, Rounded};
    vec![
        ("f32_add", Rounded, |o, rm| {
            fpu::add::<Single>(o[0], o[1], rm)
        }),
        ("f32_sub", Rounded, |o, rm| {
            fpu::sub::<Single>(o[0], o[1], rm)
        }),
        ("f32_mul", Rounded, |o, rm| {
            fpu::mul::<Single>(o[0], o[1], rm)
        }),
        ("f32_div", Rounded, |o, rm| {
            fpu::div::<Single>(o[0], o[1], rm)
        }),
        ("f32_sqrt", Rounded, |o, rm| fpu::sqrt::<Single>(o[0], rm)),
        ("f32_mulAdd", Rounded, |o, rm| {
            fpu::mul_add::<Single>(o[0], o[1], o[2], false, false, rm)
        }),
        ("f64_add", Rounded, |o, rm| {
            fpu::add::<Double>(o[0], o[1], rm)
        }),
        ("f64_sub", Rounded, |o, rm| {
            fpu::sub::<Double>(o[0], o[1], rm)
        }),
        ("f64_mul", Rounded, |o, rm| {
            fpu::mul::<Double>(o[0], o[1], rm)
        }),
        ("f64_div", Rounded, |o, rm| {
            fpu::div::<Double>(o[0], o[1], rm)
        }),
        ("f64_sqrt", Rounded, |o, rm| fpu::sqrt::<Double>(o[0], rm)),
        ("f64_mulAdd", Rounded, |o, rm| {
            fpu::mul_add::<Double>(o[0], o[1], o[2], false, false, rm)
        }),
        ("f32_eq", Exact, |o, _| {
            bool_result(fpu::eq::<Single>(o[0], o[1]))
        }),
        ("f32_lt", Exact, |o, _| {
            bool_result(fpu::lt::<Single>(o[0], o[1]))
        }),
        ("f32_le", Exact, |o, _| {
            bool_result(fpu::le::<Single>(o[0], o[1]))
        }),
        ("f64_eq", Exact, |o, _| {
            bool_result(fpu::eq::<Double>(o[0], o[1]))
        }),
        ("f64_lt", Exact, |o, _| {
            bool_result(fpu::lt::<Double>(o[0], o[1]))
        }),
        ("f64_le", Exact, |o, _| {
            bool_result(fpu::le::<Double>(o[0], o[1]))
        }),
        ("f32_to_f64", Exact, |o, rm| {
            fpu::convert::<Single, Double>(o[0], rm)
        }),
        ("f64_to_f32", Rounded, |o, rm| {
            fpu::convert::<Double, Single>(o[0], rm)
        }),
        ("f32_to_i32", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::I32, rm)
        }),
        ("f32_to_ui32", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::U32, rm)
        }),
        ("f32_to_i64", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::I64, rm)
        }),
        ("f32_to_ui64", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::U64, rm)
        }),
        ("f64_to_i32", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::I32, rm)
        }),
        ("f64_to_ui32", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::U32, rm)
        }),
        ("f64_to_i64", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::I64, rm)
        }),
        ("f64_to_ui64", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::U64, rm)
        }),
        ("i32_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::I32, rm)
        }),
        ("ui32_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::U32, rm)
        }),
        ("i64_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::I64, rm)
        }),
        ("ui64_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::U64, rm)
        }),
        ("i32_to_f64", Exact, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::I32, rm)
        }),
        ("ui32_to_f64", Exact, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::U32, rm)
        }),
        ("i64_to_f64", Rounded, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::I64, rm)
        }),
        ("ui64_to_f64", Rounded, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::U64, rm)
        }),
    ]
}

const MODES: [(&str, Rounding); 5] = [
    ("near_even", Rounding::NearestEven),
    ("minMag", Rounding::TowardZero),
    ("min", Rounding::Down),
    ("max", Rounding::Up),
    ("near_maxMag", Rounding::NearestMaxMagnitude),
];

fn generator() -> Option<PathBuf> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/testfloat/testfloat_gen");
    path.exists().then_some(path)
}

/// The width in bits of a result written as `digits` hex digits; results
/// narrower than 64 bits are compared on their low bits only (32-bit
/// integer results are sign-extended in `rd`).
fn mask(digits: usize) -> u64 {
    if digits >= 16 {
        u64::MAX
    } else {
        (1 << (4 * digits)) - 1
    }
}

#[test]
fn testfloat() {
    // A wasm build cannot spawn the generator.
    if cfg!(target_family = "wasm") {
        return;
    }
    // Tens of millions of cases take minutes unoptimised.
    if cfg!(debug_assertions) {
        assert!(
            std::env::var_os("RVPOD_REQUIRE_TESTFLOAT").is_none(),
            "RVPOD_REQUIRE_TESTFLOAT is set: run this test with --release"
        );
        eprintln!("skipping: run with --release (cargo test --release --test testfloat)");
        return;
    }
    let Some(generator) = generator() else {
        assert!(
            std::env::var_os("RVPOD_REQUIRE_TESTFLOAT").is_none(),
            "RVPOD_REQUIRE_TESTFLOAT is set but testfloat_gen is missing; \
             run scripts/build-testfloat.sh"
        );
        eprintln!("skipping: testfloat_gen not built (run scripts/build-testfloat.sh)");
        return;
    };
    let level = std::env::var("TESTFLOAT_LEVEL").unwrap_or_else(|_| "1".into());

    let mut total = 0u64;
    let mut failed_functions = Vec::new();
    for (name, kind, case) in cases() {
        let modes: &[(&str, Rounding)] = match kind {
            Kind::Rounded => &MODES,
            Kind::Exact => &MODES[..1],
        };
        let mut failures = 0u64;
        for &(mode, rm) in modes {
            let mut child = Command::new(&generator)
                .args(["-level", &level, &format!("-r{mode}"), "-tininessafter"])
                .args(name.contains("_to_").then_some("-exact"))
                .arg(name)
                .stdout(Stdio::piped())
                .spawn()
                .expect("run testfloat_gen");
            let out = BufReader::new(child.stdout.take().expect("stdout"));
            for line in out.lines() {
                let line = line.expect("read testfloat_gen output");
                let fields: Vec<&str> = line.split_whitespace().collect();
                let [operands @ .., result, flags] = fields.as_slice() else {
                    panic!("malformed line: {line}");
                };
                let parse = |s: &str| u64::from_str_radix(s, 16).expect("hex");
                let ops: Vec<u64> = operands.iter().map(|s| parse(s)).collect();
                let (want, want_flags) = (parse(result), parse(flags) as u8);
                let (got, got_flags) = case(&ops, rm);
                let got = got & mask(result.len());
                total += 1;
                if got != want || got_flags != want_flags {
                    failures += 1;
                    if failures <= SHOW as u64 {
                        eprintln!(
                            "{name} -r{mode}: {operands:?} → {got:0w$X} flags {got_flags:02X}, \
                             expected {result} flags {flags}",
                            w = result.len()
                        );
                    }
                }
            }
            assert!(
                child.wait().expect("wait").success(),
                "testfloat_gen failed"
            );
        }
        if failures > 0 {
            eprintln!("{name}: {failures} failures");
            failed_functions.push(name);
        }
    }
    eprintln!("testfloat level {level}: {total} cases");
    assert!(
        failed_functions.is_empty(),
        "failures in {failed_functions:?}"
    );
}
