//! Boots the Linux guest (Alpine's busybox and python3) and talks to its
//! shell, with a virtio-blk disk and a virtio-rng entropy source attached.
//!
//! Build the guest first with `scripts/build-linux.sh`, which writes
//! `target/linux/Image`, `target/linux/initramfs.cpio` and
//! `target/linux/test-disk.ext4`. If they are
//! missing the test prints a note and passes, so `cargo test` works without
//! a RISC-V toolchain, unless `RVPOD_REQUIRE_LINUX` is set (as CI sets it),
//! in which case a missing guest fails the test.
//!
//! Every wait has a wall-clock deadline as well as an instruction budget,
//! so a guest that stalls or idles forever fails the test instead of
//! hanging it.
//!
//! The test runs the release-mode emulator's worth of instructions, so run
//! it with `--release` (`cargo test --release -p rvpod-machine --test
//! linux_boot -- --nocapture`); in debug builds it is slow but still passes.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rvpod_devices::virtio::{Block, Entropy, MemoryDisk, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome, Reset};

const RAM_SIZE: usize = 512 << 20;
/// Enough for the kernel to boot, or Python to start, with headroom.
const STEP_BUDGET: u64 = 2_000_000_000;
const SLICE: u64 = 1_000_000;
/// Wall-clock limit for each wait. Generous for a debug build on a slow
/// runner; a release build needs a few seconds for the whole test.
const WAIT_LIMIT: Duration = Duration::from_mins(5);
const PROMPT: &str = "rvpod# ";

fn guest_dir() -> PathBuf {
    std::env::var_os("RVPOD_LINUX_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/linux"),
        PathBuf::from,
    )
}

/// A deterministic stand-in for host entropy: good enough to seed the
/// guest's generator in a test, and it keeps the run reproducible.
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

/// Runs until the console has printed `text` since the last call, or fails.
fn run_until(machine: &mut Machine, console: &mut String, text: &str) {
    let start = machine.hart.instret;
    let deadline = Instant::now() + WAIT_LIMIT;
    loop {
        if let Some(at) = console.find(text) {
            console.drain(..at + text.len());
            return;
        }
        assert!(
            machine.hart.instret - start < STEP_BUDGET && Instant::now() < deadline,
            "no {text:?} after {} instructions; console so far:\n{console}",
            machine.hart.instret - start
        );
        let outcome = machine.run(SLICE, |_| {});
        let output = String::from_utf8_lossy(&machine.console_output()).into_owned();
        print!("{output}");
        console.push_str(&output);
        match outcome {
            Outcome::StepLimit | Outcome::Idle => {}
            other => panic!("guest stopped with {other:?}; console:\n{console}"),
        }
    }
}

#[test]
fn boots_to_a_shell_and_powers_off() {
    let dir = guest_dir();
    let (Ok(kernel), Ok(initrd), Ok(disk)) = (
        fs::read(dir.join("Image")),
        fs::read(dir.join("initramfs.cpio")),
        fs::read(dir.join("test-disk.ext4")),
    ) else {
        assert!(
            std::env::var_os("RVPOD_REQUIRE_LINUX").is_none(),
            "RVPOD_REQUIRE_LINUX is set but there is no guest in {}",
            dir.display()
        );
        eprintln!(
            "skipping: no guest in {} (run scripts/build-linux.sh)",
            dir.display()
        );
        return;
    };

    let mut machine = Machine::new(RAM_SIZE);
    machine
        .add_virtio(Box::new(Block::new(
            Box::new(MemoryDisk(disk)),
            false,
            "test",
        )))
        .unwrap();
    machine
        .add_virtio(Box::new(Rng::new(Box::new(Counter(1)))))
        .unwrap();
    machine
        .boot_linux(&LinuxImage {
            kernel: &kernel,
            initrd: Some(&initrd),
            cmdline: "console=ttyS0 earlycon=sbi",
        })
        .expect("guest images load");

    let mut console = String::new();
    run_until(&mut machine, &mut console, "rvpod: init running on Linux");
    run_until(&mut machine, &mut console, PROMPT);

    machine.console_input(b"echo hello from rvpod\n");
    // The tty echoes the command line, so match the output line itself.
    run_until(&mut machine, &mut console, "\nhello from rvpod");
    run_until(&mut machine, &mut console, PROMPT);

    machine.console_input(b"cat /proc/cpuinfo\n");
    run_until(&mut machine, &mut console, "rv64imafdc");
    run_until(&mut machine, &mut console, PROMPT);

    // Hard-float userland: Python's float formatting and maths exercise the
    // F and D extensions end to end.
    machine.console_input(
        b"python3 -c 'import math; print(\"py\", math.fsum([0.1] * 10), 2 ** 0.5)'\n",
    );
    run_until(&mut machine, &mut console, "\npy 1.0 1.4142135623730951");
    run_until(&mut machine, &mut console, PROMPT);

    // virtio-rng feeds the kernel's hardware RNG.
    machine.console_input(b"cat /sys/class/misc/hw_random/rng_current\n");
    run_until(&mut machine, &mut console, "\nvirtio_rng.0");
    run_until(&mut machine, &mut console, PROMPT);

    // virtio-blk: read the ext4 disk, write to it, and read the write back
    // after a remount, so it went through the device and not just the cache.
    machine.console_input(b"mount /dev/vda /mnt && cat /mnt/hello.txt\n");
    run_until(&mut machine, &mut console, "\nhello from the disk");
    run_until(&mut machine, &mut console, PROMPT);
    machine.console_input(
        b"echo written > /mnt/new.txt && umount /mnt && mount -o ro /dev/vda /mnt && cat /mnt/new.txt\n",
    );
    run_until(&mut machine, &mut console, "\nwritten");
    run_until(&mut machine, &mut console, PROMPT);

    machine.console_input(b"poweroff -f\n");
    let deadline = Instant::now() + WAIT_LIMIT;
    let outcome = loop {
        assert!(Instant::now() < deadline, "no shutdown after poweroff");
        match machine.run(SLICE, |_| {}) {
            Outcome::StepLimit | Outcome::Idle => {}
            other => break other,
        }
    };
    print!("{}", String::from_utf8_lossy(&machine.console_output()));
    assert_eq!(outcome, Outcome::Reset(Reset::Shutdown));
}
