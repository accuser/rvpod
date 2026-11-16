//! Building and restoring snapshots natively: the host side of
//! `rvpod snapshot` and `rvpod linux --restore`.
//!
//! The builder boots the guest until its agent says `Ready`, has it `sync`
//! the disks, and writes the snapshot. For that to be sound the guest's disk
//! must not be the image file itself: Alpine mounts its root read-write, so
//! booting changes the superblock and the journal, and the guest's RAM
//! describes the disk *with* those changes. So every disk goes through a
//! copy-on-write layer ([`CowDisk`] over the image, or a [`ChunkedDisk`] over
//! in-memory stores seeded from a chunk directory); the image on the host is
//! never written, and the snapshot carries the blocks the guest wrote. A
//! restore recreates that overlay over the same image, which it checks by
//! identity (the chunk manifest's id; for a plain image, the id of its
//! chunking at the default chunk size, so the same image has the same
//! identity either way).
//!
//! After a restore the guest's agent does not send `Ready` again: a host
//! sends `Ping` and waits for `Pong` ([`Agent`]).
//!
//! Every guest restored from one snapshot starts with the same kernel
//! random-number state, so [`restore`] makes the agent reseed it, with bytes
//! from the host's generator, before it returns and before anything else is
//! said to the guest ([`Board::reseed`]). [`restore_unseeded`] is the
//! restore alone, for tests and tools that need the state as it was saved.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rvpod_agent_protocol::{Deframer, RESEED_MAX, RESEED_MIN, Request, Response, frame};
use rvpod_devices::virtio::Block;
use rvpod_devices::virtio::{Entropy, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome};
use rvpod_snapshot::{Compressor, DiskSlot, Snapshot};
use rvpod_storage::manifest::to_hex;
use rvpod_storage::{
    ChunkedDisk, CowDisk, DEFAULT_CHUNK_KIB, DiskFiles, Manifest, MemoryStore, OverlayDisk, Shared,
    chunk_image,
};

use crate::host::{FileDisk, OsEntropy};

/// How many bytes of host entropy a restore sends the guest (at least
/// [`RESEED_MIN`]: 512 bits is the kernel's generator's whole key and more).
pub const RESEED_BYTES: usize = 64;
const _: () = assert!(RESEED_BYTES >= RESEED_MIN && RESEED_BYTES <= RESEED_MAX);

/// What the guest's agent did with the entropy of a reseed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reseeded {
    /// The kernel credited the bytes as entropy.
    pub credited: bool,
    /// The kernel's generator reseeded from them at once.
    pub reseeded: bool,
}

/// Steps between the host's looks at the machine while it waits.
const SLICE: u64 = 500_000;

/// Where a disk's base image comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskSource {
    /// A raw image file, read-only underneath a copy-on-write layer.
    Image(String),
    /// A directory made by `rvpod chunk-image`: `manifest.json` and
    /// `chunks/<sha256>`.
    Chunked(String),
}

/// One disk to attach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSpec {
    pub source: DiskSource,
    /// The device is read-only: the guest's writes are refused.
    pub read_only: bool,
}

/// A disk as the host holds it while the machine owns the device.
#[derive(Debug)]
pub enum HostDisk {
    Cow(Shared<CowDisk>),
    Chunked {
        disk: Shared<ChunkedDisk>,
        chunks: PathBuf,
    },
}

