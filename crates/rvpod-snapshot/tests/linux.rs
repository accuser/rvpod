//! Snapshots of a running Linux guest: exact continuation.
//!
//! The guest boots from the initramfs with a scratch disk (behind a
//! copy-on-write layer, as the snapshot builder has it), an entropy source
//! and the agent's console. At several points, including mid-boot with an
//! interrupt pending and with console input waiting, the machine is
//! snapshotted and restored into a fresh machine; both then run the same
//! number of steps and must agree on everything: registers, CSRs, device
//! state, every byte of RAM, the disk, and the console output. Time is the
//! machine's own (one tick per step), so the comparison is exact and needs
//! no tolerance.
//!
//! Needs the guest in `target/linux/` (`scripts/build-linux.sh`); skips
//! without it unless `RVPOD_REQUIRE_LINUX` is set. Run with `--release`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvpod_devices::virtio::{Block, Entropy, MemoryDisk, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome};
use rvpod_snapshot::{DiskSlot, PureRust, Snapshot, save};
use rvpod_storage::{CowDisk, OverlayDisk, Shared};

const RAM_SIZE: usize = 512 << 20;
const DISK_ID: [u8; 32] = [0x3d; 32];
const PROMPT: &str = "rvpod# ";

/// A deterministic entropy source whose position is shared, so a restored
/// machine's source can be set to where the original's was: the source is a
/// host backend, not machine state, so a restore does not carry it.
#[derive(Clone)]
struct Sequence(Arc<AtomicU64>);

