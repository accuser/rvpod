//! `rvpod image build --precompile`: runs an image's own Python over its
//! library in the guest, and hands back the bytecode it made (see
//! `rvpod_oci::precompile`).
//!
//! The guest is the one `rvpod linux` boots: the kernel and the Alpine root
//! disk, with the image's disk as the second disk and a scratch disk as the
//! third. Everything goes through the agent, with the guest's own tools, so
//! the guest needs nothing for this:
//!
//! 1. `rvpod-image-bundle` makes a bundle from the image disk, as it does for
//!    any container: the disk mounted read-only, an overlay over its root
//!    whose upper layer is in memory. The container's command is the compile
//!    command, in place of the image's own.
//! 2. The agent runs it with `crun` as a session. It writes `.pyc` files in
//!    the overlay's upper layer, which is a directory of the guest.
//! 3. `tar` writes those files to the scratch disk, which the host reads back.
//!
//! The overlay is the point. The image's disk is attached read-only, so the
//! guest cannot write it, and what the compile did is exactly the upper
//! layer, whatever else the guest was doing. The host then writes the disk the
//! way it writes every image disk (see `rvpod_oci::disk`), with the bytecode
//! in the tree, which is what keeps the layout in the host's hands.

use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use rvpod_agent_protocol::{Request, Response};
use rvpod_cli::snapshot::{Agent, Board, DiskSource, DiskSpec, HostDisk, Limits, wait_for_agent};
use rvpod_devices::virtio::Disk;
use rvpod_machine::LinuxImage;
use rvpod_storage::{CowDisk, Shared};

/// The guest's kernel command line: the same as the browser's.
const CMDLINE: &str = "console=ttyS0 earlycon=sbi root=/dev/vda rw init=/sbin/rvpod-init";
/// RAM for the guest. The compile's own memory is limited by the container
/// (64 MiB), but the overlay's upper layer, with every `.pyc` in it, is in
/// memory too.
const RAM_MIB: usize = 512;
/// The size of the scratch disk the archive is written to. Bytecode for the
/// library of a Python image is tens of MiB at most.
const SCRATCH_MIB: u64 = 256;
/// How long, in wall-clock time, the guest may take over everything.
const WALL: Duration = Duration::from_hours(2);
/// The container's name, and where `rvpod-image-bundle` puts the bundle and
/// its layers.
const CONTAINER: &str = "precompile";
const BUNDLE_DIR: &str = "/run/image";

/// The guest to run in: the kernel and the Alpine root disk `scripts/build-linux.sh` and
/// `scripts/build-rootfs.sh` make.
#[derive(Clone, Debug)]
pub struct Guest {
    pub kernel: String,
    pub root_disk: String,
}

/// What the compile cost, for the log.
#[derive(Clone, Copy, Debug)]
pub struct Cost {
    /// Instructions the guest retired, boot included.
    pub instret: u64,
    /// Instructions from the container's start to its end.
    pub compile_instret: u64,
    pub wall: Duration,
}

/// The archive the guest wrote to the scratch disk, as a reader over it. A
/// tar ends with its own marker, so what follows it is never read.
pub struct Archive {
    disk: Shared<CowDisk>,
    position: u64,
    size: u64,
    /// Keeps the scratch file's name until the archive is dropped.
    _scratch: tempfile::NamedTempFile,
}

impl Read for Archive {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let want = usize::try_from(self.size - self.position)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        self.disk
            .read(self.position, &mut buf[..want])
            .map_err(|_| std::io::Error::other("reading the scratch disk"))?;
        self.position += want as u64;
        Ok(want)
    }
}

/// A guest booted to its agent's `Ready`, with the image disk and the scratch
/// disk attached.
struct Booted {
    board: Board,
    agent: Agent,
    limits: Limits,
    scratch: tempfile::NamedTempFile,
}

/// Boots `guest` with the image disk read-only as `/dev/vdb` and a new,
/// empty scratch disk as `/dev/vdc`, and waits for the agent.
fn boot(guest: &Guest, image_disk: &Path, log: &mut dyn FnMut(String)) -> Result<Booted, String> {
    let scratch = tempfile::NamedTempFile::new().map_err(|e| format!("the scratch disk: {e}"))?;
    scratch
        .as_file()
        .set_len(SCRATCH_MIB << 20)
        .map_err(|e| format!("the scratch disk: {e}"))?;
    let spec = |path: &str, read_only| DiskSpec {
        source: DiskSource::Image(path.to_owned()),
        read_only,
    };
    let image = image_disk
        .to_str()
        .ok_or("the image disk's path is not UTF-8")?;
    let scratch_path = scratch
        .path()
        .to_str()
        .ok_or("the scratch disk's path is not UTF-8")?
        .to_owned();
    let mut board = Board::new(
        RAM_MIB,
        &[
            spec(&guest.root_disk, false),
            spec(image, true),
            spec(&scratch_path, false),
        ],
    )?;
    let kernel = std::fs::read(&guest.kernel).map_err(|e| format!("{}: {e}", guest.kernel))?;
    board
        .machine
        .boot_linux(&LinuxImage {
            kernel: &kernel,
            initrd: None,
            cmdline: CMDLINE,
        })
        .map_err(|e| format!("{}: {e}", guest.kernel))?;

    let limits = Limits::new(u64::MAX, WALL);
    let mut agent = Agent::default();
    match wait_for_agent(&mut board, &mut agent, limits, "Ready", &mut |_| {})? {
        Response::Ready { .. } => {}
        other => {
            return Err(format!(
                "the agent's first message was {other:?}, not Ready"
            ));
        }
    }
    log(format!(
        "guest booted after {} instructions",
        board.machine.hart.instret
    ));
    Ok(Booted {
        board,
        agent,
        limits,
        scratch,
    })
}