impl HostDisk {
    /// Opens the disk for `spec`, and makes the virtio-blk device for it.
    fn open(spec: &DiskSpec, index: usize) -> Result<(Self, Block), String> {
        let id = format!("rvpod-disk{index}");
        match &spec.source {
            DiskSource::Image(path) => {
                let base = FileDisk::open(path, true)?;
                let identity = image_identity(path)?;
                let disk = Shared::new(CowDisk::new(Box::new(base), identity));
                let block = Block::new(Box::new(disk.clone()), spec.read_only, &id);
                Ok((Self::Cow(disk), block))
            }
            DiskSource::Chunked(dir) => {
                let manifest = Path::new(dir).join("manifest.json");
                let bytes =
                    std::fs::read(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
                let manifest = Manifest::parse(&bytes).map_err(|e| format!("{dir}: {e}"))?;
                let (disk, _) = ChunkedDisk::open(
                    manifest,
                    DiskFiles {
                        cache_data: Box::new(MemoryStore::new()),
                        cache_map: Box::new(MemoryStore::new()),
                        overlay_data: Box::new(MemoryStore::new()),
                        overlay_map: Box::new(MemoryStore::new()),
                    },
                )
                .map_err(|e| format!("{dir}: {e}"))?;
                let disk = Shared::new(disk);
                let block = Block::new(Box::new(disk.clone()), spec.read_only, &id);
                Ok((
                    Self::Chunked {
                        disk,
                        chunks: Path::new(dir).join("chunks"),
                    },
                    block,
                ))
            }
        }
    }

    /// A handle for the snapshot code to export or replace the overlay.
    fn overlay(&self) -> Box<dyn OverlayDisk> {
        match self {
            Self::Cow(disk) => Box::new(disk.clone()),
            Self::Chunked { disk, .. } => Box::new(disk.clone()),
        }
    }

    /// Fetches the chunks the disk is waiting for and kicks the guest's
    /// request, as the browser's worker does. Nothing to do for a disk
    /// whose data is all at hand.
    fn serve(&self, machine: &mut Machine, slot: usize) -> Result<(), String> {
        let Self::Chunked { disk, chunks } = self else {
            return Ok(());
        };
        let wanted = disk.lock().take_wanted();
        for index in wanted {
            let Some(name) = disk.lock().chunk_name(index) else {
                continue;
            };
            let path = chunks.join(&name);
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            disk.lock()
                .supply(index, &bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            machine.kick_virtio(slot, 0);
        }
        Ok(())
    }
}

/// The identity of a plain image: its chunk manifest's id at the default
/// chunk size. Reads the whole file, so it takes a moment for a large one.
///
/// # Errors
/// The path and the reason it could not be read or is not a whole number of
/// 4 KiB blocks.
pub fn image_identity(path: &str) -> Result<[u8; 32], String> {
    let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let size = file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
    let made = chunk_image(BufReader::new(file), size, DEFAULT_CHUNK_KIB, |_, _| Ok(()))
        .map_err(|e| format!("{path}: {e}"))?;
    Ok(*made.manifest.id())
}

/// A machine and the host's handles on its disks (slot `n` is
/// `disks[n]`).
#[derive(Debug)]
pub struct Board {
    pub machine: Machine,
    pub disks: Vec<HostDisk>,
    /// Set by [`restore`] once the guest has been reseeded.
    pub reseeded: Option<Reseeded>,
    /// The guest's network, host side, if it has one: pumped with every
    /// slice [`Board::pump`] runs. A board has the interface either way (the
    /// layout of a snapshot depends on it), and without this nothing answers
    /// the guest on it.
    #[cfg(not(target_family = "wasm"))]
    pub net: Option<rvpod_relay::HostNet>,
}

impl Board {
    /// A machine with `ram_mib` MiB, the disks of `specs` in the first
    /// slots, then an entropy source, then the agent channel, then the
    /// network interface: the layout a
    /// snapshot taken here is restored into.
    ///
    /// # Errors
    /// A disk that cannot be opened.
    pub fn new(ram_mib: usize, specs: &[DiskSpec]) -> Result<Self, String> {
        let mut machine = Machine::new(ram_mib << 20);
        let mut disks = Vec::new();
        for (index, spec) in specs.iter().enumerate() {
            let (disk, block) = HostDisk::open(spec, index)?;
            machine
                .add_virtio(Box::new(block))
                .map_err(|e| e.to_string())?;
            disks.push(disk);
        }
        match OsEntropy::open() {
            Ok(source) => {
                machine
                    .add_virtio(Box::new(Rng::new(Box::new(source))))
                    .map_err(|e| e.to_string())?;
            }
            Err(e) => eprintln!("rvpod: no virtio-rng device: /dev/urandom: {e}"),
        }
        machine.add_agent_channel().map_err(|e| e.to_string())?;
        // The network interface is always there (the browser's machine has
        // it whether or not networking is on), so snapshots agree on it.
        machine
            .add_net(rvpod_net::GUEST_MAC)
            .map_err(|e| e.to_string())?;
        // A Linux guest makes its SBI calls to the host. A snapshot does not
        // carry this (it is the host's setting), so a restored board needs it
        // as much as a booted one.
        machine.hart.sbi_in_host = true;
        Ok(Self {
            machine,
            disks,
            reseeded: None,
            #[cfg(not(target_family = "wasm"))]
            net: None,
        })
    }

    /// Runs the machine for one slice and serves what its disks wait for.
    ///
    /// # Errors
    /// A chunk that cannot be read or does not verify.
    pub fn pump(&mut self) -> Result<Outcome, String> {
        let outcome = self.machine.run(SLICE, |_| {});
        serve_all(&self.disks, &mut self.machine)?;
        #[cfg(not(target_family = "wasm"))]
        if let Some(net) = &mut self.net {
            net.pump(&mut self.machine);
        }
        Ok(outcome)
    }

    /// Handles the snapshot code uses to export or replace each disk's
    /// overlay.
    fn overlays(&self) -> Vec<Box<dyn OverlayDisk>> {
        self.disks.iter().map(HostDisk::overlay).collect()
    }

    /// Writes a snapshot of the machine and its disks.
    ///
    /// # Errors
    /// The snapshot crate's reason.
    pub fn save(&self, compressor: &dyn Compressor) -> Result<Vec<u8>, rvpod_snapshot::Error> {
        let mut overlays = self.overlays();
        let mut slots = disk_slots(&mut overlays);
        rvpod_snapshot::save(&self.machine, &mut slots, compressor)
    }

    /// Has the guest's agent mix `entropy` into the kernel's random-number
    /// generator, and waits for its answer. Run the guest only through
    /// this, so nothing else is said to it first.
    ///
    /// # Errors
    /// The guest did not answer in time, stopped, or its agent refused (an
    /// agent too old to know the request says so).
    pub fn reseed(&mut self, entropy: &[u8], limits: Limits) -> Result<Reseeded, String> {
        const ID: u32 = 1;
        let mut agent = Agent::default();
        Agent::send(
            &mut self.machine,
            &Request::Reseed {
                id: ID,
                entropy: entropy.to_vec(),
            },
        );
        match wait_for_agent(self, &mut agent, limits, "Reseeded", &mut |_| {})? {
            Response::Reseeded {
                id: ID,
                credited,
                reseeded,
            } => Ok(Reseeded { credited, reseeded }),
            Response::Error { message, .. } => {
                Err(format!("the guest's agent could not reseed it: {message}"))
            }
            other => Err(format!("the agent answered a reseed with {other:?}")),
        }
    }

    /// Sets the guest's clock to the host's, with the agent's `date` command,
    /// and waits for it. A guest has no clock of its own, and a restored one
    /// has the date it was snapshotted at, which TLS would refuse a
    /// certificate over. Run the guest only through this, as with
    /// [`Board::reseed`].
    ///
    /// # Errors
    /// The guest did not answer in time, stopped, or ran no `date`.
    pub fn set_clock(&mut self, unix_seconds: u64, limits: Limits) -> Result<(), String> {
        const ID: u32 = 2;
        let mut agent = Agent::default();
        Agent::send(
            &mut self.machine,
            &Request::Run {
                id: ID,
                argv: ["date", "-u", "-s", &format!("@{unix_seconds}")]
                    .map(str::to_owned)
                    .into(),
                timeout_ms: 10_000,
            },
        );
        match wait_for_agent(self, &mut agent, limits, "date", &mut |_| {})? {
            Response::Exited {
                id: ID, status: 0, ..
            } => Ok(()),
            Response::Exited {
                id: ID,
                status,
                stderr,
                ..
            } => Err(format!(
                "setting the guest's clock failed ({status}): {}",
                String::from_utf8_lossy(&stderr)
            )),
            other => Err(format!("the agent answered `date` with {other:?}")),
        }
    }

    /// Restores `snapshot` into the machine and its disks. The guest's
    /// random-number state is then the same as every other restore of it;
    /// see [`Board::reseed`] and [`restore`].
    ///
    /// # Errors
    /// The snapshot crate's reason; the machine and disks are then as they
    /// were.
    pub fn restore(&mut self, snapshot: &Snapshot<'_>) -> Result<(), rvpod_snapshot::Error> {
        let mut overlays = self.overlays();
        let mut slots = disk_slots(&mut overlays);
        snapshot.restore(&mut self.machine, &mut slots)
    }
}

/// Each overlay with its slot (slot `n` holds disk `n`).
fn disk_slots(overlays: &mut [Box<dyn OverlayDisk>]) -> Vec<DiskSlot<'_>> {
    overlays
        .iter_mut()
        .enumerate()
        .map(|(slot, disk)| DiskSlot {
            slot,
            disk: &mut **disk,
        })
        .collect()
}

/// Serves every chunked disk's waiting requests.
///
/// # Errors
/// A chunk that cannot be read or does not verify.
pub fn serve_all(disks: &[HostDisk], machine: &mut Machine) -> Result<(), String> {
    for (slot, disk) in disks.iter().enumerate() {
        disk.serve(machine, slot)?;
    }
    Ok(())
}

/// The host's end of the agent channel.
#[derive(Debug, Default)]
pub struct Agent(Deframer);

impl Agent {
    /// Takes whatever the agent has sent and returns the next message, if a
    /// whole one has arrived.
    pub fn poll(&mut self, machine: &mut Machine) -> Option<Response> {
        let (bytes, starts) = machine.agent_receive_sessions();
        self.0.push_sessions(&bytes, &starts);
        self.0
            .next_payload()
            .and_then(|payload| Response::decode(&payload).ok())
    }