impl Entropy for Sequence {
    fn fill(&mut self, buf: &mut [u8]) -> bool {
        for b in buf {
            let n = self.0.fetch_add(1, Ordering::Relaxed);
            *b = (n.wrapping_mul(6_364_136_223_846_793_005) >> 56) as u8;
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

fn guest_files<const N: usize>(names: [&str; N]) -> Option<[Vec<u8>; N]> {
    let dir = guest_dir();
    let files: Result<Vec<_>, _> = names.iter().map(|n| fs::read(dir.join(n))).collect();
    if let Ok(files) = files {
        return files.try_into().ok();
    }
    assert!(
        std::env::var_os("RVPOD_REQUIRE_LINUX").is_none(),
        "RVPOD_REQUIRE_LINUX is set but {names:?} are not all in {}",
        dir.display()
    );
    eprintln!("skipping: {names:?} are not all in {}", dir.display());
    None
}

/// One side of the comparison: a machine with its disk and entropy.
struct Side {
    machine: Machine,
    disk: Shared<CowDisk>,
    entropy: Arc<AtomicU64>,
    console: String,
}

impl Side {
    /// A machine with the same devices in the same slots on every call;
    /// `kernel` is booted if given (a restore needs none).
    fn new(kernel: Option<(&[u8], &[u8])>, disk_image: &[u8], entropy_at: u64) -> Self {
        let disk = Shared::new(CowDisk::new(
            Box::new(MemoryDisk(disk_image.to_vec())),
            DISK_ID,
        ));
        let entropy = Arc::new(AtomicU64::new(entropy_at));
        let mut machine = Machine::new(RAM_SIZE);
        machine
            .add_virtio(Box::new(Block::new(Box::new(disk.clone()), false, "test")))
            .unwrap();
        machine
            .add_virtio(Box::new(Rng::new(Box::new(Sequence(entropy.clone())))))
            .unwrap();
        machine.add_agent_channel().unwrap();
        // The host's setting, not saved in a snapshot.
        machine.hart.sbi_in_host = true;
        if let Some((kernel, initrd)) = kernel {
            machine
                .boot_linux(&LinuxImage {
                    kernel,
                    initrd: Some(initrd),
                    cmdline: "console=ttyS0 earlycon=sbi",
                })
                .unwrap();
        }
        Self {
            machine,
            disk,
            entropy,
            console: String::new(),
        }
    }

    fn run(&mut self, steps: u64) {
        match self.machine.run(steps, |_| {}) {
            Outcome::StepLimit | Outcome::Idle => {}
            other => panic!("the guest stopped: {other:?}\n{}", self.console),
        }
        self.console
            .push_str(&String::from_utf8_lossy(&self.machine.console_output()));
    }

    fn snapshot(&self) -> Vec<u8> {
        let mut disk = self.disk.clone();
        save(
            &self.machine,
            &mut [DiskSlot {
                slot: 0,
                disk: &mut disk,
            }],
            &PureRust,
        )
        .expect("the machine is quiescent between instructions")
    }

    /// A fresh machine restored from this one's snapshot.
    fn restored(&self, disk_image: &[u8]) -> (Self, Vec<u8>) {
        let bytes = self.snapshot();
        let mut other = Self::new(None, disk_image, self.entropy.load(Ordering::Relaxed));
        let mut disk = other.disk.clone();
        Snapshot::parse(&bytes)
            .unwrap()
            .restore(
                &mut other.machine,
                &mut [DiskSlot {
                    slot: 0,
                    disk: &mut disk,
                }],
            )
            .unwrap();
        // What the test has seen but not yet looked at is the host's, not
        // the machine's: give the restored side the same, to compare.
        other.console.clone_from(&self.console);
        (other, bytes)
    }
}

/// Asserts that two sides are in the same state, naming the part that
/// differs.
fn assert_same(a: &mut Side, b: &mut Side, when: &str) {
    let (sa, sb) = (
        a.machine.save_state().unwrap(),
        b.machine.save_state().unwrap(),
    );
    assert_eq!(sa.hart, sb.hart, "{when}: hart state (registers, CSRs)");
    assert_eq!(
        sa.platform, sb.platform,
        "{when}: platform state (timer, PLIC, UART)"
    );
    assert_eq!(sa.devices, sb.devices, "{when}: virtio state");
    assert!(a.machine.ram() == b.machine.ram(), "{when}: RAM differs");
    assert!(
        a.disk.export_overlay().unwrap() == b.disk.export_overlay().unwrap(),
        "{when}: the disk overlays differ"
    );
    assert_eq!(a.machine.hart.instret, b.machine.hart.instret, "{when}");
    assert_eq!(a.console, b.console, "{when}: console output");
}

/// Snapshots `a`, restores into a fresh machine, checks the two agree, that
/// saving the restored one gives the same bytes, and that they still agree
/// after `more` steps. Returns the restored side.
fn check_point(a: &mut Side, disk_image: &[u8], more: u64, when: &str) -> Side {
    let (mut b, bytes) = a.restored(disk_image);
    assert_same(a, &mut b, &format!("{when}, straight after the restore"));
    assert!(
        b.snapshot() == bytes,
        "{when}: save, restore, save did not give the same bytes"
    );
    for _ in 0..4 {
        a.run(more / 4);
        b.run(more / 4);
        assert_same(a, &mut b, &format!("{when}, after more steps"));
    }
    b
}

/// Runs until the console has printed `text`, then forgets everything up to
/// and including it, and returns that.
fn run_until(side: &mut Side, text: &str, limit: u64) -> String {
    let mut steps = 0;
    loop {
        if let Some(at) = side.console.find(text) {
            return side.console.drain(..at + text.len()).collect();
        }
        assert!(
            steps < limit,
            "no {text:?} in {limit} steps:\n{}",
            side.console
        );
        side.run(100_000);
        steps += 100_000;
    }
}

#[test]
fn a_restored_guest_continues_exactly_as_the_original_through_boot_and_at_a_prompt() {
    let Some([kernel, initrd, disk_image]) =
        guest_files(["Image", "initramfs.cpio", "test-disk.ext4"])
    else {
        return;
    };
    let mut a = Side::new(Some((&kernel, &initrd)), &disk_image, 1);

    // Early in boot: the MMU may still be off, no devices are up.
    a.run(2_000_000);
    check_point(&mut a, &disk_image, 400_000, "early boot");

    // Further in, the kernel is probing devices and starting timers.
    a.run(20_000_000);
    check_point(&mut a, &disk_image, 400_000, "mid boot");

    // A point with an enabled interrupt pending. Look in short slices for
    // the guest in the window between the line rising and its handler
    // clearing it.
    let mut found = false;
    for _ in 0..40_000 {
        a.run(997);
        let csr = &a.machine.hart.csr;
        if csr.mip() & csr.mie != 0 {
            found = true;
            break;
        }
    }
    assert!(found, "never caught an enabled interrupt pending");
    let pending = a.machine.hart.csr.mip() & a.machine.hart.csr.mie;
    println!("snapshotting with interrupts {pending:#x} pending");
    check_point(&mut a, &disk_image, 400_000, "an interrupt pending");

    // At the shell prompt, with a command's bytes waiting in the UART and
    // its interrupt not yet raised.
    run_until(&mut a, PROMPT, 300_000_000);
    a.machine.console_input(b"echo before-$((6*7))\n");
    let mut b = check_point(&mut a, &disk_image, 1_000_000, "console input waiting");
    run_until(&mut a, "\nbefore-42", 50_000_000);
    run_until(&mut b, "\nbefore-42", 50_000_000);

    // After the guest has written to its disk and synced it: the overlay is
    // part of the state, and the restored guest reads it back.
    run_until(&mut a, PROMPT, 50_000_000);
    a.machine.console_input(
        b"mount /dev/vda /mnt && echo kept > /mnt/note && sync && cat /mnt/note; echo done-$((6*7))\n",
    );
    run_until(&mut a, "\ndone-42", 300_000_000);
    assert!(
        a.disk.export_overlay().unwrap().blocks.len() > 1,
        "the guest wrote to its disk"
    );
    let mut b = check_point(&mut a, &disk_image, 1_000_000, "after a disk write");
    b.machine
        .console_input(b"cat /mnt/note; echo again-$((6*7))\n");
    let output = run_until(&mut b, "\nagain-42", 100_000_000);
    assert!(output.contains("\nkept"), "{output}");
}

#[test]
fn a_snapshot_restores_into_a_machine_that_started_elsewhere_in_time() {
    // The restored guest's clock resumes from the snapshot's mtime, whatever
    // the target machine's was: no jump is injected.
    let Some([kernel, initrd, disk_image]) =
        guest_files(["Image", "initramfs.cpio", "test-disk.ext4"])
    else {
        return;
    };
    let mut a = Side::new(Some((&kernel, &initrd)), &disk_image, 1);
    a.run(5_000_000);
    let ticks = a.machine.time();
    assert!(ticks > 0);

    let bytes = a.snapshot();
    let mut b = Side::new(Some((&kernel, &initrd)), &disk_image, 1);
    b.run(123);
    assert_ne!(b.machine.time(), ticks);
    let mut disk = b.disk.clone();
    Snapshot::parse(&bytes)
        .unwrap()
        .restore(
            &mut b.machine,
            &mut [DiskSlot {
                slot: 0,
                disk: &mut disk,
            }],
        )
        .unwrap();
    assert_eq!(b.machine.time(), ticks);
    b.run(1000);
    assert_eq!(b.machine.time(), ticks + 1000);
}
