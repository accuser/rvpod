//! Boots the Linux guest and talks to its shell, three times:
//!
//! - from the initramfs (Alpine's busybox and python3), with a scratch
//!   virtio-blk disk and a virtio-rng entropy source attached;
//! - from the Alpine root disk, with no initramfs, checking that apk's
//!   database is real and works offline, and talking to the guest agent
//!   over its virtio-console channel;
//! - from the same root disk as a chunked image, fetched a chunk at a time
//!   and verified, with the guest's writes in a copy-on-write overlay that
//!   a second boot, over the same storage, finds again;
//! - with the Alpine root disk and an image disk made by `rvpod image build`
//!   (`python:3-alpine`, precompiled) as a second disk, running Python in a
//!   container, and Python's REPL on a terminal through the agent.
//!
//! Build the guest first with `scripts/build-linux.sh` (the kernel, the
//! initramfs and `test-disk.ext4`) and `scripts/build-rootfs.sh`
//! (`rootfs.ext4`), all in `target/linux/`, and the image disk with
//! `scripts/build-image.sh python:3-alpine` (`target/images/`). If a test's
//! files are missing it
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

use std::collections::{HashMap, VecDeque};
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

/// Where `scripts/build-image.sh` puts image disks.
fn images_dir() -> PathBuf {
    std::env::var_os("RVPOD_IMAGES_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/images"),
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
    files_in(&guest_dir(), names)
}