    /// Sends `request`.
    ///
    /// # Panics
    /// If the channel's buffer cannot take it (requests are small).
    pub fn send(machine: &mut Machine, request: &Request) {
        let bytes = frame(&request.encode());
        assert_eq!(
            machine.agent_send(&bytes),
            bytes.len(),
            "the agent channel is full"
        );
    }
}

/// What a wait may cost before it is given up on.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub steps: u64,
    pub deadline: Instant,
}

impl Limits {
    #[must_use]
    pub fn new(steps: u64, wall: Duration) -> Self {
        Self {
            steps,
            deadline: Instant::now() + wall,
        }
    }
}

/// Runs the board until the agent sends a message, forwarding the guest's
/// console to `console`.
///
/// # Errors
/// If the guest stops, or the limits run out first.
pub fn wait_for_agent(
    board: &mut Board,
    agent: &mut Agent,
    limits: Limits,
    waiting_for: &str,
    console: &mut dyn FnMut(&[u8]),
) -> Result<Response, String> {
    let start = board.machine.hart.instret;
    loop {
        if let Some(response) = agent.poll(&mut board.machine) {
            return Ok(response);
        }
        if board.machine.hart.instret - start >= limits.steps || Instant::now() >= limits.deadline {
            return Err(format!(
                "nothing from the agent while waiting for {waiting_for}"
            ));
        }
        match board.pump()? {
            Outcome::StepLimit | Outcome::Idle => {}
            other => {
                // What the guest said last may be waiting in the channel (a
                // guest that answers and powers off in one slice).
                if let Some(response) = agent.poll(&mut board.machine) {
                    return Ok(response);
                }
                return Err(format!(
                    "the guest stopped ({other:?}) while waiting for {waiting_for}"
                ));
            }
        }
        let output = board.machine.console_output();
        if !output.is_empty() {
            console(&output);
        }
    }
}

