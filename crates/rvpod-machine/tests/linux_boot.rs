//! Boots the Linux guest and talks to its shell, three times:
//!
//! - from the initramfs (Alpine's busybox and python3), with a scratch
//!   virtio-blk disk and a virtio-rng entropy source attached;
//! - from the Alpine root disk, with no initramfs, checking that apk's
//!   database is real and works offline, and talking to the guest agent
//!   over its virtio-console channel;
//! - from the same root disk as a chunked image, fetched a chunk at a time
//!   and verified, with the guest's writes in a copy-on-write overlay that
//!   a second boot, over the same storage, finds again.
//!
//! Build the guest first with `scripts/build-linux.sh` (the kernel, the
//! initramfs and `test-disk.ext4`) and `scripts/build-rootfs.sh`
//! (`rootfs.ext4`), all in `target/linux/`. If a test's files are missing it
//! prints a note and passes, so `cargo test` works without a RISC-V
//! toolchain, unless `RVPOD_REQUIRE_LINUX` is set (as CI sets it), in which
//! case a missing guest fails the test.
//!
//! Every wait has a wall-clock deadline as well as an instruction budget,
//! so a guest that stalls or idles forever fails the test instead of
//! hanging it.
//!
//! The tests run the release-mode emulator's worth of instructions, so run
//! them with `--release` (`cargo test --release -p rvpod-machine --test
//! linux_boot -- --nocapture --test-threads 1`); in debug builds they are
//! slow but still pass. One thread keeps two 512 MiB guests (plus their
//! disks) from competing for a small machine against wall-clock limits.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rvpod_agent_protocol::{Deframer, OUTPUT_LIMIT, Request, Response, VERSION, frame};
use rvpod_devices::virtio::{Block, Entropy, MemoryDisk, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome, Reset};
use rvpod_storage::{ChunkedDisk, DiskFiles, MemoryStore, Shared, chunk_image};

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

/// Reads the named files from the guest directory, or returns `None` (and
/// the caller skips) if any is missing and CI has not required them.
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
    eprintln!(
        "skipping: {names:?} are not all in {} (see the module documentation)",
        dir.display()
    );
    None
}

/// The host's end of the agent channel: reassembles the agent's frames.
#[derive(Default)]
struct Agent {
    frames: Deframer,
}

impl Agent {
    /// Runs the machine until the agent sends a message, and returns it, with
    /// how the machine stopped if it did in the slice that carried the reply
    /// (a guest that answers `Shutdown` powers off straight after).
    ///
    /// The slice size does not matter: the console device keeps what the
    /// guest has sent across the guest's reset, so the reply is there to read
    /// however the host's slices fall. Do not shorten them to find it.
    fn receive(&mut self, machine: &mut Machine, waiting_for: &str) -> (Response, Option<Outcome>) {
        let start = machine.hart.instret;
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let (bytes, starts) = machine.agent_receive_sessions();
            self.frames.push_sessions(&bytes, &starts);
            if let Some(payload) = self.frames.next_payload() {
                return (Response::decode(&payload).expect("valid response"), None);
            }
            assert!(
                machine.hart.instret - start < STEP_BUDGET && Instant::now() < deadline,
                "nothing from the agent while waiting for {waiting_for}"
            );
            match machine.run(SLICE, |_| {}) {
                Outcome::StepLimit | Outcome::Idle => {}
                // What the guest said last is waiting in the channel: read it
                // before calling the stop a failure.
                other => {
                    let (bytes, starts) = machine.agent_receive_sessions();
                    self.frames.push_sessions(&bytes, &starts);
                    if let Some(payload) = self.frames.next_payload() {
                        return (
                            Response::decode(&payload).expect("valid response"),
                            Some(other),
                        );
                    }
                    panic!("guest stopped with {other:?} while waiting for the agent");
                }
            }
            print!("{}", String::from_utf8_lossy(&machine.console_output()));
        }
    }

    /// Waits for the agent to announce itself, as a host must before
    /// sending anything.
    fn connect(machine: &mut Machine) -> Self {
        let mut agent = Self::default();
        assert_eq!(
            agent.receive(machine, "Ready").0,
            Response::Ready { version: VERSION }
        );
        agent
    }

    /// Sends `request` and returns the agent's response to it, and the stop
    /// that came with it, if any.
    fn call(&mut self, machine: &mut Machine, request: &Request) -> (Response, Option<Outcome>) {
        let bytes = frame(&request.encode());
        assert_eq!(machine.agent_send(&bytes), bytes.len());
        let (response, stopped) = self.receive(machine, &format!("{request:?}"));
        assert_eq!(response.id(), request.id());
        (response, stopped)
    }
}

