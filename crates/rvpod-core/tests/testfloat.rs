//! Berkeley `TestFloat` conformance for the soft-float layer ([`rvpod_core::fpu`]).
//!
//! `scripts/build-testfloat.sh` builds `testfloat_gen` with `SoftFloat`'s
//! RISC-V specialisation. For every operation the F and D extensions need,
//! and every rounding mode, this test generates `TestFloat`'s level-1 cases
//! (operands, expected result and expected flags) and checks each one. The
//! (function, mode) pairs are independent and run in parallel.
//!
//! `TestFloat` has no negated fused multiply-adds, so `FMSUB`, `FNMSUB` and
//! `FNMADD` are checked against the `mulAdd` vectors with operand signs
//! flipped so the exact result is unchanged: `FMSUB(a, b, −c)`,
//! `FNMSUB(−a, b, c)` and `FNMADD(−a, b, −c)` all equal `a × b + c`, signed
//! zeros and flags included, in every rounding mode.
//!
//! The test runs only in release builds (`cargo test --release -p rvpod-core
//! --test testfloat`); level 1 is about 250 million cases, five minutes of
//! CPU time spread across every core. Without the generator it is skipped, unless
//! `RVPOD_REQUIRE_TESTFLOAT` is set, as it is in CI. `TESTFLOAT_LEVEL=2` runs
//! the much longer level-2 suite.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rvpod_core::fpu::{self, Double, Format, Int, Rounding, Single};

/// How many mismatches to print per function and mode before summarising.
const SHOW: usize = 5;

#[derive(Clone, Copy)]
enum Kind {
    /// Rounds, so is run in every mode.
    Rounded,
    /// Exact or rounding-independent (comparisons, widening): one mode.
    Exact,
}

type Case = fn(&[u64], Rounding) -> (u64, u8);

/// One row: a label, the `TestFloat` function whose vectors it checks, and
/// how to compute the result under test.
struct Row {
    label: &'static str,
    generator: &'static str,
    kind: Kind,
    case: Case,
}

fn bool_result((r, f): (bool, u8)) -> (u64, u8) {
    (u64::from(r), f)
}

const S: u64 = Single::SIGN;
const D: u64 = Double::SIGN;