/// What to build a snapshot from.
#[derive(Clone, Copy, Debug)]
pub struct Build<'a> {
    pub kernel: &'a [u8],
    pub initrd: Option<&'a [u8]>,
    pub cmdline: &'a str,
    pub ram_mib: usize,
    pub disks: &'a [DiskSpec],
    /// Ask the guest to `sync` its disks before the snapshot, so its own
    /// state is as clean as practical: dirty pages written back, the journal
    /// committed.
    pub sync: bool,
    /// Run on, after the sync, until the guest's console ends with this
    /// text (the shell's prompt, for a snapshot a person will be given: the
    /// agent's `Ready` can come before the shell has printed it).
    pub wait_for: Option<&'a str>,
    /// Start the image's container (on the second disk) and run on until its
    /// terminal shows the text: the snapshot is then of a machine with the
    /// program running, which the page adopts.
    pub container: Option<ContainerBuild<'a>>,
    pub limits_wall: Duration,
    pub max_steps: u64,
}

/// The container to snapshot running.
#[derive(Clone, Copy, Debug)]
pub struct ContainerBuild<'a> {
    /// Run on until the container's terminal output ends with this (the
    /// REPL's `>>> `).
    pub wait_for: &'a str,
}

/// A container the snapshot was taken with running, as the descriptor tells
/// the page: what its terminal showed (to draw again) and where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: String,
    pub bundle: String,
    pub session: u32,
    pub screen: Vec<u8>,
}