/// [`guest_files`] for any directory (the image disks are not with the guest).
fn files_in<const N: usize>(dir: &std::path::Path, names: [&str; N]) -> Option<[Vec<u8>; N]> {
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

/// What the host knows of one session.
#[derive(Default)]
struct SessionState {
    /// Output not yet consumed by a wait, without its carriage returns.
    output: Vec<u8>,
    /// Bytes of input the agent has written to the terminal.
    input_taken: u32,
    exit: Option<i32>,
}

/// The host's end of the agent channel: reassembles the agent's frames,
/// keeps each session's output and exit status, and acknowledges output as
/// it arrives (a host that did not would stall every session after one
/// window).
#[derive(Default)]
struct Agent {
    frames: Deframer,
    /// Answers to requests that arrived with something else.
    answers: VecDeque<Response>,
    sessions: HashMap<u32, SessionState>,
    next_id: u32,
}

impl Agent {
    /// Files what the agent has sent: session traffic into its session, and
    /// answers to requests into the queue.
    fn absorb(&mut self, machine: &mut Machine) {
        let (bytes, starts) = machine.agent_receive_sessions();
        self.frames.push_sessions(&bytes, &starts);
        while let Some(payload) = self.frames.next_payload() {
            match Response::decode(&payload).expect("valid response") {
                Response::Output { session, data } => {
                    let taken = u32::try_from(data.len()).unwrap();
                    // Terminals end lines with CR LF, or with LF alone when
                    // a program has switched the translation off (as a
                    // line editor does); the tests match on lines.
                    let kept = data.into_iter().filter(|b| *b != b'\r');
                    self.sessions
                        .entry(session)
                        .or_default()
                        .output
                        .extend(kept);
                    Self::send(
                        machine,
                        &Request::OutputTaken {
                            session,
                            bytes: taken,
                        },
                    );
                }
                Response::InputTaken { session, bytes } => {
                    self.sessions.entry(session).or_default().input_taken += bytes;
                }
                Response::SessionExited { session, status } => {
                    self.sessions.entry(session).or_default().exit = Some(status);
                }
                other => self.answers.push_back(other),
            }
        }
    }

    /// Runs the machine until the agent answers a request, and returns the
    /// answer, with how the machine stopped if it did in the slice that
    /// carried it (a guest that answers `Shutdown` powers off straight
    /// after).
    ///
    /// The slice size does not matter: the console device keeps what the
    /// guest has sent across the guest's reset, so the reply is there to read
    /// however the host's slices fall. Do not shorten them to find it.
    fn receive(&mut self, machine: &mut Machine, waiting_for: &str) -> (Response, Option<Outcome>) {
        let start = machine.hart.instret;
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            self.absorb(machine);
            if let Some(response) = self.answers.pop_front() {
                return (response, None);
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
                    self.absorb(machine);
                    if let Some(response) = self.answers.pop_front() {
                        return (response, Some(other));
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

    fn send(machine: &mut Machine, request: &Request) {
        let bytes = frame(&request.encode());
        assert_eq!(machine.agent_send(&bytes), bytes.len());
    }

    /// Sends `request` and returns the agent's response to it, and the stop
    /// that came with it, if any.
    fn call(&mut self, machine: &mut Machine, request: &Request) -> (Response, Option<Outcome>) {
        Self::send(machine, request);
        let (response, stopped) = self.receive(machine, &format!("{request:?}"));
        assert_eq!(response.id(), request.id());
        (response, stopped)
    }

    /// A request ID not used before (the tests with fixed IDs use small
    /// ones; these start high).
    fn id(&mut self) -> u32 {
        self.next_id += 1;
        1000 + self.next_id
    }

    /// Starts a session with `request` (a `Spawn` or a `Container`).
    fn start(&mut self, machine: &mut Machine, request: &Request) -> u32 {
        match self.call(machine, request).0 {
            Response::Started { session, .. } => session,
            other => panic!("{request:?} was answered with {other:?}"),
        }
    }

    /// Types `text` into a session.
    fn type_(&mut self, machine: &mut Machine, session: u32, text: &str) {
        let id = self.id();
        Self::send(
            machine,
            &Request::Input {
                id,
                session,
                data: text.as_bytes().to_vec(),
            },
        );
    }

    /// Runs the machine until the session has printed `needle`, and returns
    /// what it printed up to and including it.
    fn wait_for(&mut self, machine: &mut Machine, session: u32, needle: &str) -> String {
        let start = machine.hart.instret;
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            self.absorb(machine);
            let state = self.sessions.entry(session).or_default();
            let text = String::from_utf8_lossy(&state.output).into_owned();
            if let Some(at) = text.find(needle) {
                // The output is bytes, and the needle ends on a boundary.
                let end = at + needle.len();
                state.output.drain(..end);
                return text[..end].to_owned();
            }
            assert!(
                machine.hart.instret - start < STEP_BUDGET && Instant::now() < deadline,
                "session {session} printed no {needle:?}; it printed {text:?}"
            );
            match machine.run(SLICE, |_| {}) {
                Outcome::StepLimit | Outcome::Idle => {}
                other => panic!("guest stopped with {other:?}; session {session}: {text:?}"),
            }
            print!("{}", String::from_utf8_lossy(&machine.console_output()));
        }
    }

    /// Runs the machine until the session ends, and returns its exit status.
    fn wait_exit(&mut self, machine: &mut Machine, session: u32) -> i32 {
        let start = machine.hart.instret;
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            self.absorb(machine);
            if let Some(status) = self.sessions.entry(session).or_default().exit {
                return status;
            }
            assert!(
                machine.hart.instret - start < STEP_BUDGET && Instant::now() < deadline,
                "session {session} did not end"
            );
            match machine.run(SLICE, |_| {}) {
                Outcome::StepLimit | Outcome::Idle => {}
                other => panic!("guest stopped with {other:?}; waiting for session {session}"),
            }
            print!("{}", String::from_utf8_lossy(&machine.console_output()));
        }
    }
}

/// A machine with `disk` as `/dev/vda`, a virtio-rng device and the agent
/// channel, booted into `kernel`.
fn boot(kernel: &[u8], initrd: Option<&[u8]>, disk: Vec<u8>, cmdline: &str) -> Machine {
    boot_with_ram(RAM_SIZE, kernel, initrd, disk, cmdline)
}

/// [`boot`] with `ram` bytes of RAM.
fn boot_with_ram(
    ram: usize,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    disk: Vec<u8>,
    cmdline: &str,
) -> Machine {
    boot_with_disks(ram, kernel, initrd, vec![(disk, false)], cmdline)
}

/// A machine with `disks` (each with whether it is read-only) as `/dev/vda`,
/// `/dev/vdb`, ... in order, a virtio-rng device and the agent channel.
fn boot_with_disks(
    ram: usize,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    disks: Vec<(Vec<u8>, bool)>,
    cmdline: &str,
) -> Machine {
    let mut machine = Machine::new(ram);
    for (index, (disk, read_only)) in disks.into_iter().enumerate() {
        machine
            .add_virtio(Box::new(Block::new(
                Box::new(MemoryDisk(disk)),
                read_only,
                &format!("test{index}"),
            )))
            .unwrap();
    }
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
    shut_down(&mut agent, &mut machine, 6);
}

/// Has the agent power the guest off, and checks that it does.
fn shut_down(agent: &mut Agent, machine: &mut Machine, id: u32) {
    let (reply, stopped) = agent.call(machine, &Request::Shutdown { id });
    assert_eq!(reply, Response::ShuttingDown { id });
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

/// The RAM the browser gives the guest, which the container tests run in.
const BROWSER_RAM: usize = 256 << 20;

fn run_command(id: u32, argv: &[&str]) -> Request {
    Request::Run {
        id,
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        timeout_ms: 0,
    }
}

fn spawn_request(id: u32, argv: &[&str]) -> Request {
    Request::Spawn {
        id,
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        env: vec!["PS1=pty# ".to_owned()],
        rows: 24,
        cols: 80,
    }
}

#[test]
fn runs_an_interactive_shell_on_a_terminal_over_the_agent() {
    let Some([kernel, rootfs]) = guest_files(["Image", "rootfs.ext4"]) else {
        return;
    };
    let mut machine = boot_with_ram(
        BROWSER_RAM,
        &kernel,
        None,
        rootfs,
        "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
    );
    let mut agent = Agent::connect(&mut machine);
    println!("agent ready after {} instructions", machine.hart.instret);

    // Two sessions at once, each with its own terminal.
    let id = agent.id();
    let shell = agent.start(&mut machine, &spawn_request(id, &["/bin/sh"]));
    let id = agent.id();
    let other = agent.start(&mut machine, &spawn_request(id, &["/bin/cat"]));
    assert_ne!(shell, other);

    agent.type_(&mut machine, shell, "echo here-$((6*7)) $(tty)\n");
    let out = agent.wait_for(&mut machine, shell, "\n");
    assert!(!out.is_empty());
    let out = agent.wait_for(&mut machine, shell, "here-42 /dev/pts/");
    assert!(out.ends_with("/dev/pts/"));
    agent.wait_for(&mut machine, shell, "\n");

    // A terminal emulator's name, not the kernel's `linux` for init.
    agent.type_(&mut machine, shell, "echo term-$TERM\n");
    agent.wait_for(&mut machine, shell, "term-xterm-256color\n");

    agent.type_(&mut machine, shell, "stty size\n");
    agent.wait_for(&mut machine, shell, "24 80\n");
    let id = agent.id();
    let resized = agent
        .call(
            &mut machine,
            &Request::Resize {
                id,
                session: shell,
                rows: 50,
                cols: 132,
            },
        )
        .0;
    assert_eq!(resized, Response::Done { id });
    agent.type_(&mut machine, shell, "stty size\n");
    agent.wait_for(&mut machine, shell, "50 132\n");

    // The other session is separate: it echoes, and ends when its input does.
    agent.type_(&mut machine, other, "to-cat\n");
    agent.wait_for(&mut machine, other, "to-cat\nto-cat\n");
    let id = agent.id();
    let closed = agent
        .call(&mut machine, &Request::CloseInput { id, session: other })
        .0;
    assert_eq!(closed, Response::Done { id });
    assert_eq!(agent.wait_exit(&mut machine, other), 0);

    // Python on a terminal, the way a learner would use it.
    agent.type_(&mut machine, shell, "python3 -q\n");
    agent.wait_for(&mut machine, shell, ">>> ");
    agent.type_(&mut machine, shell, "sum(range(101))\n");
    agent.wait_for(&mut machine, shell, "5050\n");
    agent.type_(&mut machine, shell, "exit()\n");
    agent.wait_for(&mut machine, shell, "pty# ");

    agent.type_(&mut machine, shell, "exit 3\n");
    assert_eq!(agent.wait_exit(&mut machine, shell), 3);
    assert!(agent.sessions[&shell].input_taken > 0);

    shut_down(&mut agent, &mut machine, 99);
}

/// What a container's shell says about itself, a line at a time: the exit
/// test of phase 7a.
#[test]
#[allow(clippy::too_many_lines)] // one script, read from top to bottom
fn runs_a_container_with_crun_as_an_interactive_session() {
    let Some([kernel, rootfs]) = guest_files(["Image", "rootfs.ext4"]) else {
        return;
    };
    let mut machine = boot_with_ram(
        BROWSER_RAM,
        &kernel,
        None,
        rootfs,
        "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
    );
    let mut agent = Agent::connect(&mut machine);
    println!("agent ready after {} instructions", machine.hart.instret);

    // A busybox bundle, made in the guest from its own busybox.
    let made = agent
        .call(
            &mut machine,
            &run_command(1, &["rvpod-bundle", "/root/bundle"]),
        )
        .0;
    let Response::Exited { status, stderr, .. } = &made else {
        panic!("{made:?}");
    };
    assert_eq!(
        *status,
        0,
        "rvpod-bundle: {}",
        String::from_utf8_lossy(stderr)
    );

    let start = |agent: &mut Agent, machine: &mut Machine, name: &str| {
        let id = agent.id();
        agent.start(
            machine,
            &Request::Container {
                id,
                name: name.to_owned(),
                bundle: "/root/bundle".to_owned(),
                rows: 24,
                cols: 80,
            },
        )
    };
    let started = machine.hart.instret;
    let session = start(&mut agent, &mut machine, "box");
    agent.wait_for(&mut machine, session, "container# ");
    println!(
        "container's prompt after {} instructions",
        machine.hart.instret - started
    );

    // It is PID 1 of its own PID namespace, with its own hostname.
    agent.type_(&mut machine, session, "echo pid=$$ host=$(hostname)\n");
    agent.wait_for(&mut machine, session, "pid=1 host=rvpod-box\n");
    // In a cgroup v2 hierarchy of its own (a cgroup namespace's root), where
    // the limits in the bundle's config are the cgroup's.
    agent.type_(&mut machine, session, "cat /proc/self/cgroup\n");
    agent.wait_for(&mut machine, session, "0::/\n");
    agent.type_(
        &mut machine,
        session,
        "cd /sys/fs/cgroup && cat memory.max pids.max cpu.max; cd /root\n",
    );
    agent.wait_for(&mut machine, session, "67108864\n64\n50000 100000\n");
    // Its processes are its own: the shell is the only one in /proc.
    agent.type_(&mut machine, session, "echo /proc/[0-9]*\n");
    agent.wait_for(&mut machine, session, "/proc/1\n");

    // The terminal has the size the request gave, with no `Resize`: the
    // agent has crun copy it once the container is running.
    agent.type_(&mut machine, session, "stty size\n");
    agent.wait_for(&mut machine, session, "24 80\n");
    // Resizing the session reaches the container's terminal through crun.
    for (rows, cols) in [(30, 90), (40, 100)] {
        let id = agent.id();
        let resized = agent
            .call(
                &mut machine,
                &Request::Resize {
                    id,
                    session,
                    rows,
                    cols,
                },
            )
            .0;
        assert_eq!(resized, Response::Done { id });
        agent.type_(&mut machine, session, "stty size\n");
        agent.wait_for(&mut machine, session, &format!("{rows} {cols}\n"));
    }

    // Memory with the container running, for the record.
    let Response::Exited { stdout, .. } = agent
        .call(
            &mut machine,
            &run_command(2, &["grep", "-E", "MemTotal|MemAvailable", "/proc/meminfo"]),
        )
        .0
    else {
        panic!("grep did not run");
    };
    println!(
        "with the container running:\n{}",
        String::from_utf8_lossy(&stdout)
    );

    // The container's status is the session's, and it is deleted when it ends.
    agent.type_(&mut machine, session, "exit 7\n");
    assert_eq!(agent.wait_exit(&mut machine, session), 7);
    let id = agent.id();
    let state = agent
        .call(
            &mut machine,
            &Request::ContainerState {
                id,
                name: "box".to_owned(),
            },
        )
        .0;
    let Response::Exited { status, .. } = state else {
        panic!("{state:?}");
    };
    assert_ne!(status, 0, "the finished container is gone");

    // Teardown from the host: kill, and what is left of it is deleted.
    let session = start(&mut agent, &mut machine, "box2");
    agent.wait_for(&mut machine, session, "container# ");
    let id = agent.id();
    let state = agent
        .call(
            &mut machine,
            &Request::ContainerState {
                id,
                name: "box2".to_owned(),
            },
        )
        .0;
    let Response::Exited { status, stdout, .. } = state else {
        panic!("{state:?}");
    };
    assert_eq!(status, 0);
    assert!(
        String::from_utf8_lossy(&stdout).contains("\"running\""),
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    let id = agent.id();
    let killed = agent
        .call(
            &mut machine,
            &Request::ContainerKill {
                id,
                name: "box2".to_owned(),
                signal: 9,
            },
        )
        .0;
    assert!(
        matches!(killed, Response::Exited { status: 0, .. }),
        "{killed:?}"
    );
    assert_eq!(agent.wait_exit(&mut machine, session), 128 + 9);
    let id = agent.id();
    let deleted = agent
        .call(
            &mut machine,
            &Request::ContainerDelete {
                id,
                name: "box2".to_owned(),
                force: true,
            },
        )
        .0;
    // Already gone (crun run deletes what it ran): an error from crun, not
    // from the agent.
    assert!(matches!(deleted, Response::Exited { .. }), "{deleted:?}");

    // A signal that ends `crun` itself leaves its container behind. The
    // agent deletes it before it ends the session, so a container of the same
    // name can be started straight after.
    let session = start(&mut agent, &mut machine, "box3");
    agent.wait_for(&mut machine, session, "container# ");
    let id = agent.id();
    let signalled = agent
        .call(
            &mut machine,
            &Request::Signal {
                id,
                session,
                signal: 9,
            },
        )
        .0;
    assert_eq!(signalled, Response::Done { id });
    assert_eq!(agent.wait_exit(&mut machine, session), 128 + 9);
    let session = start(&mut agent, &mut machine, "box3");
    agent.wait_for(&mut machine, session, "container# ");

    shut_down(&mut agent, &mut machine, 99);
}

/// Runs an image made by `rvpod image build` from a second disk: the exit test
/// of phase 7b. The guest's own `rvpod-image-bundle` mounts the disk read-only
/// under an overlay, and the agent's `Container` request runs it with crun.
#[test]
#[allow(clippy::too_many_lines)] // one script, read from top to bottom
fn runs_python_from_an_image_disk_with_crun() {
    let Some([kernel, rootfs]) = guest_files(["Image", "rootfs.ext4"]) else {
        return;
    };
    let Some([image]) = files_in(&images_dir(), ["python-3-alpine.ext4"]) else {
        return;
    };
    let mut machine = boot_with_disks(
        BROWSER_RAM,
        &kernel,
        None,
        vec![(rootfs, false), (image, true)],
        "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
    );
    let mut agent = Agent::connect(&mut machine);
    println!("agent ready after {} instructions", machine.hart.instret);

    // The bundle: the disk's rootfs under an overlay, and its config.json.
    // With arguments, the command is theirs, as `docker run IMAGE ARGS` has it.
    let prepared = agent
        .call(
            &mut machine,
            &run_command(
                1,
                &[
                    "rvpod-image-bundle",
                    "/dev/vdb",
                    "/run/image",
                    "--",
                    "python3",
                    "-c",
                    "print(6*7)",
                ],
            ),
        )
        .0;
    let Response::Exited {
        status,
        stdout,
        stderr,
        ..
    } = &prepared
    else {
        panic!("{prepared:?}");
    };
    assert_eq!(
        *status,
        0,
        "rvpod-image-bundle: {}",
        String::from_utf8_lossy(stderr)
    );
    assert_eq!(String::from_utf8_lossy(stdout).trim(), "/run/image/bundle");

    let start = |agent: &mut Agent, machine: &mut Machine, name: &str| {
        let id = agent.id();
        agent.start(
            machine,
            &Request::Container {
                id,
                name: name.to_owned(),
                bundle: "/run/image/bundle".to_owned(),
                rows: 24,
                cols: 80,
            },
        )
    };
    let started = machine.hart.instret;
    let session = start(&mut agent, &mut machine, "py-once");
    let printed = agent.wait_for(&mut machine, session, "42\n");
    println!(
        "python3 -c 'print(6*7)' printed {:?} after {} instructions",
        printed.trim(),
        machine.hart.instret - started
    );
    assert_eq!(agent.wait_exit(&mut machine, session), 0);

    // The image's configuration is in effect, and the container writes to its
    // root without touching the read-only disk. The image's own shell does the
    // looking (not Python: the image has no compiled modules, so each import
    // beyond the frozen core is compiled from source, which costs seconds of
    // emulated time apiece).
    let made = agent
        .call(
            &mut machine,
            &run_command(
                2,
                &[
                    "rvpod-image-bundle",
                    "--",
                    "sh",
                    "-c",
                    "echo host=$(hostname) uid=$(id -u) cwd=$PWD; \
                     echo hi > /written; head -n 1 /etc/os-release; \
                     echo PATH=$PATH; echo $(python3 -c 'print(6*7)')",
                ],
            ),
        )
        .0;
    assert!(
        matches!(made, Response::Exited { status: 0, .. }),
        "{made:?}"
    );
    let session = start(&mut agent, &mut machine, "py-sh");
    agent.wait_for(&mut machine, session, "host=python uid=0 cwd=/\n");
    agent.wait_for(&mut machine, session, "NAME=\"Alpine Linux\"\n");
    agent.wait_for(&mut machine, session, "PATH=/usr/local/bin:");
    agent.wait_for(&mut machine, session, "\n42\n");
    assert_eq!(agent.wait_exit(&mut machine, session), 0);

    // The overlay's upper layer, in memory, has the file; the disk does not.
    let checked = agent
        .call(
            &mut machine,
            &run_command(
                3,
                &[
                    "sh",
                    "-c",
                    "cat /run/image/upper/written && ! test -e /run/image/lower/rootfs/written",
                ],
            ),
        )
        .0;
    assert!(
        matches!(&checked, Response::Exited { status: 0, stdout, .. } if stdout == b"hi\n"),
        "{checked:?}"
    );

    shut_down(&mut agent, &mut machine, 99);
}

/// The exit test of phase 7c-1: the image's default command, Python's own
/// REPL, runs in a container started through the agent on a terminal, reaches
/// its `>>>` prompt and evaluates `6*7`, in a time a person would wait.
///
/// The REPL imports a dozen modules before it prompts, and `python:3-alpine`
/// ships none of them compiled, so without `rvpod image build --precompile`
/// (what `scripts/build-image.sh` runs) this had not reached its prompt after
/// two billion instructions. The figures this prints (instructions and wall
/// time, from the container's start to the prompt and to the answer) are the
/// ones that matter; the limit on them is far above what is measured, so that
/// a slow runner does not fail it, and far below what compiling from source
/// would cost.
#[test]
fn runs_the_python_repl_from_a_precompiled_image_disk() {
    /// Instructions from the container's start to the answer, at the most. The
    /// figure is in the test's output, and README, "Images".
    const REPL_LIMIT: u64 = 1_000_000_000;

    let Some([kernel, rootfs]) = guest_files(["Image", "rootfs.ext4"]) else {
        return;
    };
    let Some([image]) = files_in(&images_dir(), ["python-3-alpine.ext4"]) else {
        return;
    };
    let mut machine = boot_with_disks(
        BROWSER_RAM,
        &kernel,
        None,
        vec![(rootfs, false), (image, true)],
        "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init",
    );
    let mut agent = Agent::connect(&mut machine);
    println!("agent ready after {} instructions", machine.hart.instret);

    // The image's own command: no arguments after the device.
    let prepared = agent
        .call(
            &mut machine,
            &run_command(1, &["rvpod-image-bundle", "/dev/vdb", "/run/image"]),
        )
        .0;
    assert!(
        matches!(prepared, Response::Exited { status: 0, .. }),
        "{prepared:?}"
    );

    let wall = Instant::now();
    let started = machine.hart.instret;
    let id = agent.id();
    let session = agent.start(
        &mut machine,
        &Request::Container {
            id,
            name: "py-repl".to_owned(),
            bundle: "/run/image/bundle".to_owned(),
            rows: 24,
            cols: 80,
        },
    );
    let banner = agent.wait_for(&mut machine, session, ">>> ");
    let to_prompt = (machine.hart.instret - started, wall.elapsed());
    assert!(banner.contains("Python 3."), "{banner:?}");

    agent.type_(&mut machine, session, "6*7\n");
    let answer = agent.wait_for(&mut machine, session, "42\n");
    let to_answer = (machine.hart.instret - started, wall.elapsed());
    assert!(answer.contains("42"), "{answer:?}");
    agent.wait_for(&mut machine, session, ">>> ");
    println!(
        "REPL: >>> after {} instructions ({:.2} s); 6*7 = 42 after {} instructions ({:.2} s)",
        to_prompt.0,
        to_prompt.1.as_secs_f64(),
        to_answer.0,
        to_answer.1.as_secs_f64()
    );
    assert!(
        to_answer.0 < REPL_LIMIT,
        "the REPL took {} instructions, over {REPL_LIMIT}: is the image disk precompiled?",
        to_answer.0
    );

    // `exit()` ends the container with its own status.
    agent.type_(&mut machine, session, "exit()\n");
    assert_eq!(agent.wait_exit(&mut machine, session), 0);
    shut_down(&mut agent, &mut machine, 99);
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