#[allow(clippy::too_many_lines)] // a table, one row per function
fn rows() -> Vec<Row> {
    use Kind::{Exact, Rounded};
    let row = |label, kind, case| Row {
        label,
        generator: label,
        kind,
        case,
    };
    let fma = |label, generator, case| Row {
        label,
        generator,
        kind: Rounded,
        case,
    };
    vec![
        row("f32_add", Rounded, |o, rm| {
            fpu::add::<Single>(o[0], o[1], rm)
        }),
        row("f32_sub", Rounded, |o, rm| {
            fpu::sub::<Single>(o[0], o[1], rm)
        }),
        row("f32_mul", Rounded, |o, rm| {
            fpu::mul::<Single>(o[0], o[1], rm)
        }),
        row("f32_div", Rounded, |o, rm| {
            fpu::div::<Single>(o[0], o[1], rm)
        }),
        row("f32_sqrt", Rounded, |o, rm| fpu::sqrt::<Single>(o[0], rm)),
        fma("f32_mulAdd", "f32_mulAdd", |o, rm| {
            fpu::mul_add::<Single>(o[0], o[1], o[2], false, false, rm)
        }),
        fma("f32 FMSUB", "f32_mulAdd", |o, rm| {
            fpu::mul_add::<Single>(o[0], o[1], o[2] ^ S, false, true, rm)
        }),
        fma("f32 FNMSUB", "f32_mulAdd", |o, rm| {
            fpu::mul_add::<Single>(o[0] ^ S, o[1], o[2], true, false, rm)
        }),
        fma("f32 FNMADD", "f32_mulAdd", |o, rm| {
            fpu::mul_add::<Single>(o[0] ^ S, o[1], o[2] ^ S, true, true, rm)
        }),
        row("f64_add", Rounded, |o, rm| {
            fpu::add::<Double>(o[0], o[1], rm)
        }),
        row("f64_sub", Rounded, |o, rm| {
            fpu::sub::<Double>(o[0], o[1], rm)
        }),
        row("f64_mul", Rounded, |o, rm| {
            fpu::mul::<Double>(o[0], o[1], rm)
        }),
        row("f64_div", Rounded, |o, rm| {
            fpu::div::<Double>(o[0], o[1], rm)
        }),
        row("f64_sqrt", Rounded, |o, rm| fpu::sqrt::<Double>(o[0], rm)),
        fma("f64_mulAdd", "f64_mulAdd", |o, rm| {
            fpu::mul_add::<Double>(o[0], o[1], o[2], false, false, rm)
        }),
        fma("f64 FMSUB", "f64_mulAdd", |o, rm| {
            fpu::mul_add::<Double>(o[0], o[1], o[2] ^ D, false, true, rm)
        }),
        fma("f64 FNMSUB", "f64_mulAdd", |o, rm| {
            fpu::mul_add::<Double>(o[0] ^ D, o[1], o[2], true, false, rm)
        }),
        fma("f64 FNMADD", "f64_mulAdd", |o, rm| {
            fpu::mul_add::<Double>(o[0] ^ D, o[1], o[2] ^ D, true, true, rm)
        }),
        row("f32_eq", Exact, |o, _| {
            bool_result(fpu::eq::<Single>(o[0], o[1]))
        }),
        row("f32_lt", Exact, |o, _| {
            bool_result(fpu::lt::<Single>(o[0], o[1]))
        }),
        row("f32_le", Exact, |o, _| {
            bool_result(fpu::le::<Single>(o[0], o[1]))
        }),
        row("f64_eq", Exact, |o, _| {
            bool_result(fpu::eq::<Double>(o[0], o[1]))
        }),
        row("f64_lt", Exact, |o, _| {
            bool_result(fpu::lt::<Double>(o[0], o[1]))
        }),
        row("f64_le", Exact, |o, _| {
            bool_result(fpu::le::<Double>(o[0], o[1]))
        }),
        row("f32_to_f64", Exact, |o, rm| {
            fpu::convert::<Single, Double>(o[0], rm)
        }),
        row("f64_to_f32", Rounded, |o, rm| {
            fpu::convert::<Double, Single>(o[0], rm)
        }),
        row("f32_to_i32", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::I32, rm)
        }),
        row("f32_to_ui32", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::U32, rm)
        }),
        row("f32_to_i64", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::I64, rm)
        }),
        row("f32_to_ui64", Rounded, |o, rm| {
            fpu::to_int::<Single>(o[0], Int::U64, rm)
        }),
        row("f64_to_i32", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::I32, rm)
        }),
        row("f64_to_ui32", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::U32, rm)
        }),
        row("f64_to_i64", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::I64, rm)
        }),
        row("f64_to_ui64", Rounded, |o, rm| {
            fpu::to_int::<Double>(o[0], Int::U64, rm)
        }),
        row("i32_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::I32, rm)
        }),
        row("ui32_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::U32, rm)
        }),
        row("i64_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::I64, rm)
        }),
        row("ui64_to_f32", Rounded, |o, rm| {
            fpu::from_int::<Single>(o[0], Int::U64, rm)
        }),
        row("i32_to_f64", Exact, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::I32, rm)
        }),
        row("ui32_to_f64", Exact, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::U32, rm)
        }),
        row("i64_to_f64", Rounded, |o, rm| {
            fpu::from_int::<Double>(o[0], Int::I64, rm)
        }),
        row("ui64_to_f64", Rounded, |o, rm| {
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

/// What checking one row in one rounding mode found.
struct Outcome {
    cases: u64,
    failures: u64,
    /// The first few mismatches, ready to print.
    samples: Vec<String>,
}

/// Runs the generator for one row and mode and checks every case.
fn check(generator: &Path, level: &str, row: &Row, mode: &str, rm: Rounding) -> Outcome {
    let mut child = Command::new(generator)
        .args(["-level", level, &format!("-r{mode}"), "-tininessafter"])
        .args(row.generator.contains("_to_").then_some("-exact"))
        .arg(row.generator)
        .stdout(Stdio::piped())
        .spawn()
        .expect("run testfloat_gen");
    let out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut outcome = Outcome {
        cases: 0,
        failures: 0,
        samples: Vec::new(),
    };
    for line in out.lines() {
        let line = line.expect("read testfloat_gen output");
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [operands @ .., result, flags] = fields.as_slice() else {
            panic!("malformed line: {line}");
        };
        let parse = |s: &str| u64::from_str_radix(s, 16).expect("hex");
        let ops: Vec<u64> = operands.iter().map(|s| parse(s)).collect();
        let (want, want_flags) = (parse(result), parse(flags) as u8);
        let (got, got_flags) = (row.case)(&ops, rm);
        let got = got & mask(result.len());
        outcome.cases += 1;
        if got != want || got_flags != want_flags {
            outcome.failures += 1;
            if outcome.samples.len() < SHOW {
                outcome.samples.push(format!(
                    "{} -r{mode}: {operands:?} → {got:0w$X} flags {got_flags:02X}, \
                     expected {result} flags {flags}",
                    row.label,
                    w = result.len()
                ));
            }
        }
    }
    assert!(
        child.wait().expect("wait").success(),
        "testfloat_gen failed"
    );
    outcome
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

    let rows = rows();
    let jobs: Vec<(usize, &str, Rounding)> = rows
        .iter()
        .enumerate()
        .flat_map(|(i, row)| {
            let modes: &[(&str, Rounding)] = match row.kind {
                Kind::Rounded => &MODES,
                Kind::Exact => &MODES[..1],
            };
            modes.iter().map(move |&(mode, rm)| (i, mode, rm))
        })
        .collect();

    // A fixed pool of workers takes jobs in order until none are left.
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, usize::from);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(jobs.len()) {
            scope.spawn(|| {
                while let Some(&(i, mode, rm)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let outcome = check(&generator, &level, &rows[i], mode, rm);
                    results.lock().expect("lock").push((i, outcome));
                }
            });
        }
    });

    let mut results = results.into_inner().expect("lock");
    results.sort_by_key(|(i, _)| *i);
    let mut total = 0;
    let mut failed = Vec::new();
    for (i, outcome) in &results {
        total += outcome.cases;
        for sample in &outcome.samples {
            eprintln!("{sample}");
        }
        if outcome.failures > 0 {
            eprintln!("{}: {} failures", rows[*i].label, outcome.failures);
            failed.push(rows[*i].label);
        }
    }
    failed.dedup();
    eprintln!("testfloat level {level}: {total} cases on {workers} threads");
    assert!(failed.is_empty(), "failures in {failed:?}");
}