/// Where the guest's `rvpod-image-bundle` is told to make the bundle, and
/// what the container is called: the page (`web/src/container.ts`) uses the same.
pub const BUNDLE_DIR: &str = "/run/image";
pub const CONTAINER_NAME: &str = "image";
/// The terminal the container is started on, until the page resizes it.
const ROWS: u16 = 24;
const COLS: u16 = 80;

/// A snapshot and what making it cost.
#[derive(Debug)]
pub struct Built {
    pub bytes: Vec<u8>,
    /// Instructions the guest retired.
    pub instret: u64,
    /// Guest time at the snapshot, in `mtime` ticks.
    pub guest_ticks: u64,
    /// Wall time to boot to `Ready` (and `sync`).
    pub boot: Duration,
    /// Wall time to write the snapshot, compressing included.
    pub save: Duration,
    /// The container that was running, if one was asked for.
    pub container: Option<ContainerInfo>,
}

/// Boots the guest until its agent reports ready, optionally has it `sync`,
/// and writes the snapshot.
///
/// # Errors
/// If a disk cannot be opened, the guest does not become ready within the
/// limits, or the snapshot cannot be written.
pub fn build(
    spec: &Build<'_>,
    compressor: &dyn Compressor,
    console: &mut dyn FnMut(&[u8]),
) -> Result<Built, String> {
    let mut board = Board::new(spec.ram_mib, spec.disks)?;
    board
        .machine
        .boot_linux(&LinuxImage {
            kernel: spec.kernel,
            initrd: spec.initrd,
            cmdline: spec.cmdline,
        })
        .map_err(|e| format!("the kernel: {e}"))?;

    // What the console showed last, to know whether it ends with the prompt.
    let tail = std::cell::RefCell::new(Vec::<u8>::new());
    let mut console = |bytes: &[u8]| {
        let mut tail = tail.borrow_mut();
        tail.extend_from_slice(bytes);
        let excess = tail.len().saturating_sub(256);
        tail.drain(..excess);
        console(bytes);
    };

    let started = Instant::now();
    let limits = Limits::new(spec.max_steps, spec.limits_wall);
    let mut agent = Agent::default();
    match wait_for_agent(&mut board, &mut agent, limits, "Ready", &mut console)? {
        Response::Ready { .. } => {}
        other => {
            return Err(format!(
                "the agent's first message was {other:?}, not Ready"
            ));
        }
    }
    if spec.sync {
        Agent::send(
            &mut board.machine,
            &Request::Run {
                id: 1,
                argv: vec!["sync".to_owned()],
                timeout_ms: 60_000,
            },
        );
        match wait_for_agent(&mut board, &mut agent, limits, "sync", &mut console)? {
            Response::Exited { status: 0, .. } => {}
            other => return Err(format!("sync did not succeed: {other:?}")),
        }
    }
    // Leave nothing for the host to read in the snapshot: its console and
    // agent buffers hold bytes the host would otherwise see twice.
    console(&board.machine.console_output());
    if let Some(text) = spec.wait_for {
        while !ends_with_text(&tail.borrow(), text.as_bytes()) {
            if board.machine.hart.instret >= spec.max_steps || Instant::now() >= limits.deadline {
                return Err(format!("the console never ended with {text:?}"));
            }
            match board.pump()? {
                Outcome::StepLimit | Outcome::Idle => {}
                other => {
                    return Err(format!(
                        "the guest stopped ({other:?}) while waiting for {text:?}"
                    ));
                }
            }
            console(&board.machine.console_output());
        }
    }
    let container = match spec.container {
        Some(wanted) => Some(start_container(
            &mut board,
            &mut agent,
            limits,
            wanted.wait_for,
            &mut console,
        )?),
        None => None,
    };
    console(&board.machine.console_output());
    drop(board.machine.agent_receive());
    // And nothing in flight: a disk read waiting for a chunk finishes first.
    for _ in 0..1000 {
        if board.machine.check_quiescent().is_ok() {
            break;
        }
        board.pump()?;
    }
    let boot = started.elapsed();

    let saving = Instant::now();
    let bytes = board
        .save(compressor)
        .map_err(|e| format!("saving the snapshot: {e}"))?;
    Ok(Built {
        bytes,
        instret: board.machine.hart.instret,
        guest_ticks: board.machine.time(),
        boot,
        save: saving.elapsed(),
        container,
    })
}

