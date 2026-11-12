//! Boots the phase 2 Linux guest and talks to its shell.
//!
//! Build the guest first with `scripts/build-linux.sh`, which writes
//! `target/linux/Image` and `target/linux/initramfs.cpio`. If they are
//! missing the test prints a note and passes, so `cargo test` works without
//! a RISC-V toolchain; CI always builds them.
//!
//! The test runs the release-mode emulator's worth of instructions, so run
//! it with `--release` (`cargo test --release -p rvpod-machine --test
//! linux_boot -- --nocapture`); in debug builds it is slow but still passes.

use std::fs;
use std::path::PathBuf;

use rvpod_machine::{LinuxImage, Machine, Outcome, Reset};

const RAM_SIZE: usize = 128 << 20;
/// Enough for the kernel to boot and the shell to answer, with headroom.
const STEP_BUDGET: u64 = 500_000_000;
const SLICE: u64 = 1_000_000;
const PROMPT: &str = "rvpod# ";

fn guest_dir() -> PathBuf {
    std::env::var_os("RVPOD_LINUX_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/linux"),
        PathBuf::from,
    )
}

/// Runs until the console has printed `text` since the last call, or fails.
fn run_until(machine: &mut Machine, console: &mut String, text: &str) {
    let start = machine.hart.instret;
    loop {
        if let Some(at) = console.find(text) {
            console.drain(..at + text.len());
            return;
        }
        assert!(
            machine.hart.instret - start < STEP_BUDGET,
            "no {text:?} after {STEP_BUDGET} instructions; console so far:\n{console}"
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
    let (Ok(kernel), Ok(initrd)) = (
        fs::read(dir.join("Image")),
        fs::read(dir.join("initramfs.cpio")),
    ) else {
        eprintln!(
            "skipping: no guest in {} (run scripts/build-linux.sh)",
            dir.display()
        );
        return;
    };

    let mut machine = Machine::new(RAM_SIZE);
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
    run_until(&mut machine, &mut console, "rv64imac");
    run_until(&mut machine, &mut console, PROMPT);

    machine.console_input(b"poweroff\n");
    let outcome = loop {
        match machine.run(SLICE, |_| {}) {
            Outcome::StepLimit | Outcome::Idle => {}
            other => break other,
        }
    };
    print!("{}", String::from_utf8_lossy(&machine.console_output()));
    assert_eq!(outcome, Outcome::Reset(Reset::Shutdown));
}
