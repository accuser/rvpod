//! rvpod snapshots: the whole machine, and the disk overlay it was taken
//! against, in one versioned file.
//!
//! A snapshot lets a guest that took seconds to boot resume in a fraction of
//! that. It is the machine's state at one instant (registers, CSRs, every
//! device, RAM) plus the blocks the guest had written to its disks by then.
//! The same file is meant to be decoded natively and in the browser, so the
//! format is explicit and hand-written (see `rvpod-state`), the decoder is
//! pure Rust, and nothing here touches the clock, threads or the file
//! system.
//!
//! # File layout
//!
//! All integers are little-endian.
//!
//! | Field | Type |
//! | --- | --- |
//! | magic, `RVPODSNP` | 8 bytes |
//! | format version ([`FORMAT_VERSION`]) | `u32` |
//! | emulator version ([`EMULATOR_VERSION`]); only its first word, the source identity, is compared | `u32` length, then UTF-8 |
//! | number of sections | `u32` |
//! | per section: tag (4 bytes), absolute offset (`u64`), length (`u64`), CRC-32 of the section (`u32`) | 24 bytes each |
//! | CRC-32 of every byte above | `u32` |
//! | the sections' bytes, in table order, with no gaps | |
//!
//! The sections, each exactly once:
//!
//! | Tag | Holds |
//! | --- | --- |
//! | `META` | the machine's layout: RAM size and each virtio slot's device and configuration |
//! | `HART` | registers, `pc`, privilege, CSRs, the reservation |
//! | `PLAT` | `mtime`, the SBI timer, interrupt lines, CLINT, PLIC, UART |
//! | `VIRT` | each virtio slot's transport, queues and device state |
//! | `RAM ` | RAM with zero pages left out and the rest in zstd frames (see [`ram`]) |
//! | `DISK` | each disk's base image identity and its overlay delta (see [`disks`]) |
//!
//! `META`, `HART`, `PLAT` and `VIRT` are the encodings `Machine::save_state`
//! writes; their contents are documented there.
//!
//! # Reading
//!
//! [`Snapshot::parse`] checks, in this order, and stops at the first
//! problem: the magic ([`Error::BadMagic`]), the format version
//! ([`Error::UnsupportedFormat`]), the emulator version
//! ([`Error::EmulatorMismatch`]: a snapshot is only valid for the build that
//! made it, so a stale one falls back to a cold boot), that the file is as
//! long as its table says ([`Error::Truncated`]), the header's checksum, the
//! table's consistency, and every section's checksum
//! ([`Error::BadChecksum`]). Only then is anything decoded.
//! [`Snapshot::restore`] checks the machine and disks the host attached
//! against the snapshot, decodes RAM and the overlays, and applies
//! everything; if it fails, the machine and disks are as they were.
//!
//! # Time
//!
//! A restored guest's clock resumes from the snapshot's `mtime`: no wall
//! time passes for it while it sat in a file, and nothing injects a jump.
//! The guest has no real-time clock, so its calendar date is whatever it was
//! when the snapshot was taken (a guest that needs the date must be told).
//!
//! # The agent
//!
//! The guest agent sends `Ready` once, at start. A snapshot is taken after
//! that, so a host restoring one must not wait for it: it sends `Ping` and
//! waits for `Pong` to know the agent is live.

use std::fmt;

use rvpod_machine::{Machine, MachineState, RestoreError, SaveError};
use rvpod_state::StateError;
use rvpod_storage::{OverlayDelta, OverlayDisk, StoreError};

pub mod compress;
pub mod disks;
pub mod ram;

pub use compress::{Compressor, PureRust};
pub use disks::DiskInfo;
pub use ram::RamInfo;

/// The first bytes of every snapshot.
pub const MAGIC: [u8; 8] = *b"RVPODSNP";

/// The version of the file layout. Bumped whenever anything written
/// changes, in the container or in any component's encoding.
pub const FORMAT_VERSION: u32 = 1;

/// The emulator build a snapshot belongs to, as the header records it:
/// `<identity> <crate version>+<build>`.
///
/// Only the identity, the part before the space ([`STATE_IDENTITY`]), is
/// compared. It is a hash of the sources of the crates that define saved
/// state (`rvpod-core`, `-devices`, `-machine`, `-state`, `-snapshot`,
/// `-storage`: each one's `src/` and `Cargo.toml`), so it is the same for
/// every commit that leaves them alone, and for a clean tree, a modified one
/// and a source tarball alike, on every target (see `build.rs`). The rest is
/// for people: the crate version and the git commit (`abc123def456`, with
/// `-dirty` for uncommitted changes to the sources, or `unknown` without
/// git). A snapshot is rejected by any build with another identity, because
/// its encodings and the emulator's behaviour may differ.
pub const EMULATOR_VERSION: &str = concat!(
    env!("RVPOD_STATE_IDENTITY"),
    " ",
    env!("CARGO_PKG_VERSION"),
    "+",
    env!("RVPOD_BUILD")
);