/// A machine with `disk` as `/dev/vda`, a virtio-rng device and the agent
/// channel, booted into `kernel`.
fn boot(kernel: &[u8], initrd: Option<&[u8]>, disk: Vec<u8>, cmdline: &str) -> Machine {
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
    machine.add_agent_channel().unwrap();
    machine
        .boot_linux(&LinuxImage {
            kernel,
            initrd,
            cmdline,
        })
        .expect("guest images load");
    machine
}

/// Types `poweroff -f` and waits for the guest to shut the machine down.
fn power_off(machine: &mut Machine) {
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

/// Runs until the console has printed `text` since the last call, or fails.
/// Returns everything printed up to and including `text`.
fn run_until(machine: &mut Machine, console: &mut String, text: &str) -> String {
    run_until_serving(machine, console, text, &mut |_| {})
}

/// [`run_until`], calling `serve` after every slice: a host that fetches
/// disk chunks does it there.
fn run_until_serving(
    machine: &mut Machine,
    console: &mut String,
    text: &str,
    serve: &mut dyn FnMut(&mut Machine),
) -> String {
    let start = machine.hart.instret;
    let deadline = Instant::now() + WAIT_LIMIT;
    loop {
        if let Some(at) = console.find(text) {
            return console.drain(..at + text.len()).collect();
        }
        assert!(
            machine.hart.instret - start < STEP_BUDGET && Instant::now() < deadline,
            "no {text:?} after {} instructions; console so far:\n{console}",
            machine.hart.instret - start
        );
        let outcome = machine.run(SLICE, |_| {});
        serve(machine);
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
    let Some([kernel, initrd, disk]) = guest_files(["Image", "initramfs.cpio", "test-disk.ext4"])
    else {
        return;
    };
    let mut machine = boot(&kernel, Some(&initrd), disk, "console=ttyS0 earlycon=sbi");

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

    power_off(&mut machine);
}

/// Reseeding the kernel's generator: in the real guest (root, a kernel with
/// the random ioctls) the bytes are credited and the generator reseeds at
/// once; too few bytes are refused.
fn reseeds_the_kernel(agent: &mut Agent, machine: &mut Machine) {
    assert_eq!(
        agent
            .call(
                machine,
                &Request::Reseed {
                    id: 7,
                    entropy: (0..64).collect(),
                }
            )
            .0,
        Response::Reseeded {
            id: 7,
            credited: true,
            reseeded: true
        }
    );
    assert!(matches!(
        agent
            .call(
                machine,
                &Request::Reseed {
                    id: 8,
                    entropy: vec![1; 8],
                }
            )
            .0,
        Response::Error { id: 8, .. }
    ));
}

#[test]
fn boots_alpine_from_disk_with_apk_offline() {
    let Some([kernel, rootfs]) = guest_files(["Image", "rootfs.ext4"]) else {
        return;
    };
    let mut machine = boot(
        &kernel,
        None,
        rootfs,
        "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
    );

    let mut console = String::new();
    run_until(&mut machine, &mut console, "Mounted root (ext4 filesystem)");
    run_until(&mut machine, &mut console, "rvpod: init running on Linux");
    run_until(&mut machine, &mut console, PROMPT);

    machine.console_input(b"cat /etc/alpine-release\n");
    run_until(&mut machine, &mut console, "\n3.24.");
    run_until(&mut machine, &mut console, PROMPT);

    // apk's database lists what provisioning installed, with no network
    // and nothing to warn about.
    machine.console_input(b"apk info -e python3 sqlite-libs && echo count $(apk info | wc -l)\n");
    let head = run_until(&mut machine, &mut console, "\npython3");
    let answer = head + &run_until(&mut machine, &mut console, PROMPT);
    assert!(answer.contains("sqlite-libs"), "{answer}");
    assert!(!answer.contains("WARNING"), "apk warned:{answer}");
    // The minirootfs's 16 packages plus the 15 provisioning installed.
    let count: usize = answer
        .split("\ncount ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no package count in:{answer}"));
    assert!(count >= 31, "only {count} packages installed:{answer}");

    machine
        .console_input(b"python3 -c 'import sqlite3; print(\"sqlite\", sqlite3.sqlite_version)'\n");
    run_until(&mut machine, &mut console, "\nsqlite 3.");
    run_until(&mut machine, &mut console, PROMPT);

    // The guest agent, over virtio-console: wait for it to announce itself,
    // ping it, run commands (including ones that print too much or run too
    // long), then power the guest off through it.
    let mut agent = Agent::connect(&mut machine);
    assert_eq!(
        agent.call(&mut machine, &Request::Ping { id: 1 }).0,
        Response::Pong {
            id: 1,
            version: VERSION
        }
    );
    reseeds_the_kernel(&mut agent, &mut machine);
    let run = |id, argv: &[&str], timeout_ms| Request::Run {
        id,
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        timeout_ms,
    };
    assert_eq!(
        agent.call(&mut machine, &run(2, &["uname", "-m"], 0)).0,
        Response::Exited {
            id: 2,
            status: 0,
            stdout: b"riscv64\n".to_vec(),
            stderr: Vec::new(),
            truncated: false,
            timed_out: false,
        }
    );
    let Response::Exited { status, stderr, .. } = agent
        .call(&mut machine, &run(3, &["ls", "/nonexistent"], 0))
        .0
    else {
        panic!("ls did not run");
    };
    assert_eq!(status, 1);
    assert!(String::from_utf8_lossy(&stderr).contains("No such file"));
    let Response::Exited {
        stdout, truncated, ..
    } = agent
        .call(
            &mut machine,
            &run(4, &["head", "-c", "3000000", "/dev/zero"], 0),
        )
        .0
    else {
        panic!("head did not run");
    };
    assert_eq!((stdout.len(), truncated), (OUTPUT_LIMIT, true));
    assert!(matches!(
        agent.call(&mut machine, &run(5, &["sleep", "60"], 500)).0,
        Response::Exited {
            id: 5,
            timed_out: true,
            ..
        }
    ));
    let (reply, stopped) = agent.call(&mut machine, &Request::Shutdown { id: 6 });
    assert_eq!(reply, Response::ShuttingDown { id: 6 });
    // The reply may have been read in the slice that went on to power off.
    let deadline = Instant::now() + WAIT_LIMIT;
    let outcome = stopped.unwrap_or_else(|| {
        loop {
            assert!(Instant::now() < deadline, "no shutdown after the agent's");
            match machine.run(SLICE, |_| {}) {
                Outcome::StepLimit | Outcome::Idle => {}
                other => break other,
            }
        }
    });
    assert_eq!(outcome, Outcome::Reset(Reset::Shutdown));
}

/// The host side of a chunked root disk: the chunks (a stand-in for the
/// CDN) and the machine's storage, which outlives the machine.
struct ChunkedRoot {
    chunks: HashMap<String, Vec<u8>>,
    manifest: rvpod_storage::Manifest,
    cache_data: MemoryStore,
    cache_map: MemoryStore,
    overlay_data: MemoryStore,
    overlay_map: MemoryStore,
}

impl ChunkedRoot {
    fn new(image: &[u8]) -> Self {
        let mut chunks = HashMap::new();
        let made = chunk_image(image, image.len() as u64, 256, |digest, bytes| {
            chunks.insert(rvpod_storage::manifest::to_hex(digest), bytes.to_vec());
            Ok(())
        })
        .expect("the image chunks");
        Self {
            chunks,
            manifest: made.manifest,
            cache_data: MemoryStore::new(),
            cache_map: MemoryStore::new(),
            overlay_data: MemoryStore::new(),
            overlay_map: MemoryStore::new(),
        }
    }

    /// Boots a machine over the storage, as a page load does: the stores are
    /// kept, so a second call is a reload.
    fn boot(&self, kernel: &[u8]) -> (Machine, Shared<ChunkedDisk>) {
        let (disk, opened) = ChunkedDisk::open(
            self.manifest.clone(),
            DiskFiles {
                cache_data: Box::new(self.cache_data.clone()),
                cache_map: Box::new(self.cache_map.clone()),
                overlay_data: Box::new(self.overlay_data.clone()),
                overlay_map: Box::new(self.overlay_map.clone()),
            },
        )
        .expect("the stores open");
        println!("opened: {opened:?}");
        let disk = Shared::new(disk);
        let mut machine = Machine::new(256 << 20);
        let slot = machine
            .add_virtio(Box::new(Block::new(
                Box::new(disk.clone()),
                false,
                "chunked",
            )))
            .unwrap();
        assert_eq!(slot, 0);
        machine
            .add_virtio(Box::new(Rng::new(Box::new(Counter(1)))))
            .unwrap();
        machine
            .boot_linux(&LinuxImage {
                kernel,
                initrd: None,
                cmdline: "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
            })
            .expect("guest images load");
        (machine, disk)
    }

    /// Fetches what the disk wants, as the worker does, and retries the
    /// guest's waiting requests.
    fn serve(&self, machine: &mut Machine, disk: &Shared<ChunkedDisk>) {
        let wanted = disk.lock().take_wanted();
        for index in wanted {
            let name = disk.lock().chunk_name(index).expect("a data chunk");
            disk.lock().supply(index, &self.chunks[&name]).unwrap();
            machine.kick_virtio(0, 0);
        }
    }
}

#[test]
fn boots_alpine_from_a_chunked_disk_and_keeps_what_the_guest_wrote() {
    let Some([kernel, rootfs]) = guest_files(["Image", "rootfs.ext4"]) else {
        return;
    };
    let root = ChunkedRoot::new(&rootfs);
    drop(rootfs);

    // First boot, from a cold cache: the guest reads only what it needs.
    let (mut machine, disk) = root.boot(&kernel);
    let mut console = String::new();
    let mut serve = |m: &mut Machine| root.serve(m, &disk);
    run_until_serving(&mut machine, &mut console, PROMPT, &mut serve);
    machine.console_input(b"cat /etc/alpine-release; echo r-$((6*7))\n");
    run_until_serving(&mut machine, &mut console, "\nr-42", &mut serve);
    let cold = disk.lock().stats();
    assert!(
        cold.chunks_fetched > 0 && cold.chunks_fetched < cold.chunks_total / 4,
        "a boot should fetch some chunks and far from all: {cold:?}"
    );
    assert_eq!(cold.chunks_cached, cold.chunks_fetched);

    // A file, flushed to the disk by `sync`.
    machine
        .console_input(b"echo kept-by-the-overlay > /root/note.txt; sync; echo synced-$((6*7))\n");
    run_until_serving(&mut machine, &mut console, "\nsynced-42", &mut serve);
    assert!(disk.lock().stats().overlay_bytes > 0);

    // Close the machine without shutting it down, and reload over the same
    // storage. The guest's flush made the note durable.
    drop(machine);
    drop(disk);
    let (mut machine, disk) = root.boot(&kernel);
    let mut console = String::new();
    let mut serve = |m: &mut Machine| root.serve(m, &disk);
    let warm = disk.lock().stats();
    assert_eq!(warm.chunks_cached, cold.chunks_cached, "the cache survived");
    assert!(warm.overlay_bytes > 0, "and so did the overlay");
    run_until_serving(&mut machine, &mut console, PROMPT, &mut serve);
    machine.console_input(b"cat /root/note.txt; echo d-$((6*7))\n");
    run_until_serving(
        &mut machine,
        &mut console,
        "\nkept-by-the-overlay",
        &mut serve,
    );
    run_until_serving(&mut machine, &mut console, "\nd-42", &mut serve);
    // The base image on the CDN is untouched by any of it.
    assert_eq!(root.chunks.len(), root.manifest.data_chunks());
    power_off(&mut machine);
}
