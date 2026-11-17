//! rvpod in the browser.
//!
//! The page runs the machine in a dedicated Web Worker, which owns guest
//! RAM. This crate is the thin layer between that worker and
//! [`rvpod_machine::Machine`]: it builds and boots the machine, runs it in
//! slices and reports how each slice ended. The worker's TypeScript
//! (`web/src/worker.ts`) decides *when* to run: it sizes slices to a few
//! milliseconds, sleeps through [`Status::Waiting`], moves console bytes
//! through ring buffers and yields to its event loop between slices. Keeping
//! the machine logic here and the scheduling there means the Rust side is
//! the single source of truth for what the hart does, and the JS side never
//! needs to know what an `Outcome` means beyond the codes below.
//!
//! A page can also restore a snapshot instead of booting ([`Vm::restore`]),
//! which is the point of phase 6: the guest is at its prompt in a fraction of
//! the time a cold boot takes. What makes that safe lives here too: the
//! machine has the same devices in the same slots as the one the snapshot was
//! taken from ([`Vm::attach_disk`], then rng, then the agent's channel), a
//! snapshot is only restored over an overlay that holds nothing of the
//! user's ([`overlay_state`]), and the guest is reseeded before anything else
//! talks to it ([`Vm::begin_reseed`]).
//!
//! [`Vm`] is plain Rust and builds (and is tested) on every target. The
//! wasm-bindgen wrapper around it, `WebVm`, exists only for
//! `wasm32-unknown-unknown`: WASI targets are `wasm32` too, so the gate also
//! requires there to be no operating system.

use rvpod_agent_protocol::{Deframer, RESEED_MAX, RESEED_MIN, Request, Response, frame};
use rvpod_devices::virtio::{Block, Entropy, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome, Reset, TIMEBASE_HZ};
use rvpod_snapshot::{DiskSlot, Phase, RamCheck, RestoreOptions, Snapshot};
use rvpod_storage::{ChunkedDisk, DiskStats, Shared, Store};

pub mod overlay_state;

use overlay_state::{MarkUsed, Marker, OverlayState, PRISTINE};

/// The serial number of the root disk's virtio-blk device. It is part of a
/// snapshot's layout, so it must be the one the snapshot builder gives its
/// first disk (`rvpod-cli`'s `snapshot` module names disk `n`
/// `rvpod-disk<n>`); a test in `rvpod-cli` compares the two machines.
pub const ROOT_DISK_ID: &str = "rvpod-disk0";

/// The serial number of the image disk, the second virtio-blk device (see
/// [`ROOT_DISK_ID`]).
pub const IMAGE_DISK_ID: &str = "rvpod-disk1";

/// Which of the machine's disks a chunk call is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhichDisk {
    /// The root disk, `/dev/vda`.
    Root,
    /// The image disk, `/dev/vdb`.
    Image,
}

/// How a restore failed, so that the page can say why it cold-booted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreKind {
    /// Another build of the emulator, another format, or not a snapshot.
    Identity,
    /// The disk is not the image the snapshot was taken against.
    Disk,
    /// The machine is not the one the snapshot was taken from: RAM size or
    /// devices.
    Layout,
    /// The overlay holds something that is not the host's.
    OverlayInUse,
    /// The file is damaged.
    Damaged,
    /// Storage failed.
    Storage,
}

impl RestoreKind {
    /// A short name, which the page's script switches on.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Disk => "disk",
            Self::Layout => "layout",
            Self::OverlayInUse => "overlay-in-use",
            Self::Damaged => "damaged",
            Self::Storage => "storage",
        }
    }
}

/// A restore that did not happen (or that the machine must be discarded
/// after: see [`Vm::restore`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreFailure {
    pub kind: RestoreKind,
    pub message: String,
}

impl RestoreFailure {
    fn new(kind: RestoreKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn from_snapshot(error: &rvpod_snapshot::Error) -> Self {
        use rvpod_snapshot::Error;
        let kind = match error {
            Error::BadMagic | Error::UnsupportedFormat { .. } | Error::EmulatorMismatch { .. } => {
                RestoreKind::Identity
            }
            Error::DiskIdentity { .. } | Error::Disk { .. } => RestoreKind::Disk,
            Error::Layout(_) | Error::Machine(_) => RestoreKind::Layout,
            Error::Storage(_) => RestoreKind::Storage,
            Error::Truncated
            | Error::BadChecksum { .. }
            | Error::Malformed(_)
            | Error::Corrupt { .. }
            | Error::Decompress { .. }
            | Error::Busy(_) => RestoreKind::Damaged,
        };
        Self::new(kind, error.to_string())
    }
}

impl core::fmt::Display for RestoreFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.message)
    }
}

/// What the guest's agent has said, one message at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    /// Nothing (more) yet.
    None,
    /// The agent started: a cold boot's first message.
    Ready,
    Pong,
    /// The entropy of [`Vm::begin_reseed`] is in the kernel's pool.
    Reseeded {
        credited: bool,
        reseeded: bool,
    },
    /// The agent refused a request (an agent too old to know `Reseed` does),
    /// or could not carry it out. `id` is the request's.
    Failed {
        id: u32,
        message: String,
    },
    /// A command given to the agent with `Run` has ended.
    Exited {
        id: u32,
        status: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// A container or a program was started as a session.
    Started {
        id: u32,
        session: u32,
    },
    /// Terminal output of a session, which the host acknowledges with
    /// [`Vm::agent_output_taken`].
    Output {
        session: u32,
        data: Vec<u8>,
    },
    /// The agent has written `bytes` of a session's input to its terminal.
    InputTaken {
        session: u32,
        bytes: u32,
    },
    /// A session's program has ended.
    SessionExited {
        session: u32,
        status: i32,
    },
    /// A request without a result was carried out.
    Done {
        id: u32,
    },
    /// Something the page does not follow.
    Other,
}

