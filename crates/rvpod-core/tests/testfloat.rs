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
//! `RVPOD_REQUIRE_TESTFLOAT` is set, as it is in CI.
//!
//! The nightly workflow goes further, with these variables:
//!
//! - `TESTFLOAT_LEVEL=2` runs `TestFloat`'s level 2 for every operation but
//!   the fused multiply-adds: about a billion cases. Level 2 of a
//!   three-operand operation is far out of reach (1.8 × 10¹¹ cases for one
//!   `f64_mulAdd` mode, days of CPU time), and `testfloat_gen` cannot sample
//!   it, so those rows stay at level 1.
//! - `TESTFLOAT_SEED=N` seeds the generator's pseudo-random operands (the
//!   default is 1, as `testfloat_gen`'s is), so each night tries new ones.
//!   Every mismatch printed names its level and seed, so it can be
//!   reproduced.
//! - `TESTFLOAT_FMA_SEEDS=K` runs the fused multiply-add rows once for each of
//!   the K seeds from `TESTFLOAT_SEED` on. Most of their level-1 cases have a
//!   random operand, so each seed is mostly new cases.
//! - `TESTFLOAT_SHARD=K/N` checks only every Nth (function, mode, seed) job,
//!   starting from the Kth (counting from 0), so N runners can share a run.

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

/// What the environment asks for (see the module documentation).
struct Settings {
    level: u8,
    seed: u64,
    fma_seeds: u64,
    shard: Shard,
}

impl Settings {
    fn from_env() -> Self {
        fn var<T: std::str::FromStr>(name: &str, default: T, valid: impl Fn(&T) -> bool) -> T {
            match std::env::var(name) {
                Err(_) => default,
                Ok(text) => text
                    .trim()
                    .parse()
                    .ok()
                    .filter(valid)
                    .unwrap_or_else(|| panic!("{name}={text} is not valid")),
            }
        }
        let shard = std::env::var("TESTFLOAT_SHARD").map_or(Shard::ALL, |text| {
            Shard::parse(&text)
                .unwrap_or_else(|| panic!("TESTFLOAT_SHARD={text}: expected K/N with K < N"))
        });
        Self {
            level: var("TESTFLOAT_LEVEL", 1, |&l| l == 1 || l == 2),
            seed: var("TESTFLOAT_SEED", 1, |_| true),
            fma_seeds: var("TESTFLOAT_FMA_SEEDS", 1, |&k| k >= 1),
            shard,
        }
    }
}

/// One run of the generator: a row in one rounding mode, at a level, with a
/// seed.
#[derive(Clone, Copy)]
struct Job {
    row: usize,
    mode: &'static str,
    rm: Rounding,
    level: u8,
    seed: u64,
}

/// Every job the settings ask for, before sharding: each row in each mode
/// it needs, the fused multiply-adds once per seed and at level 1.
fn jobs(rows: &[Row], settings: &Settings) -> Vec<Job> {
    let mut jobs = Vec::new();
    for (row, r) in rows.iter().enumerate() {
        let modes: &[(&str, Rounding)] = match r.kind {
            Kind::Rounded => &MODES,
            Kind::Exact => &MODES[..1],
        };
        let fma = r.generator.ends_with("_mulAdd");
        let (level, seeds) = if fma {
            (1, settings.fma_seeds)
        } else {
            (settings.level, 1)
        };
        for seed in settings.seed..settings.seed + seeds {
            for &(mode, rm) in modes {
                jobs.push(Job {
                    row,
                    mode,
                    rm,
                    level,
                    seed,
                });
            }
        }
    }
    jobs
}

/// Which share of the jobs this run checks: those whose index is `index`
/// modulo `count`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shard {
    index: usize,
    count: usize,
}

impl Shard {
    const ALL: Self = Self { index: 0, count: 1 };

    /// Parses `K/N`, with `K < N`.
    fn parse(text: &str) -> Option<Self> {
        let (index, count) = text.split_once('/')?;
        let (index, count) = (index.trim().parse().ok()?, count.trim().parse().ok()?);
        (index < count).then_some(Self { index, count })
    }

    fn includes(self, job: usize) -> bool {
        job % self.count == self.index
    }
}

/// Runs the generator for one job and checks every case.
fn check(generator: &Path, row: &Row, job: Job) -> Outcome {
    let Job {
        mode,
        rm,
        level,
        seed,
        ..
    } = job;
    let mut child = Command::new(generator)
        .args(["-level", &level.to_string(), "-seed", &seed.to_string()])
        .args([&format!("-r{mode}"), "-tininessafter"])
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
                    "{} -r{mode} -level {level} -seed {seed}: {operands:?} → \
                     {got:0w$X} flags {got_flags:02X}, expected {result} flags {flags}",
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
    let settings = Settings::from_env();
    let rows = rows();
    let shard = settings.shard;
    let jobs: Vec<Job> = jobs(&rows, &settings)
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| shard.includes(i))
        .map(|(_, job)| job)
        .collect();

    // A fixed pool of workers takes jobs in order until none are left.
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, usize::from);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(jobs.len()) {
            scope.spawn(|| {
                while let Some(&job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let outcome = check(&generator, &rows[job.row], job);
                    results.lock().expect("lock").push((job.row, outcome));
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
    eprintln!(
        "testfloat level {} seed {} (fused multiply-adds: level 1, {} seeds) shard {}/{}: \
         {} jobs, {total} cases on {workers} threads",
        settings.level,
        settings.seed,
        settings.fma_seeds,
        shard.index,
        shard.count,
        jobs.len()
    );
    assert!(failed.is_empty(), "failures in {failed:?}");
}

#[test]
fn shards_split_the_pairs_between_them() {
    assert_eq!(Shard::parse("2/5"), Some(Shard { index: 2, count: 5 }));
    for bad in ["5/5", "1", "a/2", "1/0", ""] {
        assert_eq!(Shard::parse(bad), None, "{bad}");
    }
    // Every job is in exactly one shard.
    let shards: Vec<Shard> = (0..3).map(|index| Shard { index, count: 3 }).collect();
    for job in 0..20 {
        assert_eq!(shards.iter().filter(|s| s.includes(job)).count(), 1);
    }
    assert!((0..20).all(|job| Shard::ALL.includes(job)));
}

#[test]
fn fused_multiply_adds_repeat_per_seed_and_stay_at_level_1() {
    let rows = rows();
    let settings = Settings {
        level: 2,
        seed: 7,
        fma_seeds: 3,
        shard: Shard::ALL,
    };
    let jobs = jobs(&rows, &settings);
    let fma = |job: &&Job| rows[job.row].generator.ends_with("_mulAdd");
    let (fmas, others): (Vec<&Job>, Vec<&Job>) = jobs.iter().partition(|j| fma(j));
    // Eight rows (four per format) in five modes, three seeds each.
    assert_eq!(fmas.len(), 8 * 5 * 3);
    assert!(
        fmas.iter()
            .all(|j| j.level == 1 && (7..10).contains(&j.seed))
    );
    assert!(others.iter().all(|j| j.level == 2 && j.seed == 7));
}