/// What of [`EMULATOR_VERSION`] is compared: a hash of the state-defining
/// sources.
pub const STATE_IDENTITY: &str = env!("RVPOD_STATE_IDENTITY");

/// The compared part of an emulator version string: what precedes the first
/// space. A string with no space is all identity.
#[must_use]
pub fn identity_of(version: &str) -> &str {
    version.split(' ').next().unwrap_or(version)
}

/// How a restore treats RAM's zstd frames.
///
/// A restore proves RAM good before it changes anything, so that a damaged
/// snapshot leaves the machine as it was. Decoding a frame is most of what a
/// restore costs, so how it is proved is a choice with a price in time or in
/// memory (measured in the browser; see the README's "Snapshots").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RamCheck {
    /// Decode every frame into a scratch buffer to prove it, then decode it
    /// again into RAM. Twice the decoding, and no memory beyond one stretch.
    #[default]
    TwoPass,
    /// As [`RamCheck::TwoPass`], but keep the decoded stretches of the first
    /// pass, up to this many bytes, and copy them in rather than decoding
    /// them again. Only the stretches past the budget are decoded twice. The
    /// kept bytes are freed when the restore ends, though in WebAssembly the
    /// memory they occupied stays with the instance.
    Retain(usize),
    /// Do not decode before changing anything: only check that the section is
    /// well formed and the right size. For a host that has already proved the
    /// whole file intact (the browser checks its SHA-256 against a manifest).
    /// A frame that then fails to decode is an error after the machine has
    /// been changed, which [`Snapshot::restore_with`] documents: the machine
    /// must be discarded.
    Skip,
}

/// What [`Snapshot::restore_with`] is doing, reported as each step finishes
/// so a host can time them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The machine's layout and the disks' identities and sizes have been
    /// checked.
    Checked,
    /// RAM's frames have been decoded once to prove them (immediately after
    /// [`Phase::Checked`] when the check is skipped).
    RamChecked,
    /// The disks' overlays have been replaced.
    OverlaysImported,
    /// The machine's own state has been applied.
    StateApplied,
    /// RAM has been written.
    RamWritten,
}

/// How a restore proceeds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreOptions {
    pub ram: RamCheck,
    /// The machine's RAM has never been written, so it is all zero. Pages
    /// the snapshot leaves out then need no clearing, and are not even read:
    /// reading a 256 MiB RAM to find that it is zero costs more than writing
    /// the 12 MiB that is not, and in WebAssembly it makes the engine commit
    /// the memory. The caller must be sure: if RAM is not zero, the restored
    /// guest has stale bytes in the pages the snapshot says are zero.
    pub ram_is_zero: bool,
}

/// The virtio device ID of a disk.
const VIRTIO_BLOCK: u32 = 2;

const MAX_EMULATOR_LEN: usize = 128;
const MAX_SECTIONS: usize = 64;
const ENTRY_LEN: usize = 24;

type Tag = [u8; 4];
const META: Tag = *b"META";
const HART: Tag = *b"HART";
const PLAT: Tag = *b"PLAT";
const VIRT: Tag = *b"VIRT";
const RAM: Tag = *b"RAM ";
const DISK: Tag = *b"DISK";
const TAGS: [Tag; 6] = [META, HART, PLAT, VIRT, RAM, DISK];

fn tag_name(tag: Tag) -> String {
    String::from_utf8_lossy(&tag).trim_end().to_owned()
}