/// How a slice of the machine ended, as a small code the worker can switch on.
///
/// The discriminants are part of the interface with `web/src/schedule.ts`
/// (`Status` there). A test below checks that the two agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// The slice used its whole step budget. Run again.
    Slice = 0,
    /// The guest is in `WFI` and the next timer deadline is
    /// [`Vm::wait_ticks`] away. Wait that long (or for input), then call
    /// [`Vm::advance_time`].
    Waiting = 1,
    /// The guest is in `WFI` and only console input can wake it.
    Idle = 2,
    /// The guest shut down.
    Shutdown = 3,
    /// The guest asked to reboot. The page treats this as a stop: the
    /// machine does not restart itself.
    Reboot = 4,
    /// Something went wrong; see [`Vm::error`].
    Error = 5,
}

/// Converts guest ticks to milliseconds of real time.
#[must_use]
pub fn ticks_to_ms(ticks: u64) -> f64 {
    #[allow(clippy::cast_precision_loss)] // sub-tick precision is irrelevant
    let ticks = ticks as f64;
    ticks * 1000.0 / f64::from(TIMEBASE_HZ)
}

/// Converts `ms` of real waiting into guest ticks, never more than `max`.
///
/// Rounds up: a wait that lasted the whole of [`ticks_to_ms`]`(max)` must
/// come back as exactly `max`. Truncating would give `max - 1` and cost
/// an extra `Waiting { ticks: 1 }` round trip on every wait. The cap stops
/// the rounding, and a late wake, from skipping past a timer.
#[must_use]
pub fn wait_ticks_for(ms: f64, max: u64) -> u64 {
    // Saturating casts: a negative or NaN wait is no wait at all.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ticks = (ms.max(0.0) * f64::from(TIMEBASE_HZ) / 1000.0).ceil() as u64;
    ticks.min(max)
}

/// A booted (or bootable) machine and the last slice's details.
pub struct Vm {
    machine: Machine,
    wait_ticks: u64,
    error: String,
    /// The root disk's virtio slot, and the handle the host keeps on the
    /// disk the machine owns.
    disk: Option<(usize, Shared<ChunkedDisk>)>,
    /// The image disk, a read-only second disk (`/dev/vdb`), the same way.
    image: Option<(usize, Shared<ChunkedDisk>)>,
    /// What says whether the overlay may be restored over.
    marker: Option<Shared<Marker>>,
    /// Entropy for the guest's virtio-rng, attached with the other devices.
    entropy: Option<Box<dyn Entropy + Send>>,
    /// The rng and the agent's channel are attached.
    devices: bool,
    /// What the agent has sent that has not been read as messages yet.
    agent: Deframer,
    /// RAM may hold something: the machine has been booted, run or restored.
    /// A restore into RAM that has not need not clear it.
    ram_dirty: bool,
    /// The guest's network, host side. Until [`Vm::net_start`] it has no
    /// relay and no names: lookups fail and connections are reset at once, so
    /// a guest that uses the interface is told rather than left waiting.
    net: rvpod_net::NetStack,
}

impl core::fmt::Debug for Vm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vm")
            .field("instret", &self.machine.hart.instret)
            .finish_non_exhaustive()
    }
}

impl Vm {
    /// Makes a machine with `ram_mib` MiB of RAM. If `entropy` is given, a
    /// virtio-rng device fed from it is attached with the other devices (see
    /// [`Vm::boot`]).
    ///
    /// # Errors
    /// Never, at present: it is fallible so that a device that can fail to
    /// attach can be added without changing the callers.
    pub fn new(ram_mib: u32, entropy: Option<Box<dyn Entropy + Send>>) -> Result<Self, String> {
        let mut machine = Machine::new((ram_mib as usize) << 20);
        // Sleep through idle time instead of skipping it, as the native
        // runner does: an idle guest then costs no host CPU, and its clock
        // keeps pace with the wall clock.
        machine.pace_idle = true;
        Ok(Self {
            machine,
            wait_ticks: 0,
            error: String::new(),
            disk: None,
            image: None,
            marker: None,
            entropy,
            devices: false,
            agent: Deframer::default(),
            ram_dirty: false,
            net: rvpod_net::NetStack::new(rvpod_relay_protocol::Policy::empty(), 0, 0),
        })
    }

    /// Turns the network on: the production allow-list (and `extra`, more
    /// rules in the allow-list's own format, which only a development page
    /// passes), with a relay to be connected: see [`Vm::net_connecting`].
    ///
    /// # Errors
    /// A message if `extra` is not rules.
    pub fn net_start(&mut self, extra: &str, seed: u64, now_ms: u64) -> Result<(), String> {
        let text = format!("{}\n{extra}\n", rvpod_relay_protocol::ALLOWLIST);
        let policy = rvpod_relay_protocol::Policy::parse(&text)
            .map_err(|e| format!("not an allow-list rule: {}", e.0))?;
        self.net = rvpod_net::NetStack::new(policy, seed, now_ms);
        Ok(())
    }

    /// The transport to the relay is open and its `Hello` is awaited.
    pub fn net_connecting(&mut self) {
        self.net.relay_connecting();
    }

    /// The transport to the relay is gone: every connection is reset and
    /// lookups fail until [`Vm::net_connecting`] again.
    pub fn net_closed(&mut self) {
        self.net.relay_closed();
    }

    /// One message from the relay.
    ///
    /// # Errors
    /// A message if the relay broke the protocol (the stack is then closed:
    /// close the transport).
    pub fn net_message(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.net.relay_message(bytes).map_err(|e| e.to_string())
    }

    /// Moves frames between the guest's interface and the stack, and runs the
    /// stack. Says whether any frame moved.
    pub fn net_pump(&mut self, now_ms: u64) -> bool {
        rvpod_net::pump(&mut self.net, &mut self.machine, now_ms)
    }

    /// What the stack has for the relay, each message preceded by its length
    /// (a `u32`, little-endian). Empty when there is nothing.
    pub fn net_take(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for message in self.net.take_relay_messages() {
            out.extend_from_slice(&(message.len() as u32).to_le_bytes());
            out.extend_from_slice(&message);
        }
        out
    }

    /// 0 with no relay, 1 awaiting its `Hello`, 2 up.
    #[must_use]
    pub fn net_state(&self) -> u32 {
        match self.net.relay_state() {
            rvpod_net::RelayState::Down => 0,
            rvpod_net::RelayState::Waiting => 1,
            rvpod_net::RelayState::Up { .. } => 2,
        }
    }