/// Makes the image's bundle, starts its container on a terminal and runs on
/// until the terminal's output ends with `wait_for`, acknowledging the output
/// as the host does, so that the agent's window is whole in the snapshot.
fn start_container(
    board: &mut Board,
    agent: &mut Agent,
    limits: Limits,
    wait_for: &str,
    console: &mut dyn FnMut(&[u8]),
) -> Result<ContainerInfo, String> {
    Agent::send(
        &mut board.machine,
        &Request::Run {
            id: 2,
            argv: ["rvpod-image-bundle", "/dev/vdb", BUNDLE_DIR]
                .map(str::to_owned)
                .into(),
            timeout_ms: 120_000,
        },
    );
    match wait_for_agent(board, agent, limits, "rvpod-image-bundle", console)? {
        Response::Exited { status: 0, .. } => {}
        Response::Exited {
            status,
            stdout,
            stderr,
            ..
        } => {
            return Err(format!(
                "rvpod-image-bundle failed ({status}): {}{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            ));
        }
        other => return Err(format!("rvpod-image-bundle: the agent answered {other:?}")),
    }
    let bundle = format!("{BUNDLE_DIR}/bundle");
    Agent::send(
        &mut board.machine,
        &Request::Container {
            id: 3,
            name: CONTAINER_NAME.to_owned(),
            bundle: bundle.clone(),
            rows: ROWS,
            cols: COLS,
        },
    );
    let session = match wait_for_agent(board, agent, limits, "the container to start", console)? {
        Response::Started { session, .. } => session,
        other => return Err(format!("the container did not start: {other:?}")),
    };
    let mut screen = Vec::new();
    let taken = |board: &mut Board, response: Response| match response {
        Response::Output { session: s, data } if s == session => {
            let bytes = u32::try_from(data.len()).unwrap_or(u32::MAX);
            Agent::send(&mut board.machine, &Request::OutputTaken { session, bytes });
            Ok(Some(data))
        }
        Response::SessionExited { status, .. } => Err(format!(
            "the container exited (status {status}) before its terminal showed {wait_for:?}"
        )),
        Response::Error { message, .. } => Err(format!("the agent refused: {message}")),
        _ => Ok(None),
    };
    while !ends_with_text(&screen, wait_for.as_bytes()) {
        let response = wait_for_agent(board, agent, limits, wait_for, console)?;
        if let Some(data) = taken(board, response)? {
            screen.extend_from_slice(&data);
        }
    }
    // Whatever the program printed after its prompt (a terminal query, say)
    // is taken too, so nothing is left in flight. This is by count (200 turns
    // of the machine, which is far more than a prompt's trailing output
    // needs), not by quiet: a program that went on printing would be cut
    // off, and its screen would be of the middle.
    //
    // Both this and the wait above are for an image whose prompt is known
    // (`--wait-for`, `>>> ` for Python): the first match of the text ends the
    // wait, so an image that prints the same text earlier (a banner, a
    // doctest) needs a more particular one.
    for _ in 0..200 {
        board.pump()?;
        while let Some(response) = agent.poll(&mut board.machine) {
            if let Some(data) = taken(board, response)? {
                screen.extend_from_slice(&data);
            }
        }
    }
    Ok(ContainerInfo {
        name: CONTAINER_NAME.to_owned(),
        bundle,
        session,
        screen,
    })
}

/// Whether `console` ends with `text`, ignoring terminal control sequences
/// after it. Alpine's shell follows its prompt with a query for the cursor
/// position (`ESC [ 6 n`), which nothing answers when the builder is the host.
fn ends_with_text(console: &[u8], text: &[u8]) -> bool {
    let mut end = console.len();
    loop {
        if console[..end].ends_with(text) {
            return true;
        }
        // Drop a trailing `ESC [ <parameters> <final byte>`.
        let Some(&last) = console[..end].last() else {
            return false;
        };
        if !(0x40..=0x7e).contains(&last) {
            return false;
        }
        let params = console[..end - 1]
            .iter()
            .rev()
            .take_while(|b| (0x20..=0x3f).contains(*b))
            .count();
        let start = end - 1 - params;
        if start >= 2 && console[start - 2..start] == [0x1b, b'['] {
            end = start - 2;
        } else {
            return false;
        }
    }
}

/// The small JSON file that goes beside a snapshot for the browser: what the
/// page needs to know before it downloads one. The identity, disk and RAM
/// size let it skip a snapshot that cannot be restored without fetching it;
/// the size and SHA-256 let it verify what it fetched, or what it cached.
/// Everything here is also in the snapshot itself, which a restore checks
/// again: this is a hint the page may act on early, never what it trusts.
///
/// `file` is the snapshot's name relative to this file.
///
/// # Errors
/// If `bytes` is not a snapshot of this build.
pub fn descriptor(file: &str, bytes: &[u8]) -> Result<String, String> {
    descriptor_with(file, bytes, None)
}

/// [`descriptor`], with the container the snapshot was taken with running:
/// its session and what its terminal showed (base64).
///
/// # Errors
/// If `bytes` is not a snapshot of this build.
pub fn descriptor_with(
    file: &str,
    bytes: &[u8],
    container: Option<&ContainerInfo>,
) -> Result<String, String> {
    let snapshot = Snapshot::parse(bytes).map_err(|e| e.to_string())?;
    let info = snapshot.info().map_err(|e| e.to_string())?;
    let disks: Vec<serde_json::Value> = info
        .disks
        .iter()
        .map(|d| {
            serde_json::json!({
                "slot": d.slot,
                "id": to_hex(&d.base_id),
                "size": d.image_size,
                "overlayBlocks": d.blocks,
            })
        })
        .collect();
    let mut descriptor = serde_json::json!({
        "format": rvpod_snapshot::FORMAT_VERSION,
        "file": file,
        "bytes": bytes.len(),
        "sha256": to_hex(&rvpod_storage::manifest::sha256(bytes)),
        "emulator": info.emulator,
        "identity": rvpod_snapshot::identity_of(&info.emulator),
        "ramMiB": (info.ram.pages * 4096) >> 20,
        "disks": disks,
    });
    if let Some(c) = container {
        descriptor["container"] = serde_json::json!({
            "name": c.name,
            "bundle": c.bundle,
            "session": c.session,
            "screen": base64(&c.screen),
        });
    }
    let mut text = serde_json::to_string_pretty(&descriptor).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

/// Standard base64, with padding: the descriptor's way of holding bytes.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// How a restore failed.
#[derive(Debug)]
pub enum RestoreFailure {
    /// The snapshot is from another build of the emulator, another format,
    /// or not a snapshot at all: nothing is wrong with the host's setup, and
    /// a cold boot is the right fallback.
    Stale(String),
    /// Anything else: the host attached something different, or the file is
    /// damaged.
    Failed(String),
}

impl std::fmt::Display for RestoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Stale(why) | Self::Failed(why)) = self;
        f.write_str(why)
    }
}