/// Runs `command` in a container made from the image disk at `image_disk`,
/// and returns the `.pyc` files it wrote, as a tar archive.
///
/// # Errors
/// If the guest cannot be booted, the container fails (its output is in the
/// message) or the archive cannot be made.
pub fn compile(
    guest: &Guest,
    image_disk: &Path,
    command: &[String],
    log: &mut dyn FnMut(String),
) -> Result<(Archive, Cost), String> {
    let started = Instant::now();
    let Booted {
        mut board,
        mut agent,
        limits,
        scratch,
    } = boot(guest, image_disk, log)?;

    // The bundle: the image disk under an overlay, with the compile as its command.
    let mut argv: Vec<String> = [
        "rvpod-image-bundle",
        "/dev/vdb",
        BUNDLE_DIR,
        "--entrypoint",
        "--",
    ]
    .map(str::to_owned)
    .into();
    argv.extend(command.iter().cloned());
    let prepared = call(&mut board, &mut agent, limits, &run(1, argv))?;
    expect_ok(&prepared, "making the bundle")?;

    // The compile, as a container on a terminal; its output is only errors.
    let begun = board.machine.hart.instret;
    log(format!("running {}", command.join(" ")));
    let (status, output) = session(
        &mut board,
        &mut agent,
        limits,
        &Request::Container {
            id: 2,
            name: CONTAINER.to_owned(),
            bundle: format!("{BUNDLE_DIR}/bundle"),
            rows: 24,
            cols: 80,
        },
    )?;
    let compile_instret = board.machine.hart.instret - begun;
    if status != 0 {
        return Err(format!(
            "compiling Python's library failed (status {status}) after {compile_instret} instructions:\n{}",
            String::from_utf8_lossy(&output).trim()
        ));
    }
    if !output.is_empty() {
        log(format!(
            "compileall said: {}",
            String::from_utf8_lossy(&output).trim()
        ));
    }

    // What the compile wrote is the overlay's upper layer: archive its `.pyc`
    // files to the scratch disk.
    let archived = call(
        &mut board,
        &mut agent,
        limits,
        &run(
            3,
            [
                "sh",
                "-c",
                &format!(
                    "cd {BUNDLE_DIR}/upper && find . -type f -name '*.pyc' | tar -c -T - -f /dev/vdc"
                ),
            ]
            .map(str::to_owned)
            .into(),
        ),
    )?;
    expect_ok(&archived, "archiving the bytecode")?;

    let Some(HostDisk::Cow(disk)) = board.disks.pop() else {
        return Err("the scratch disk is not a copy-on-write disk".to_owned());
    };
    let cost = Cost {
        instret: board.machine.hart.instret,
        compile_instret,
        wall: started.elapsed(),
    };
    Ok((
        Archive {
            disk,
            position: 0,
            size: SCRATCH_MIB << 20,
            _scratch: scratch,
        },
        cost,
    ))
}

fn run(id: u32, argv: Vec<String>) -> Request {
    Request::Run {
        id,
        argv,
        timeout_ms: 0,
    }
}

/// Sends `request` and returns the agent's next message that is not session
/// traffic (there is none while only `Run`s are going).
fn call(
    board: &mut Board,
    agent: &mut Agent,
    limits: Limits,
    request: &Request,
) -> Result<Response, String> {
    Agent::send(&mut board.machine, request);
    wait_for_agent(board, agent, limits, &format!("{request:?}"), &mut |_| {})
}

fn expect_ok(response: &Response, what: &str) -> Result<(), String> {
    match response {
        Response::Exited { status: 0, .. } => Ok(()),
        Response::Exited {
            status,
            stdout,
            stderr,
            ..
        } => Err(format!(
            "{what} failed (status {status}): {}{}",
            String::from_utf8_lossy(stdout),
            String::from_utf8_lossy(stderr)
        )),
        other => Err(format!("{what}: the agent answered {other:?}")),
    }
}

/// Starts a session with `request`, acknowledges its output as it arrives,
/// and returns its exit status and everything it printed.
fn session(
    board: &mut Board,
    agent: &mut Agent,
    limits: Limits,
    request: &Request,
) -> Result<(i32, Vec<u8>), String> {
    Agent::send(&mut board.machine, request);
    let mut output = Vec::new();
    loop {
        match wait_for_agent(board, agent, limits, "the container to end", &mut |_| {})? {
            Response::Output { session, data } => {
                let bytes = u32::try_from(data.len()).unwrap_or(u32::MAX);
                // The window: the agent stops reading a terminal that has
                // 64 KiB of output nobody has taken.
                Agent::send(&mut board.machine, &Request::OutputTaken { session, bytes });
                output.extend(data.into_iter().filter(|b| *b != b'\r'));
            }
            Response::SessionExited { status, .. } => return Ok((status, output)),
            Response::Error { message, .. } => return Err(format!("the agent refused: {message}")),
            _ => {}
        }
    }
}