    /// How long, in milliseconds, until the stack needs to run again, if it does.
    pub fn net_poll_delay(&mut self, now_ms: u64) -> Option<u64> {
        self.net.poll_delay(now_ms)
    }

    /// Attaches `disk` as the guest's root disk, the first virtio-blk device
    /// (`/dev/vda`). `marker` is the file that records whether the overlay
    /// is pristine (see [`overlay_state`]). Do this before [`Vm::boot`] or
    /// [`Vm::restore`], which attach the other devices after it: a snapshot
    /// is of one layout, and this is the same one the snapshot builder makes
    /// (disk, then rng, then the agent's channel).
    ///
    /// # Errors
    /// Returns a message if a disk is already attached or the devices are,
    /// or the marker cannot be read.
    pub fn attach_disk(
        &mut self,
        disk: ChunkedDisk,
        marker: Box<dyn Store + Send>,
    ) -> Result<(), String> {
        if self.disk.is_some() {
            return Err("a disk is already attached".into());
        }
        if self.devices {
            return Err(
                "the disk must be attached before the machine is booted or restored".into(),
            );
        }
        let marker = Shared::new(Marker::open(marker).map_err(|e| e.to_string())?);
        let shared = Shared::new(disk);
        // A leftover `U` on an overlay with no blocks (it was emptied for a
        // new root disk or a damaged map, or the page died between the record
        // and the block) protects nothing. Clearing it keeps the record
        // describing the overlay it sits beside.
        let blocks = shared.lock().stats().overlay_bytes / rvpod_storage::BLOCK;
        if blocks == 0 && marker.lock().byte() == Some(overlay_state::USED) {
            marker.lock().clear().map_err(|e| e.to_string())?;
        }
        let slot = self
            .machine
            .add_virtio(Box::new(Block::new(
                Box::new(MarkUsed::new(shared.clone(), marker.clone())),
                false,
                ROOT_DISK_ID,
            )))
            .map_err(|e| e.to_string())?;
        self.disk = Some((slot, shared));
        self.marker = Some(marker);
        Ok(())
    }

    /// Attaches `disk` as the guest's second disk (`/dev/vdb`), read-only: an
    /// image's disk (see `rvpod image build`). Its overlay is in memory and
    /// stays empty, since the device refuses writes; only its chunk cache is
    /// kept. Do this after [`Vm::attach_disk`] and before [`Vm::boot`] or
    /// [`Vm::restore`], so the layout is the snapshot builder's.
    ///
    /// # Errors
    /// Returns a message if there is no root disk, an image disk is already
    /// attached, or the devices are.
    pub fn attach_image_disk(&mut self, disk: ChunkedDisk) -> Result<(), String> {
        if self.disk.is_none() {
            return Err("the image disk goes after the root disk".into());
        }
        if self.image.is_some() {
            return Err("an image disk is already attached".into());
        }
        if self.devices {
            return Err(
                "the disk must be attached before the machine is booted or restored".into(),
            );
        }
        let shared = Shared::new(disk);
        let slot = self
            .machine
            .add_virtio(Box::new(Block::new(
                Box::new(shared.clone()),
                true,
                IMAGE_DISK_ID,
            )))
            .map_err(|e| e.to_string())?;
        self.image = Some((slot, shared));
        Ok(())
    }

    fn chunked(&self, which: WhichDisk) -> Option<&(usize, Shared<ChunkedDisk>)> {
        match which {
            WhichDisk::Root => self.disk.as_ref(),
            WhichDisk::Image => self.image.as_ref(),
        }
    }

    /// The image disk's identity: its manifest's id.
    #[must_use]
    pub fn image_identity(&self) -> Option<[u8; 32]> {
        use rvpod_storage::OverlayDisk;
        self.image.as_ref().map(|(_, disk)| disk.base_id())
    }

    /// Attaches the rng and the agent's channel, once. They go after the
    /// disk, so the layout is the snapshot builder's whatever the order the
    /// page made its calls in, and a cold boot and a restored machine have the
    /// same one. The agent's channel is on a cold boot too: the guest starts
    /// its agent if it finds the device.
    fn attach_devices(&mut self) -> Result<(), String> {
        if self.devices {
            return Ok(());
        }
        if let Some(source) = self.entropy.take() {
            self.machine
                .add_virtio(Box::new(Rng::new(source)))
                .map_err(|e| e.to_string())?;
        }
        self.machine
            .add_agent_channel()
            .map_err(|e| e.to_string())?;
        // The network interface is always there, like the snapshot builder's:
        // the layout of a snapshot depends on it. Until the page gives it a
        // relay nothing answers on it, and the guest's lookups just time out.
        self.machine
            .add_net(rvpod_net::GUEST_MAC)
            .map_err(|e| e.to_string())?;
        // A Linux guest makes its SBI calls to the host. A snapshot does not
        // carry this (it is the host's setting), so a restored machine needs
        // it as much as a booted one, which gets it from `boot_linux`.
        self.machine.hart.sbi_in_host = true;
        self.devices = true;
        Ok(())
    }

    /// What the overlay holds, or `None` without a disk.
    #[must_use]
    pub fn overlay_state(&self) -> Option<OverlayState> {
        let (_, disk) = self.disk.as_ref()?;
        let blocks = disk.lock().stats().overlay_bytes / rvpod_storage::BLOCK;
        Some(self.marker.as_ref()?.lock().state(blocks))
    }