/// The RAM size a snapshot was taken with, in MiB.
///
/// # Errors
/// If the bytes are not a valid snapshot for this build.
pub fn snapshot_ram_mib(bytes: &[u8]) -> Result<usize, RestoreFailure> {
    let snapshot = Snapshot::parse(bytes).map_err(|e| classify(&e))?;
    let info = snapshot.info().map_err(|e| classify(&e))?;
    Ok(usize::try_from((info.ram.pages * 4096) >> 20).unwrap_or(usize::MAX))
}

fn classify(error: &rvpod_snapshot::Error) -> RestoreFailure {
    use rvpod_snapshot::Error;
    let why = error.to_string();
    match error {
        Error::BadMagic | Error::UnsupportedFormat { .. } | Error::EmulatorMismatch { .. } => {
            RestoreFailure::Stale(why)
        }
        _ => RestoreFailure::Failed(why),
    }
}

/// Builds a board for `disks` and restores `bytes` into it. `ram_mib`
/// defaults to the snapshot's.
///
/// # Errors
/// [`RestoreFailure::Stale`] for a snapshot this build cannot use;
/// [`RestoreFailure::Failed`] for anything else.
pub fn restore_unseeded(
    bytes: &[u8],
    ram_mib: Option<usize>,
    disks: &[DiskSpec],
) -> Result<Board, RestoreFailure> {
    let snapshot = Snapshot::parse(bytes).map_err(|e| classify(&e))?;
    let ram_mib = match ram_mib {
        Some(n) => n,
        None => snapshot_ram_mib(bytes)?,
    };
    let mut board = Board::new(ram_mib, disks).map_err(RestoreFailure::Failed)?;
    board.restore(&snapshot).map_err(|e| classify(&e))?;
    Ok(board)
}