/// Why a snapshot could not be written, read or restored.
#[derive(Debug)]
pub enum Error {
    /// The file does not start with [`MAGIC`].
    BadMagic,
    /// A format version this build does not read.
    UnsupportedFormat { found: u32, supported: u32 },
    /// Made by another build of the emulator.
    EmulatorMismatch { found: String, expected: String },
    /// The file ends before the header or a section does.
    Truncated,
    /// The header or a section's checksum does not match: the file is damaged.
    BadChecksum { what: String },
    /// The table is inconsistent: gaps, overlaps, repeats, unknown or missing
    /// sections, bytes after the end.
    Malformed(&'static str),
    /// A section is intact (its checksum matches) but its contents are not
    /// valid.
    Corrupt {
        section: &'static str,
        error: StateError,
    },
    /// A zstd frame would not decode.
    Decompress { what: &'static str, why: String },
    /// The host attached something else from what the snapshot was taken
    /// with (RAM size, devices, a disk of another size).
    Layout(String),
    /// A disk the snapshot has was not supplied, or one it lacks was.
    Disk { slot: usize, why: String },
    /// A disk is a different image from the one the snapshot was taken
    /// against, so the guest's RAM does not describe it.
    DiskIdentity {
        slot: usize,
        snapshot: [u8; 32],
        found: [u8; 32],
    },
    /// The machine has a request in flight on the host side.
    Busy(SaveError),
    /// The machine's own state could not be restored.
    Machine(RestoreError),
    /// A disk's storage failed. If this came from a restore, the machine and
    /// disks were put back as they were, unless the text says otherwise.
    Storage(StoreError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadMagic => f.write_str("not an rvpod snapshot (bad magic)"),
            Error::UnsupportedFormat { found, supported } => write!(
                f,
                "snapshot format version {found}, but this build reads version {supported}"
            ),
            Error::EmulatorMismatch { found, expected } => write!(
                f,
                "snapshot made by emulator {found}, but this is {expected}"
            ),
            Error::Truncated => f.write_str("the snapshot is truncated"),
            Error::BadChecksum { what } => write!(f, "the snapshot's {what} fails its checksum"),
            Error::Malformed(why) => write!(f, "the snapshot is malformed: {why}"),
            Error::Corrupt { section, error } => {
                write!(f, "the snapshot's {section} section is invalid: {error}")
            }
            Error::Decompress { what, why } => {
                write!(f, "the snapshot's {what} would not decompress: {why}")
            }
            Error::Layout(why) => write!(f, "the machine is not the one saved: {why}"),
            Error::Disk { slot, why } => write!(f, "disk in virtio slot {slot}: {why}"),
            Error::DiskIdentity { slot, .. } => write!(
                f,
                "the disk in virtio slot {slot} is not the image the snapshot was taken against"
            ),
            Error::Busy(e) => write!(f, "cannot snapshot now: {e}"),
            Error::Machine(e) => e.fmt(f),
            Error::Storage(e) => write!(f, "disk storage failed: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// A disk the host has attached, with the virtio slot its device is in.
pub struct DiskSlot<'a> {
    pub slot: usize,
    pub disk: &'a mut dyn OverlayDisk,
}

impl fmt::Debug for DiskSlot<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskSlot")
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}

/// The virtio slots that hold disks, and for each the disk the host
/// supplied. Every disk device needs one, and nothing else may have one.
fn match_disks<'a, 'b>(
    machine: &Machine,
    disks: &'b mut [DiskSlot<'a>],
) -> Result<Vec<&'b mut DiskSlot<'a>>, Error> {
    let kinds = machine.virtio_device_ids();
    if let Some(extra) = disks
        .iter()
        .find(|d| kinds.get(d.slot) != Some(&VIRTIO_BLOCK))
    {
        return Err(Error::Disk {
            slot: extra.slot,
            why: "supplied, but that slot holds no disk".to_owned(),
        });
    }
    let mut supplied: Vec<Option<&mut DiskSlot<'a>>> = (0..kinds.len()).map(|_| None).collect();
    for d in disks.iter_mut() {
        let slot = d.slot;
        if supplied[slot].replace(d).is_some() {
            return Err(Error::Disk {
                slot,
                why: "supplied twice".to_owned(),
            });
        }
    }
    let mut out = Vec::new();
    for (slot, kind) in kinds.iter().enumerate() {
        if *kind == VIRTIO_BLOCK {
            out.push(supplied[slot].take().ok_or_else(|| Error::Disk {
                slot,
                why: "the machine has a disk here but none was supplied".to_owned(),
            })?);
        }
    }
    Ok(out)
}

/// Writes a snapshot of `machine` and its `disks`, with RAM and overlays
/// compressed by `compressor`, for the build in [`EMULATOR_VERSION`].
///
/// The machine must be between instructions with nothing in flight on the
/// host side, and every disk device needs its `disks` entry.
///
/// # Errors
/// [`Error::Busy`] if the machine is not quiescent, [`Error::Disk`] if the
/// disks supplied do not match its disk devices, [`Error::Storage`] if a
/// disk cannot export its overlay.
pub fn save(
    machine: &Machine,
    disks: &mut [DiskSlot<'_>],
    compressor: &dyn Compressor,
) -> Result<Vec<u8>, Error> {
    save_for(EMULATOR_VERSION, machine, disks, compressor)
}

/// [`save`], naming the emulator version to record. For tests and tools
/// that need to make a snapshot this build would reject.
///
/// # Errors
/// As [`save`].
pub fn save_for(
    emulator: &str,
    machine: &Machine,
    disks: &mut [DiskSlot<'_>],
    compressor: &dyn Compressor,
) -> Result<Vec<u8>, Error> {
    let state = machine.save_state().map_err(Error::Busy)?;
    let ids = machine.virtio_device_ids();
    let mut exported = Vec::new();
    for d in match_disks(machine, disks)? {
        let delta = d.disk.export_overlay().map_err(Error::Storage)?;
        exported.push((d.slot, d.disk.base_id(), d.disk.image_size(), delta));
    }
    debug_assert_eq!(
        exported.len(),
        ids.iter().filter(|&&k| k == VIRTIO_BLOCK).count()
    );
    let records: Vec<disks::Disk<'_>> = exported
        .iter()
        .map(|(slot, base_id, image_size, delta)| disks::Disk {
            slot: *slot,
            base_id: *base_id,
            image_size: *image_size,
            delta,
        })
        .collect();
    let sections = [
        (META, state.layout),
        (HART, state.hart),
        (PLAT, state.platform),
        (VIRT, state.devices),
        (RAM, ram::encode(machine.ram(), compressor)),
        (DISK, disks::encode(&records, compressor)),
    ];
    Ok(encode_container(emulator, &sections))
}

fn encode_container(emulator: &str, sections: &[(Tag, Vec<u8>)]) -> Vec<u8> {
    let header_len = 8 + 4 + 4 + emulator.len() + 4 + ENTRY_LEN * sections.len() + 4;
    let mut out =
        Vec::with_capacity(header_len + sections.iter().map(|s| s.1.len()).sum::<usize>());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&u32::try_from(emulator.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(emulator.as_bytes());
    out.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    let mut offset = header_len as u64;
    for (tag, bytes) in sections {
        out.extend_from_slice(tag);
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(bytes).to_le_bytes());
        offset += bytes.len() as u64;
    }
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    debug_assert_eq!(out.len(), header_len);
    for (_, bytes) in sections {
        out.extend_from_slice(bytes);
    }
    out
}

/// A snapshot whose container has been checked: the right file, format and
/// emulator, whole, and every section matching its checksum. Nothing has been
/// decoded yet.
#[derive(Debug)]
pub struct Snapshot<'a> {
    emulator: String,
    meta: &'a [u8],
    hart: &'a [u8],
    plat: &'a [u8],
    virt: &'a [u8],
    ram: &'a [u8],
    disk: &'a [u8],
    file_len: usize,
}

/// A summary of a snapshot, from its headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub emulator: String,
    pub format: u32,
    /// The file's size.
    pub bytes: usize,
    /// Each section's tag and size.
    pub sections: Vec<(String, usize)>,
    pub ram: RamInfo,
    pub disks: Vec<DiskInfo>,
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

impl<'a> Snapshot<'a> {
    /// Checks the container of `bytes` for this build ([`EMULATOR_VERSION`]).
    ///
    /// # Errors
    /// See the module documentation for the order of the checks.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        Self::parse_for(EMULATOR_VERSION, bytes)
    }

    /// [`Snapshot::parse`] for another emulator version.
    ///
    /// # Errors
    /// As [`Snapshot::parse`].
    pub fn parse_for(expected: &str, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < MAGIC.len() {
            return Err(Error::Truncated);
        }
        if bytes[..MAGIC.len()] != MAGIC {
            return Err(Error::BadMagic);
        }
        let format = u32_at(bytes, 8).ok_or(Error::Truncated)?;
        if format != FORMAT_VERSION {
            return Err(Error::UnsupportedFormat {
                found: format,
                supported: FORMAT_VERSION,
            });
        }
        let version_len = u32_at(bytes, 12).ok_or(Error::Truncated)? as usize;
        if version_len > MAX_EMULATOR_LEN {
            return Err(Error::Malformed("an emulator version that is too long"));
        }
        let version = bytes.get(16..16 + version_len).ok_or(Error::Truncated)?;
        let found = String::from_utf8_lossy(version).into_owned();
        if identity_of(&found) != identity_of(expected) {
            return Err(Error::EmulatorMismatch {
                found,
                expected: expected.to_owned(),
            });
        }
        let mut at = 16 + version_len;
        let count = u32_at(bytes, at).ok_or(Error::Truncated)? as usize;
        at += 4;
        if count > MAX_SECTIONS {
            return Err(Error::Malformed("too many sections"));
        }
        let table_end = at + ENTRY_LEN * count;
        let header_end = table_end + 4;
        let stored = u32_at(bytes, table_end).ok_or(Error::Truncated)?;
        if crc32fast::hash(&bytes[..table_end]) != stored {
            return Err(Error::BadChecksum {
                what: "header".to_owned(),
            });
        }

        let mut found_sections: [Option<&'a [u8]>; 6] = [None; 6];
        let mut sizes = Vec::new();
        let mut next = header_end as u64;
        for entry in bytes[at..table_end].chunks_exact(ENTRY_LEN) {
            let tag: Tag = entry[..4].try_into().map_err(|_| Error::Truncated)?;
            let offset = u64_at(entry, 4).ok_or(Error::Truncated)?;
            let len = u64_at(entry, 12).ok_or(Error::Truncated)?;
            let crc = u32_at(entry, 20).ok_or(Error::Truncated)?;
            let index = TAGS
                .iter()
                .position(|&t| t == tag)
                .ok_or(Error::Malformed("an unknown section"))?;
            if found_sections[index].is_some() {
                return Err(Error::Malformed("a section appears twice"));
            }
            if offset != next {
                return Err(Error::Malformed("sections have gaps or overlap"));
            }
            let end = offset
                .checked_add(len)
                .ok_or(Error::Malformed("a section's length overflows"))?;
            if end > bytes.len() as u64 {
                return Err(Error::Truncated);
            }
            let payload = &bytes[offset as usize..end as usize];
            if crc32fast::hash(payload) != crc {
                return Err(Error::BadChecksum {
                    what: format!("{} section", tag_name(tag)),
                });
            }
            found_sections[index] = Some(payload);
            sizes.push((tag_name(tag), payload.len()));
            next = end;
        }
        if next != bytes.len() as u64 {
            return Err(Error::Malformed("bytes after the last section"));
        }
        let [
            Some(meta),
            Some(hart),
            Some(plat),
            Some(virt),
            Some(ram),
            Some(disk),
        ] = found_sections
        else {
            return Err(Error::Malformed("a section is missing"));
        };
        Ok(Self {
            emulator: found,
            meta,
            hart,
            plat,
            virt,
            ram,
            disk,
            file_len: bytes.len(),
        })
    }

    /// The emulator version the snapshot records.
    #[must_use]
    pub fn emulator(&self) -> &str {
        &self.emulator
    }

    /// The machine's layout as the snapshot records it, for
    /// [`Machine::check_layout`].
    #[must_use]
    pub fn layout(&self) -> &[u8] {
        self.meta
    }

    /// Headline numbers, read from the section headers without decoding RAM.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if a section's header is invalid.
    pub fn info(&self) -> Result<Info, Error> {
        let ram = ram::info(self.ram).map_err(|error| Error::Corrupt {
            section: "RAM",
            error,
        })?;
        let disks = disks::info(self.disk).map_err(|error| Error::Corrupt {
            section: "DISK",
            error,
        })?;
        Ok(Info {
            emulator: self.emulator.clone(),
            format: FORMAT_VERSION,
            bytes: self.file_len,
            sections: vec![
                ("META".into(), self.meta.len()),
                ("HART".into(), self.hart.len()),
                ("PLAT".into(), self.plat.len()),
                ("VIRT".into(), self.virt.len()),
                ("RAM".into(), self.ram.len()),
                ("DISK".into(), self.disk.len()),
            ],
            ram,
            disks,
        })
    }

    /// Restores the snapshot into `machine`, which the host has built with
    /// the same RAM and devices as the machine it was taken from, and its
    /// `disks` (one per disk device).
    ///
    /// Everything is checked and decoded before anything is changed: the
    /// layout, the disks' identities and sizes, RAM and every overlay. Each
    /// disk's overlay is then replaced by the snapshot's, and the machine's
    /// state, RAM included, with them. If any step fails the machine and
    /// disks are put back as they were. Afterwards the hart's caches are
    /// empty and the guest resumes where it was, with the clock where it
    /// was.
    ///
    /// # Errors
    /// [`Error::Layout`] or [`Error::Machine`] if the machine is not the one
    /// saved; [`Error::Disk`] or [`Error::DiskIdentity`] if the disks are
    /// not; [`Error::Corrupt`] or [`Error::Decompress`] if a section does
    /// not decode; [`Error::Storage`] if a disk's storage fails.
    pub fn restore(&self, machine: &mut Machine, disks: &mut [DiskSlot<'_>]) -> Result<(), Error> {
        self.restore_with(machine, disks, RestoreOptions::default(), &mut |_| {})
    }

    /// [`Snapshot::restore`], choosing how RAM is checked and reporting each
    /// step to `on_phase`.
    ///
    /// With [`RamCheck::Skip`] a frame that will not decode is found only
    /// while RAM is being written, after the overlays and the machine's state
    /// have been replaced: the error is then [`Error::Decompress`], and the
    /// machine is half restored. Discard it. (The same is true of any error
    /// [`Error::Storage`] from a restore that reached the RAM write.)
    ///
    /// # Errors
    /// As [`Snapshot::restore`].
    pub fn restore_with(
        &self,
        machine: &mut Machine,
        disks: &mut [DiskSlot<'_>],
        options: RestoreOptions,
        on_phase: &mut dyn FnMut(Phase),
    ) -> Result<(), Error> {
        machine.check_layout(self.meta).map_err(Error::Machine)?;
        let entries = disks::parse(self.disk).map_err(|error| Error::Corrupt {
            section: "DISK",
            error,
        })?;
        let mut targets = match_disks(machine, disks)?;
        if entries.len() != targets.len()
            || entries.iter().zip(&targets).any(|(e, t)| e.slot != t.slot)
        {
            return Err(Error::Layout(
                "the snapshot's disks are not the machine's disk devices".to_owned(),
            ));
        }
        for (entry, target) in entries.iter().zip(&targets) {
            let found = target.disk.base_id();
            if found != entry.base_id {
                return Err(Error::DiskIdentity {
                    slot: entry.slot,
                    snapshot: entry.base_id,
                    found,
                });
            }
            if target.disk.image_size() != entry.image_size {
                return Err(Error::Disk {
                    slot: entry.slot,
                    why: format!(
                        "the snapshot's disk is {} bytes and this one is {}",
                        entry.image_size,
                        target.disk.image_size()
                    ),
                });
            }
        }

        on_phase(Phase::Checked);
        // Check everything before changing anything. RAM is decoded once into
        // a scratch buffer to prove every frame good (unless the host asked
        // not to); it is then written into the machine's own buffer, which is
        // never reallocated.
        let ram = ram::check(self.ram, machine.ram().len(), options.ram)?;
        on_phase(Phase::RamChecked);
        let deltas = entries
            .iter()
            .map(disks::Entry::delta)
            .collect::<Result<Vec<_>, _>>()?;
        let state = MachineState {
            layout: self.meta.to_vec(),
            hart: self.hart.to_vec(),
            platform: self.plat.to_vec(),
            devices: self.virt.to_vec(),
        };

        // Apply. The overlays first, keeping the old ones to put back.
        let mut before: Vec<OverlayDelta> = Vec::new();
        for target in &mut targets {
            before.push(target.disk.export_overlay().map_err(Error::Storage)?);
        }
        let rollback = |targets: &mut [&mut DiskSlot<'_>], upto: usize, before: &[OverlayDelta]| {
            for (target, old) in targets.iter_mut().zip(before).take(upto) {
                let _ = target.disk.import_overlay(old);
            }
        };
        for (done, (target, delta)) in targets.iter_mut().zip(&deltas).enumerate() {
            if let Err(e) = target.disk.import_overlay(delta) {
                // This disk may be half-replaced too, so it goes back as well.
                rollback(&mut targets, done + 1, &before);
                return Err(Error::Storage(e));
            }
        }
        on_phase(Phase::OverlaysImported);
        if let Err(e) = machine.restore_state(&state) {
            let all = targets.len();
            rollback(&mut targets, all, &before);
            return Err(Error::Machine(e));
        }
        on_phase(Phase::StateApplied);
        // The frames all decoded in the check above (unless it was skipped),
        // so this fails only if the host is out of memory; the machine is
        // then not usable, and the caller must discard it (as for
        // `Error::Storage`).
        ram.write(machine.ram_mut(), options.ram_is_zero)?;
        on_phase(Phase::RamWritten);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