    /// Empties an overlay that holds only what a restore put there, so a
    /// cold boot starts from the base image. A restore that failed part way
    /// leaves such an overlay.
    ///
    /// # Errors
    /// Returns a message if the overlay is the user's (it is never touched),
    /// or storage fails.
    pub fn discard_imported_overlay(&mut self) -> Result<(), String> {
        use rvpod_storage::{OverlayDelta, OverlayDisk};
        match self.overlay_state() {
            None | Some(OverlayState::Empty) => Ok(()),
            Some(OverlayState::Used) => Err("the overlay holds the guest's own writes".into()),
            Some(OverlayState::Imported) => {
                let Some((_, disk)) = &self.disk else {
                    return Ok(());
                };
                disk.clone()
                    .import_overlay(&OverlayDelta::default())
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// The root disk's identity: its manifest's id.
    #[must_use]
    pub fn disk_identity(&self) -> Option<[u8; 32]> {
        use rvpod_storage::OverlayDisk;
        self.disk.as_ref().map(|(_, disk)| disk.base_id())
    }

    /// The machine's layout as a snapshot records it, for tests that compare
    /// it with the snapshot builder's.
    ///
    /// # Errors
    /// Returns a message if the machine cannot be saved now.
    pub fn layout(&mut self) -> Result<Vec<u8>, String> {
        self.attach_devices()?;
        self.machine
            .save_state()
            .map(|state| state.layout)
            .map_err(|e| e.to_string())
    }

    /// Restores `snapshot`, a file made by `rvpod snapshot`, into the machine
    /// instead of booting it. The disk must be attached and its overlay
    /// pristine ([`Vm::overlay_state`]): the snapshot's blocks replace the
    /// overlay.
    ///
    /// Everything that can be checked without changing anything is checked
    /// first and refuses with the machine as it was. After that the overlay
    /// and the machine are replaced, and an error *may* have left them half
    /// done: the caller must discard the machine (and, because the overlay is
    /// the host's, empty it: [`Vm::discard_imported_overlay`]) and boot a
    /// fresh one. `how` says how RAM is checked; `on_phase` hears each step.
    ///
    /// # Errors
    /// A [`RestoreFailure`] saying why.
    pub fn restore(
        &mut self,
        snapshot: &[u8],
        how: RamCheck,
        scan_ram: bool,
        on_phase: &mut dyn FnMut(Phase),
    ) -> Result<(), RestoreFailure> {
        self.attach_devices()
            .map_err(|e| RestoreFailure::new(RestoreKind::Layout, e))?;
        let parsed = Snapshot::parse(snapshot).map_err(|e| RestoreFailure::from_snapshot(&e))?;
        let (Some((slot, disk)), Some(marker)) = (&self.disk, &self.marker) else {
            return Err(RestoreFailure::new(
                RestoreKind::Disk,
                "there is no disk to restore the snapshot's over",
            ));
        };
        let blocks = disk.lock().stats().overlay_bytes / rvpod_storage::BLOCK;
        if marker.lock().state(blocks) == OverlayState::Used {
            return Err(RestoreFailure::new(
                RestoreKind::OverlayInUse,
                "the disk's overlay holds changes made by the guest",
            ));
        }
        // Recorded before anything is imported, so a page that dies part way
        // leaves an overlay that says it is the host's to throw away.
        marker
            .lock()
            .set(PRISTINE)
            .map_err(|e| RestoreFailure::new(RestoreKind::Storage, e.to_string()))?;
        // Until the reseed is answered the guest's writes are the host's.
        marker.lock().begin_host_phase();
        let mut handle = disk.clone();
        let mut image_handle = self
            .image
            .as_ref()
            .map(|(slot, disk)| (*slot, disk.clone()));
        let mut slots = vec![DiskSlot {
            slot: *slot,
            disk: &mut handle,
        }];
        if let Some((slot, disk)) = image_handle.as_mut() {
            slots.push(DiskSlot { slot: *slot, disk });
        }
        let clean = !self.ram_dirty;
        self.ram_dirty = true;
        parsed
            .restore_with(
                &mut self.machine,
                &mut slots[..],
                RestoreOptions {
                    ram: how,
                    // Nothing has run or booted here, so RAM is as `Machine::new`
                    // made it.
                    ram_is_zero: clean && !scan_ram,
                },
                on_phase,
            )
            .map_err(|e| RestoreFailure::from_snapshot(&e))
    }

    /// Asks the guest's agent to mix `entropy` into the kernel's generator
    /// (`rvpod-agent-protocol`'s `Reseed`). Call it straight after a restore,
    /// run the machine, and wait for [`AgentEvent::Reseeded`] from
    /// [`Vm::poll_agent`] before the guest is told anything else.
    ///
    /// # Errors
    /// Returns a message if there is too little or too much entropy, or the
    /// channel is full.
    pub fn begin_reseed(&mut self, entropy: &[u8]) -> Result<(), String> {
        if !(RESEED_MIN..=RESEED_MAX).contains(&entropy.len()) {
            return Err(format!(
                "a reseed takes {RESEED_MIN} to {RESEED_MAX} bytes, not {}",
                entropy.len()
            ));
        }
        let bytes = frame(
            &Request::Reseed {
                id: 1,
                entropy: entropy.to_vec(),
            }
            .encode(),
        );
        if self.machine.agent_room() >= bytes.len()
            && self.machine.agent_send(&bytes) == bytes.len()
        {
            Ok(())
        } else {
            Err("the agent's channel is full".into())
        }
    }

    /// The next thing the agent has said, if a whole message has arrived.
    /// Reading it also keeps the channel from filling, which a cold boot
    /// needs for the agent's `Ready`.
    pub fn poll_agent(&mut self) -> AgentEvent {
        let (bytes, starts) = self.machine.agent_receive_sessions();
        self.agent.push_sessions(&bytes, &starts);
        let Some(payload) = self.agent.next_payload() else {
            return AgentEvent::None;
        };
        match Response::decode(&payload) {
            Ok(Response::Ready { .. }) => AgentEvent::Ready,
            Ok(Response::Pong { .. }) => AgentEvent::Pong,
            Ok(Response::Reseeded {
                credited, reseeded, ..
            }) => {
                if let Some(marker) = &self.marker {
                    marker.lock().end_host_phase();
                }
                AgentEvent::Reseeded { credited, reseeded }
            }
            Ok(Response::Error { id, message }) => AgentEvent::Failed { id, message },
            Ok(Response::Exited {
                id,
                status,
                stdout,
                stderr,
                ..
            }) => AgentEvent::Exited {
                id,
                status,
                stdout,
                stderr,
            },
            Ok(Response::Started { id, session }) => AgentEvent::Started { id, session },
            Ok(Response::Output { session, data }) => AgentEvent::Output { session, data },
            Ok(Response::InputTaken { session, bytes }) => {
                AgentEvent::InputTaken { session, bytes }
            }
            Ok(Response::SessionExited { session, status }) => {
                AgentEvent::SessionExited { session, status }
            }
            Ok(Response::Done { id }) => AgentEvent::Done { id },
            Ok(_) | Err(_) => AgentEvent::Other,
        }
    }

    /// Sends `request` to the guest's agent. Requests are small and the
    /// channel's buffer is a mebibyte, so a refusal means the host has sent
    /// far more than the credit windows allow.
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    pub fn agent_send(&mut self, request: &Request) -> Result<(), String> {
        let bytes = frame(&request.encode());
        // All or nothing: the part of a frame that fits would be taken, and
        // the host's retry would then send the whole of it again after it.
        if self.machine.agent_room() >= bytes.len()
            && self.machine.agent_send(&bytes) == bytes.len()
        {
            Ok(())
        } else {
            Err("the agent's channel is full".into())
        }
    }

    /// The chunks of the disk's base image the host should fetch now. A
    /// guest request waits, queued, until they have been supplied.
    pub fn take_wanted_chunks(&mut self, which: WhichDisk) -> Vec<usize> {
        self.chunked(which)
            .map_or_else(Vec::new, |(_, disk)| disk.lock().take_wanted())
    }

    /// Hands over a fetched chunk. Its SHA-256 is checked against the
    /// manifest before anything uses or caches it; then the guest's
    /// waiting requests are tried again.
    ///
    /// # Errors
    /// Returns a message if the chunk is wrong or cannot be cached.
    pub fn supply_chunk(
        &mut self,
        which: WhichDisk,
        index: usize,
        bytes: &[u8],
    ) -> Result<(), String> {
        let Some((slot, disk)) = self.chunked(which) else {
            return Err("no disk is attached".into());
        };
        let slot = *slot;
        disk.lock()
            .supply(index, bytes)
            .map_err(|e| e.to_string())?;
        self.machine.kick_virtio(slot, 0);
        Ok(())
    }

    /// Releases a chunk the host could not fetch, so a later read asks again.
    pub fn give_up_chunk(&mut self, which: WhichDisk, index: usize) {
        if let Some((_, disk)) = self.chunked(which) {
            disk.lock().give_up(index);
        }
    }

    /// The name chunk `index` is served under (its SHA-256 in hex).
    #[must_use]
    pub fn chunk_name(&self, which: WhichDisk, index: usize) -> Option<String> {
        let (_, disk) = self.chunked(which)?;
        disk.lock().chunk_name(index)
    }

    /// Makes everything durable now: the guest's writes so far, and the
    /// fetched chunks. A best effort for a page that is being hidden; the
    /// guest's own flushes are what its data's safety rests on.
    ///
    /// # Errors
    /// Returns a message if the storage fails.
    pub fn flush_disk(&mut self) -> Result<(), String> {
        if let Some((_, disk)) = &self.image {
            disk.lock().persist_cache().map_err(|e| e.to_string())?;
        }
        match &self.disk {
            Some((_, disk)) => disk.lock().persist().map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    /// Makes the fetched chunks durable. (The guest's own flushes make its
    /// writes durable.)
    ///
    /// # Errors
    /// Returns a message if the storage fails.
    pub fn persist_disk(&mut self, which: WhichDisk) -> Result<(), String> {
        match self.chunked(which) {
            Some((_, disk)) => disk.lock().persist_cache().map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    /// Counters for the page, if a disk is attached.
    #[must_use]
    pub fn disk_stats(&self, which: WhichDisk) -> Option<(DiskStats, usize)> {
        let (_, disk) = self.chunked(which)?;
        let disk = disk.lock();
        Some((disk.stats(), disk.outstanding()))
    }

    /// The last storage failure the guest could only see as an I/O error.
    #[must_use]
    pub fn disk_error(&self) -> Option<String> {
        if let Some((_, image)) = &self.image
            && let Some(error) = image.lock().last_error()
        {
            return Some(error.to_owned());
        }
        let (_, disk) = self.disk.as_ref()?;
        let from_disk = disk.lock().last_error().map(str::to_owned);
        from_disk.or_else(|| {
            self.marker
                .as_ref()
                .and_then(|marker| marker.lock().last_error().map(str::to_owned))
        })
    }

    /// Loads the kernel (and initramfs, if any) and points the hart at it.
    /// The devices are attached first (see [`Vm::attach_disk`]).
    ///
    /// # Errors
    /// Returns a message if the kernel is not a Linux `Image` or does not fit.
    pub fn boot(
        &mut self,
        kernel: &[u8],
        initrd: Option<&[u8]>,
        cmdline: &str,
    ) -> Result<(), String> {
        self.attach_devices()?;
        self.ram_dirty = true;
        self.machine
            .boot_linux(&LinuxImage {
                kernel,
                initrd,
                cmdline,
            })
            .map_err(|e| format!("cannot boot the kernel: {e}"))
    }

    /// Runs for at most `max_steps` steps and says how that ended.
    pub fn run(&mut self, max_steps: u64) -> Status {
        self.ram_dirty = true;
        let outcome = self.machine.run(max_steps, |_| {});
        self.classify(outcome)
    }

    /// Turns an [`Outcome`] into a [`Status`], recording the wait or the
    /// error for the getters.
    fn classify(&mut self, outcome: Outcome) -> Status {
        match outcome {
            Outcome::StepLimit => Status::Slice,
            Outcome::Idle => Status::Idle,
            Outcome::Waiting { ticks } => {
                self.wait_ticks = ticks;
                Status::Waiting
            }
            Outcome::Reset(Reset::Shutdown) => Status::Shutdown,
            Outcome::Reset(Reset::ColdReboot | Reset::WarmReboot) => Status::Reboot,
            other => {
                self.error = format!("stopped: {other:?} at pc {:#018x}", self.machine.hart.pc);
                Status::Error
            }
        }
    }

    /// Ticks until the guest's next timer deadline, after [`Status::Waiting`].
    #[must_use]
    pub fn wait_ticks(&self) -> u64 {
        self.wait_ticks
    }

    /// Why the last slice returned [`Status::Error`] (or a boot failed).
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }

    /// Moves the guest clock forward by `ticks` after the host waited.
    pub fn advance_time(&mut self, ticks: u64) {
        self.machine.advance_time(ticks);
    }

    /// Takes what the guest has written to its console since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        self.machine.console_output()
    }

    /// Queues bytes for the guest to read from its console.
    pub fn console_input(&mut self, bytes: &[u8]) {
        self.machine.console_input(bytes);
    }

    /// Instructions retired so far.
    #[must_use]
    pub fn instret(&self) -> u64 {
        self.machine.hart.instret
    }

    /// The guest clock, in ticks of [`rvpod_machine::TIMEBASE_HZ`].
    #[must_use]
    pub fn time(&self) -> u64 {
        self.machine.time()
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod web;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_map_to_statuses() {
        let mut vm = Vm::new(1, None).unwrap();
        assert_eq!(vm.classify(Outcome::StepLimit), Status::Slice);
        assert_eq!(vm.classify(Outcome::Idle), Status::Idle);
        assert_eq!(
            vm.classify(Outcome::Waiting { ticks: 1234 }),
            Status::Waiting
        );
        assert_eq!(vm.wait_ticks(), 1234);
        assert_eq!(
            vm.classify(Outcome::Reset(Reset::Shutdown)),
            Status::Shutdown
        );
        assert_eq!(
            vm.classify(Outcome::Reset(Reset::WarmReboot)),
            Status::Reboot
        );
        assert_eq!(vm.classify(Outcome::Exited { code: 0 }), Status::Error);
        assert!(vm.error().contains("pc 0x"));
    }

    use rvpod_devices::virtio::Disk;
    use rvpod_snapshot::{PureRust, save};
    use rvpod_storage::{MemoryStore, OverlayDisk};

    /// A disk over in-memory files: 8 chunks of 16 KiB, two of them data.
    fn test_disk() -> ChunkedDisk {
        test_disk_of(2)
    }

    /// The same, with `fill` in its last data chunk: another image.
    fn test_disk_of(fill: u8) -> ChunkedDisk {
        use rvpod_storage::{DiskFiles, MemoryStore, chunk_image};
        let mut image = vec![0u8; 8 * 16 * 1024];
        image[..16 * 1024].fill(1);
        image[3 * 16 * 1024..4 * 16 * 1024].fill(fill);
        let made = chunk_image(&image[..], image.len() as u64, 16, |_, _| Ok(())).unwrap();
        let files = DiskFiles {
            cache_data: Box::new(MemoryStore::new()),
            cache_map: Box::new(MemoryStore::new()),
            overlay_data: Box::new(MemoryStore::new()),
            overlay_map: Box::new(MemoryStore::new()),
        };
        ChunkedDisk::open(made.manifest, files).unwrap().0
    }

    #[test]
    fn a_disk_is_attached_once_and_reports_its_counters() {
        let mut vm = Vm::new(1, None).unwrap();
        assert!(vm.disk_stats(WhichDisk::Root).is_none());
        assert!(vm.take_wanted_chunks(WhichDisk::Root).is_empty());
        vm.attach_disk(test_disk(), Box::new(MemoryStore::new()))
            .unwrap();
        assert!(
            vm.attach_disk(test_disk(), Box::new(MemoryStore::new()))
                .is_err(),
            "only one root disk"
        );
        let (stats, outstanding) = vm.disk_stats(WhichDisk::Root).unwrap();
        assert_eq!(
            (stats.chunks_total, stats.chunks_fetched, outstanding),
            (2, 0, 0)
        );
        assert!(vm.chunk_name(WhichDisk::Root, 0).is_some());
        assert!(
            vm.chunk_name(WhichDisk::Root, 1).is_none(),
            "a zero chunk has no file"
        );
        // A chunk nobody asked for, or with the wrong bytes, is refused.
        assert!(
            vm.supply_chunk(WhichDisk::Root, 0, &[0; 16 * 1024])
                .is_err()
        );
        assert!(vm.supply_chunk(WhichDisk::Root, 1, &[]).is_err());
        assert!(vm.disk_error().is_none());
        vm.flush_disk().unwrap();
    }

    /// The files that outlast a page load: the overlay and its record.
    #[derive(Clone, Default)]
    struct Persist {
        marker: MemoryStore,
        overlay_data: MemoryStore,
        overlay_map: MemoryStore,
    }

    impl Persist {
        /// A machine with the test disk over these files, 1 MiB of RAM and the
        /// devices the page attaches, as a page load makes one.
        fn machine(&self) -> Vm {
            self.machine_of(2)
        }

        /// The same over the image `fill` makes, as a page load after the
        /// root disk was republished.
        fn machine_of(&self, fill: u8) -> Vm {
            use rvpod_storage::{DiskFiles, MemoryStore};
            let manifest = test_disk_of(fill).manifest().clone();
            let (disk, _) = ChunkedDisk::open(
                manifest,
                DiskFiles {
                    cache_data: Box::new(MemoryStore::new()),
                    cache_map: Box::new(MemoryStore::new()),
                    overlay_data: Box::new(self.overlay_data.clone()),
                    overlay_map: Box::new(self.overlay_map.clone()),
                },
            )
            .unwrap();
            let mut vm = Vm::new(1, None).unwrap();
            vm.attach_disk(disk, Box::new(self.marker.clone())).unwrap();
            vm.layout().unwrap();
            vm
        }
    }

    /// A snapshot of a machine whose overlay holds block 3 and whose RAM
    /// holds something.
    fn snapshot() -> Vec<u8> {
        let mut vm = Persist::default().machine();
        let (_, disk) = vm.disk.clone().unwrap();
        disk.lock().write(4096 * 3, &[0x5a; 4096]).unwrap();
        vm.machine
            .load_raw(rvpod_machine::RAM_BASE + 0x2000, &[0xc3; 9000])
            .unwrap();
        let mut handle = disk;
        save(
            &vm.machine,
            &mut [DiskSlot {
                slot: 0,
                disk: &mut handle,
            }],
            &PureRust,
        )
        .unwrap()
    }

    fn restore(vm: &mut Vm, bytes: &[u8]) -> Result<Vec<Phase>, RestoreFailure> {
        let mut phases = Vec::new();
        vm.restore(bytes, RamCheck::TwoPass, false, &mut |p| phases.push(p))?;
        Ok(phases)
    }

    #[test]
    fn a_pristine_machine_restores_and_its_overlay_is_then_the_hosts() {
        let bytes = snapshot();
        let files = Persist::default();
        let mut vm = files.machine();
        assert_eq!(vm.overlay_state(), Some(OverlayState::Empty));
        let phases = restore(&mut vm, &bytes).unwrap();
        assert_eq!(phases.last(), Some(&Phase::RamWritten));
        assert_eq!(vm.machine.ram()[0x2000..0x2000 + 9000], [0xc3; 9000]);
        // The snapshot's block is in the overlay, and the record says whose
        // it is, durably.
        assert_eq!(vm.overlay_state(), Some(OverlayState::Imported));
        let record = Marker::open(Box::new(files.marker.crashed())).unwrap();
        assert_eq!(record.byte(), Some(PRISTINE));
        // The same snapshot restores over what an earlier restore left.
        let mut again = files.machine();
        assert_eq!(again.overlay_state(), Some(OverlayState::Imported));
        restore(&mut again, &bytes).unwrap();
    }

    #[test]
    fn an_overlay_the_guest_has_written_is_never_restored_over() {
        let bytes = snapshot();
        let files = Persist::default();
        let vm = files.machine();
        // The guest's first write, through the device's own path.
        let (slot, disk) = vm.disk.clone().unwrap();
        let mut device = MarkUsed::new(disk, vm.marker.clone().unwrap());
        assert_eq!(slot, 0);
        device.write(4096 * 6, &[1; 4096]).unwrap();
        assert_eq!(vm.overlay_state(), Some(OverlayState::Used));
        // The guest's flush makes the blocks durable, as the page's reload
        // finds them.
        device.flush().unwrap();

        // A later page load sees the record and the blocks, and refuses.
        let mut later = files.machine();
        assert_eq!(later.overlay_state(), Some(OverlayState::Used));
        let ram = later.machine.ram().to_vec();
        let failure = restore(&mut later, &bytes).unwrap_err();
        assert_eq!(failure.kind, RestoreKind::OverlayInUse, "{failure}");
        assert_eq!(later.machine.ram(), ram, "nothing was touched");
        let (_, disk) = later.disk.clone().unwrap();
        assert_eq!(disk.clone().export_overlay().unwrap().blocks, [6]);
        // Nor may the host's own clean-up empty it.
        assert!(later.discard_imported_overlay().is_err());

        // An overlay with blocks and no record at all is from before there
        // was one: the user's.
        let legacy = Persist::default().machine();
        let (_, disk) = legacy.disk.clone().unwrap();
        disk.lock().write(0, &[1; 4096]).unwrap();
        assert_eq!(legacy.overlay_state(), Some(OverlayState::Used));
    }

    /// What the guest's disk does: the device the machine's own attach made.
    fn guest_disk(vm: &Vm) -> MarkUsed {
        MarkUsed::new(vm.disk.clone().unwrap().1, vm.marker.clone().unwrap())
    }

    /// The agent has answered the reseed: the guest is the user's from here.
    fn reseeded(vm: &Vm) {
        vm.marker.as_ref().unwrap().lock().end_host_phase();
    }

    #[test]
    fn a_leftover_used_record_on_an_empty_overlay_does_not_hide_later_writes() {
        // The page died between recording U and writing the block: the record
        // says U, the overlay is empty.
        let bytes = snapshot();
        let files = Persist::default();
        files.marker.clone().write(0, b"U").unwrap();
        let mut vm = files.machine();
        assert_eq!(vm.overlay_state(), Some(OverlayState::Empty));
        assert_eq!(
            vm.marker.as_ref().unwrap().lock().byte(),
            None,
            "attaching clears a record that guards nothing"
        );
        restore(&mut vm, &bytes).unwrap();
        reseeded(&vm);
        // The restored guest's first write must record U again.
        let mut device = guest_disk(&vm);
        device.write(4096 * 6, &[1; 4096]).unwrap();
        device.flush().unwrap();
        let later = files.machine();
        assert_eq!(later.overlay_state(), Some(OverlayState::Used));
    }

    #[test]
    fn a_republished_root_disk_does_not_leave_a_used_record_behind() {
        // A user's session: U and a block.
        let bytes = snapshot();
        let files = Persist::default();
        let vm = files.machine();
        let mut device = guest_disk(&vm);
        device.write(4096 * 6, &[1; 4096]).unwrap();
        device.flush().unwrap();
        assert_eq!(files.machine().overlay_state(), Some(OverlayState::Used));

        // The next load is of a new image: the overlay is emptied as
        // `NewImage`, and the record goes with it. (The snapshot is of the old
        // disk, so a real page would refuse it; the record is the point here,
        // and the restore is of a snapshot that names this disk.)
        let mut vm = files.machine_of(9);
        assert_eq!(vm.overlay_state(), Some(OverlayState::Empty));
        assert_eq!(vm.marker.as_ref().unwrap().lock().byte(), None);
        assert_eq!(
            restore(&mut vm, &bytes).unwrap_err().kind,
            RestoreKind::Disk,
            "a snapshot of the old image is refused"
        );
        // A restore over an overlay that was NewImage-emptied, then a guest
        // write after the reseed, is the user's.
        let mut vm = files.machine_of(2);
        restore(&mut vm, &bytes).unwrap();
        reseeded(&vm);
        let mut device = guest_disk(&vm);
        device.write(4096 * 7, &[2; 4096]).unwrap();
        device.flush().unwrap();
        assert_eq!(
            files.machine_of(2).overlay_state(),
            Some(OverlayState::Used)
        );
    }

    #[test]
    fn writes_before_the_reseed_are_the_hosts_and_can_be_thrown_away() {
        let bytes = snapshot();
        let files = Persist::default();
        let mut vm = files.machine();
        restore(&mut vm, &bytes).unwrap();
        // The guest commits its journal while it is being reseeded.
        let mut device = guest_disk(&vm);
        device.write(4096 * 6, &[1; 4096]).unwrap();
        device.flush().unwrap();
        // The reseed failed: a new machine finds an overlay it may empty.
        let mut again = files.machine();
        assert_eq!(again.overlay_state(), Some(OverlayState::Imported));
        again.discard_imported_overlay().unwrap();
        assert_eq!(again.overlay_state(), Some(OverlayState::Empty));
        // And the next load can restore.
        let mut next = files.machine();
        restore(&mut next, &bytes).unwrap();
    }

    #[test]
    fn the_mark_is_made_durable_before_the_first_write_reaches_the_overlay() {
        /// A file that cannot be written.
        struct Broken(MemoryStore);
        impl Store for Broken {
            fn size(&mut self) -> Result<u64, rvpod_storage::StoreError> {
                self.0.size()
            }
            fn read(&mut self, o: u64, b: &mut [u8]) -> Result<(), rvpod_storage::StoreError> {
                self.0.read(o, b)
            }
            fn write(&mut self, _: u64, _: &[u8]) -> Result<(), rvpod_storage::StoreError> {
                Err(rvpod_storage::StoreError("disk full".into()))
            }
            fn truncate(&mut self, l: u64) -> Result<(), rvpod_storage::StoreError> {
                self.0.truncate(l)
            }
            fn flush(&mut self) -> Result<(), rvpod_storage::StoreError> {
                self.0.flush()
            }
        }
        let mut vm = Vm::new(1, None).unwrap();
        vm.attach_disk(test_disk(), Box::new(Broken(MemoryStore::new())))
            .unwrap();
        let (_, disk) = vm.disk.clone().unwrap();
        let mut device = MarkUsed::new(disk.clone(), vm.marker.clone().unwrap());
        // The write is refused, so the overlay is still empty.
        assert!(device.write(0, &[1; 4096]).is_err());
        assert_eq!(disk.lock().stats().overlay_bytes, 0);
        assert!(vm.disk_error().unwrap().contains("disk full"));
    }

    #[test]
    fn a_failed_restore_says_why_and_a_half_imported_overlay_can_be_emptied() {
        let bytes = snapshot();
        // Another build of the emulator.
        let mut stale = bytes.clone();
        stale[16] ^= 1;
        let mut vm = Persist::default().machine();
        assert_eq!(
            restore(&mut vm, &stale).unwrap_err().kind,
            RestoreKind::Identity
        );
        assert_eq!(
            restore(&mut vm, b"not a snapshot at all").unwrap_err().kind,
            RestoreKind::Identity
        );
        // Damaged: a byte of the body changed.
        let mut damaged = bytes.clone();
        let n = damaged.len();
        damaged[n - 3] ^= 0xff;
        assert_eq!(
            restore(&mut vm, &damaged).unwrap_err().kind,
            RestoreKind::Damaged
        );
        // A different RAM size.
        let mut big = Vm::new(2, None).unwrap();
        big.attach_disk(test_disk(), Box::new(MemoryStore::new()))
            .unwrap();
        assert_eq!(
            restore(&mut big, &bytes).unwrap_err().kind,
            RestoreKind::Layout
        );
        // Nothing in the overlay changed by any of that.
        assert_eq!(vm.overlay_state(), Some(OverlayState::Empty));

        // After a restore the overlay is the host's, and can be emptied for a
        // cold boot.
        restore(&mut vm, &bytes).unwrap();
        assert_eq!(vm.overlay_state(), Some(OverlayState::Imported));
        vm.discard_imported_overlay().unwrap();
        assert_eq!(vm.overlay_state(), Some(OverlayState::Empty));
    }

    #[test]
    fn the_agent_is_polled_and_a_reseed_is_checked_before_it_is_sent() {
        let mut vm = Persist::default().machine();
        assert_eq!(vm.poll_agent(), AgentEvent::None);
        assert!(vm.begin_reseed(&[0; 8]).is_err(), "too little entropy");
        assert!(vm.begin_reseed(&[0; 64]).is_ok());
    }

    #[test]
    fn refuses_something_that_is_not_a_kernel() {
        let mut vm = Vm::new(1, None).unwrap();
        assert!(vm.boot(&[0; 16], None, "").is_err());
        // The devices are attached by then, so a disk is too late.
        assert!(
            vm.attach_disk(test_disk(), Box::new(MemoryStore::new()))
                .is_err()
        );
    }

    /// The TypeScript copy of the status codes must match these.
    #[test]
    fn status_codes_match_the_typescript_table() {
        let source = include_str!("../../../web/src/schedule.ts");
        // Exhaustive, so adding a variant forces this table to grow.
        let name = |status: Status| match status {
            Status::Slice => "Slice",
            Status::Waiting => "Waiting",
            Status::Idle => "Idle",
            Status::Shutdown => "Shutdown",
            Status::Reboot => "Reboot",
            Status::Error => "Error",
        };
        for status in [
            Status::Slice,
            Status::Waiting,
            Status::Idle,
            Status::Shutdown,
            Status::Reboot,
            Status::Error,
        ] {
            let entry = format!("  {}: {},", name(status), status as u8);
            assert!(
                source.contains(&entry),
                "web/src/schedule.ts lacks `{}`",
                entry.trim()
            );
        }
    }

    #[test]
    fn a_full_wait_advances_exactly_the_deadline() {
        // Whatever the tick count, waiting its whole duration yields all of it.
        for ticks in [1, 2, 3, 99, 12_345, 99_999, 1_000_001, 123_456_789] {
            assert_eq!(wait_ticks_for(ticks_to_ms(ticks), ticks), ticks, "{ticks}");
        }
    }

    #[test]
    fn waits_are_capped_and_never_negative() {
        assert_eq!(wait_ticks_for(1e9, 500), 500);
        assert_eq!(wait_ticks_for(0.0, 500), 0);
        assert_eq!(wait_ticks_for(-3.0, 500), 0);
        assert_eq!(wait_ticks_for(f64::NAN, 500), 0);
        // A short wake advances by about the time waited, rounded up.
        assert_eq!(wait_ticks_for(0.0001, 500), 1);
        assert_eq!(wait_ticks_for(1.0, 1_000_000), 10_000);
    }

    #[test]
    fn timebase_is_ten_megahertz() {
        // The worker converts ticks to milliseconds with this figure.
        assert_eq!(TIMEBASE_HZ, 10_000_000);
    }
}
