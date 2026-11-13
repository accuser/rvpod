//! The native half of the benchmark: the same boot and the same workload the
//! browsers run (`web/bench/bench.spec.ts`), on the host, for comparison.
//!
//! It boots Alpine from the root disk, waits for the prompt, then runs the
//! shell workload in `scripts/bench-workload.sh` three times, timing each.
//! "Running" MIPS is instructions retired per second spent inside
//! [`Machine::run`], which leaves out the time the guest sleeps: the
//! interpreter's own speed. Idle time is slept through, as the CLI does and
//! as the browser does, so the boot time to the prompt is comparable with
//! the browsers' warm one (there is no network to wait on here).
//!
//! It is a record, not a test of speed: it fails only if the guest does not
//! finish or answers wrongly. It does nothing unless `RVPOD_BENCH` is set,
//! because it takes minutes and wants a release build:
//!
//! ```text
//! RVPOD_BENCH=1 RVPOD_BENCH_OUT=web/bench-results \
//!     cargo test --release -p rvpod-machine --test bench -- --nocapture
//! ```
//!
//! With `RVPOD_BENCH_OUT` set, it writes `native.json` there in the shape
//! `web/bench/report.mjs` joins with the browsers' results.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rvpod_devices::virtio::{Block, Entropy, MemoryDisk, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome, TIMEBASE_HZ};

/// What the browser gives a machine on a disk.
const RAM_SIZE: usize = 256 << 20;
const SLICE: u64 = 1_000_000;
const WAIT_LIMIT: Duration = Duration::from_mins(10);
const PROMPT: &str = "rvpod# ";
const RUNS: usize = 3;
/// SHA-256 of 512 KiB of zeros, the first 16 digits: what the workload prints.
const CHECKSUM: &str = "07854d2fef297a06";

struct Counter(u64);

impl Entropy for Counter {
    fn fill(&mut self, buf: &mut [u8]) -> bool {
        for b in buf {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            *b = (self.0 >> 56) as u8;
        }
        true
    }
}

fn guest_dir() -> PathBuf {
    std::env::var_os("RVPOD_LINUX_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/linux"),
        PathBuf::from,
    )
}

/// A machine and the clocks the benchmark reads.
struct Bench {
    machine: Machine,
    console: String,
    /// Time spent inside `Machine::run`.
    busy: Duration,
}

impl Bench {
    /// Runs until the console shows `text` (counting from the last match),
    /// sleeping through the guest's idle time. Returns what was printed up
    /// to and including it.
    fn run_until(&mut self, text: &str) -> String {
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            if let Some(at) = self.console.find(text) {
                return self.console.drain(..at + text.len()).collect();
            }
            assert!(
                Instant::now() < deadline,
                "no {text:?} in time; console so far:\n{}",
                self.console
            );
            let begun = Instant::now();
            let outcome = self.machine.run(SLICE, |_| {});
            self.busy += begun.elapsed();
            self.console
                .push_str(&String::from_utf8_lossy(&self.machine.console_output()));
            match outcome {
                Outcome::StepLimit | Outcome::Idle => {}
                Outcome::Waiting { ticks } => {
                    // Sleep to the next timer deadline, as the CLI does.
                    #[allow(clippy::cast_precision_loss)] // sub-tick precision is irrelevant
                    thread::sleep(Duration::from_secs_f64(
                        ticks as f64 / f64::from(TIMEBASE_HZ),
                    ));
                    self.machine.advance_time(ticks);
                }
                other => panic!("guest stopped with {other:?}; console:\n{}", self.console),
            }
        }
    }
}

fn mips(instret: u64, busy: Duration) -> f64 {
    #[allow(clippy::cast_precision_loss)] // statistics only
    let instret = instret as f64;
    instret / busy.as_secs_f64() / 1e6
}

#[test]
fn boot_and_workload_figures() {
    if std::env::var_os("RVPOD_BENCH").is_none() {
        eprintln!(
            "skipping: set RVPOD_BENCH=1 to run the benchmark (see the module documentation)"
        );
        return;
    }
    let dir = guest_dir();
    let (Ok(kernel), Ok(rootfs)) = (
        fs::read(dir.join("Image")),
        fs::read(dir.join("rootfs.ext4")),
    ) else {
        panic!("Image and rootfs.ext4 are not both in {}", dir.display());
    };
    // The same file the browser types, so the two run the same work.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workload = fs::read_to_string(root.join("scripts/bench-workload.sh"))
        .expect("scripts/bench-workload.sh")
        .trim()
        .to_string();

    let mut machine = Machine::new(RAM_SIZE);
    machine.pace_idle = true;
    machine
        .add_virtio(Box::new(Block::new(
            Box::new(MemoryDisk(rootfs)),
            false,
            "bench",
        )))
        .unwrap();
    machine
        .add_virtio(Box::new(Rng::new(Box::new(Counter(1)))))
        .unwrap();
    machine
        .boot_linux(&LinuxImage {
            kernel: &kernel,
            initrd: None,
            cmdline: "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
        })
        .expect("guest images load");
    let mut bench = Bench {
        machine,
        console: String::new(),
        busy: Duration::ZERO,
    };

    let begun = Instant::now();
    bench.run_until(PROMPT);
    let prompt_seconds = begun.elapsed().as_secs_f64();
    let boot_instret = bench.machine.hart.instret;
    let boot_busy = bench.busy;

    let mut runs = Vec::new();
    for run in 0..RUNS {
        let (instret, busy, wall) = (bench.machine.hart.instret, bench.busy, Instant::now());
        bench
            .machine
            .console_input(format!("{workload}\n").as_bytes());
        let output = bench.run_until("\nbench-end-42");
        assert!(
            output.contains(CHECKSUM),
            "run {run}: wrong answer:\n{output}"
        );
        bench.run_until(PROMPT);
        runs.push((
            bench.machine.hart.instret - instret,
            bench.busy.checked_sub(busy).unwrap(),
            wall.elapsed(),
        ));
    }

    let mut json = String::new();
    let _ = write!(
        json,
        "{{\n  \"kind\": \"native\",\n  \"engine\": \"native\",\n  \"version\": \"rvpod-machine {}\",\n",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(
        json,
        "  \"boot\": {{ \"instret\": {boot_instret}, \"busyMs\": {:.2}, \"mips\": {:.2} }},",
        boot_busy.as_secs_f64() * 1000.0,
        mips(boot_instret, boot_busy)
    );
    let _ = write!(
        json,
        "  \"warm\": {{ \"promptSeconds\": {prompt_seconds:.3} }},\n  \"workload\": {{\n    \"command\": {workload:?},\n    \"runs\": [\n"
    );
    for (i, (instret, busy, wall)) in runs.iter().enumerate() {
        let comma = if i + 1 < runs.len() { "," } else { "" };
        let _ = writeln!(
            json,
            "      {{ \"instret\": {instret}, \"busyMs\": {:.2}, \"wallMs\": {:.2}, \"mips\": {:.2} }}{comma}",
            busy.as_secs_f64() * 1000.0,
            wall.as_secs_f64() * 1000.0,
            mips(*instret, *busy)
        );
    }
    json.push_str("    ]\n  }\n}\n");
    println!("{json}");
    if let Some(out) = std::env::var_os("RVPOD_BENCH_OUT") {
        // Relative to the repository, so the path means the same wherever cargo runs the test.
        let out = root.join(out);
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("native.json"), json).unwrap();
    }
}