/// [`restore_unseeded`], then sets the guest's clock (see
/// [`Board::set_clock`]) and reseeds the guest's kernel random-number
/// generator from the host's (see [`Board::reseed`]) before anything else
/// talks to it. Use this for a guest that will run: otherwise every guest
/// restored from the snapshot would produce the same "random" numbers, keys
/// and identifiers.
///
/// # Errors
/// As [`restore_unseeded`]; [`RestoreFailure::Failed`] if the host has no
/// entropy to send or the guest's agent does not reseed it.
pub fn restore(
    bytes: &[u8],
    ram_mib: Option<usize>,
    disks: &[DiskSpec],
) -> Result<Board, RestoreFailure> {
    let mut board = restore_unseeded(bytes, ram_mib, disks)?;
    let mut entropy = [0u8; RESEED_BYTES];
    let mut source = OsEntropy::open().map_err(|e| {
        RestoreFailure::Failed(format!("no host entropy to reseed the guest with: {e}"))
    })?;
    if !source.fill(&mut entropy) {
        return Err(RestoreFailure::Failed(
            "the host's random-number generator failed".to_owned(),
        ));
    }
    let limits = Limits::new(2_000_000_000, Duration::from_mins(1));
    let reseeded = board
        .reseed(&entropy, limits)
        .map_err(RestoreFailure::Failed)?;
    board.reseeded = Some(reseeded);
    // The guest's calendar is the snapshot's: bring it up to date, as a TLS
    // client needs.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Err(e) = board.set_clock(now, limits) {
        eprintln!("rvpod: {e}");
    }
    Ok(board)
}

/// The compressor `rvpod snapshot` uses: the C zstd library at `level`
/// where it is built, the pure-Rust encoder elsewhere.
#[must_use]
pub fn compressor(level: i32) -> Box<dyn Compressor> {
    #[cfg(not(target_family = "wasm"))]
    {
        struct Native(i32);
        impl Compressor for Native {
            fn compress(&self, data: &[u8]) -> Vec<u8> {
                zstd::bulk::compress(data, self.0).expect("zstd compresses into memory")
            }
        }
        Box::new(Native(level))
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = level;
        Box::new(rvpod_snapshot::PureRust)
    }
}

/// `chunk_name`'s hex form, for messages.
#[must_use]
pub fn hex(id: &[u8; 32]) -> String {
    to_hex(id)
}

#[cfg(test)]
mod tests {
    use super::ends_with_text;

    #[test]
    fn a_prompt_may_be_followed_by_control_sequences_and_nothing_else() {
        let prompt = b"rvpod# ";
        assert!(ends_with_text(b"boot\r\nrvpod# ", prompt));
        assert!(ends_with_text(b"boot\r\nrvpod# \x1b[6n", prompt));
        assert!(ends_with_text(b"rvpod# \x1b[6n\x1b[?25h", prompt));
        assert!(!ends_with_text(b"rvpod# x", prompt));
        assert!(!ends_with_text(b"rvpod# \x1b[6nx", prompt));
        assert!(!ends_with_text(b"init running\r\n", prompt));
        assert!(!ends_with_text(b"", prompt));
    }
}
