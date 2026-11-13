//! Saving and restoring the machine's state, for snapshots.
//!
//! [`Machine::save_state`] writes everything the guest can observe into four
//! byte strings; [`Machine::restore_state`] reads them back into a machine of
//! the same shape. The container that puts them in a file, with RAM and the
//! disks, is the `rvpod-snapshot` crate. Each component writes itself (see
//! `rvpod-state`), so this module only decides the order and the checks.
//!
//! # What is saved
//!
//! | Part | Saved |
//! | --- | --- |
//! | `layout` | RAM size, the slot of each virtio device with its kind and configuration (a disk's capacity, read-only flag and serial), the agent's slot |
//! | `hart` | `x` and `f` registers, `pc`, privilege, every CSR, the LR/SC reservation, `instret`, and the `WFI` and SBI flags |
//! | `platform` | `mtime`, the SBI timer deadline, the external interrupt lines, the interrupt-recompute flag, `tohost`, the CLINT, PLIC and UART (registers, FIFOs, unread output) |
//! | `devices` | per virtio slot: transport registers, feature negotiation, every queue's addresses, size, `ready`, `next_avail` and `next_used`, status, and the device's own state (console buffers) |
//!
//! # What is not
//!
//! The TLB and the decoded-instruction cache are optimisations, flushed on
//! restore. Host backends (disk contents, the entropy source, the agent's
//! host end) are attached by the host before restore, which checks the
//! `layout`. [`Machine::pace_idle`] is the host's choice. RAM and disks are
//! the container's business.
//!
//! # Atomicity
//!
//! A restore that fails leaves the machine as it was. Everything is read and
//! checked before any of it is applied; the one step that can still fail,
//! loading a virtio device's own state, is undone from a copy taken first.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use rvpod_core::Hart;
use rvpod_devices::{Clint, Plic, Uart16550};
use rvpod_state::{Reader, StateError, Writer};

use crate::Machine;
use crate::bus::RAM_BASE;

/// A machine's state, before RAM: the byte strings [`Machine::save_state`]
/// returns and [`Machine::restore_state`] reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineState {
    pub layout: Vec<u8>,
    pub hart: Vec<u8>,
    pub platform: Vec<u8>,
    pub devices: Vec<u8>,
}

/// Why a machine cannot be saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// A virtio device has a request in flight on the host side (a disk read
    /// waiting for a chunk): its half would be lost. Run until it is served.
    Busy { slot: usize },
    /// The SBI has a shutdown or reset request the host has not seen yet.
    ResetPending,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::Busy { slot } => write!(
                f,
                "the device in virtio slot {slot} has a request in flight on the host side"
            ),
            SaveError::ResetPending => f.write_str("the guest has a reset request pending"),
        }
    }
}

impl core::error::Error for SaveError {}

/// Why a state cannot be restored into a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// The host attached something different from what the snapshot was
    /// taken with: another RAM size, other devices, a disk of another size.
    /// The text says what.
    Layout(String),
    /// A section is malformed.
    State {
        section: &'static str,
        error: StateError,
    },
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RestoreError::Layout(why) => write!(f, "the machine is not the one saved: {why}"),
            RestoreError::State { section, error } => {
                write!(f, "the {section} state is damaged: {error}")
            }
        }
    }
}

impl core::error::Error for RestoreError {}

fn section(name: &'static str) -> impl Fn(StateError) -> RestoreError {
    move |error| RestoreError::State {
        section: name,
        error,
    }
}

/// What the platform half of the state holds, read but not yet applied.
struct Platform {
    mtime: u64,
    sbi_timer: u64,
    external_mip: u64,
    irq_dirty: bool,
    tohost: Option<u64>,
    host_request: Option<u64>,
    clint: Clint,
    plic: Plic,
    uart: Uart16550,
}

impl Platform {
    fn load(bytes: &[u8]) -> Result<Self, StateError> {
        let mut r = Reader::new(bytes);
        let platform = Self {
            mtime: r.u64()?,
            sbi_timer: r.u64()?,
            external_mip: r.u64()?,
            irq_dirty: r.bool()?,
            tohost: r.opt_u64()?,
            host_request: r.opt_u64()?,
            clint: Clint::load_state(&mut r)?,
            plic: Plic::load_state(&mut r)?,
            uart: Uart16550::load_state(&mut r)?,
        };
        r.finish()?;
        Ok(platform)
    }
}

/// A layout record, taken apart for describing a difference.
struct Shape {
    ram: u64,
    slots: Vec<Vec<u8>>,
}

impl Shape {
    fn read(bytes: &[u8]) -> Result<Self, StateError> {
        let mut r = Reader::new(bytes);
        let _base = r.u64()?;
        let ram = r.u64()?;
        let n = r.count(4)?;
        let mut slots = Vec::new();
        for _ in 0..n {
            slots.push(r.bytes()?.to_vec());
        }
        let _agent = r.opt_u64()?;
        r.finish()?;
        Ok(Self { ram, slots })
    }
}

impl Machine {
    /// The machine's RAM, from [`RAM_BASE`].
    #[must_use]
    pub fn ram(&self) -> &[u8] {
        &self.bus.ram
    }

    /// The machine's RAM, writable. A restore fills it in place after
    /// [`Machine::restore_state`] (which leaves RAM alone), so the buffer is
    /// never reallocated: in WebAssembly, linear memory does not shrink, and
    /// a second copy of RAM would stay for the life of the page.
    pub fn ram_mut(&mut self) -> &mut [u8] {
        &mut self.bus.ram
    }

    /// What identifies this machine's shape: RAM size and the devices in
    /// each virtio slot. A snapshot can only be restored into a machine whose
    /// layout is the same.
    #[must_use]
    pub fn layout(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(RAM_BASE);
        w.u64(self.bus.ram.len() as u64);
        w.u32(self.bus.virtio.len() as u32);
        for slot in &self.bus.virtio {
            let mut inner = Writer::new();
            slot.layout(&mut inner);
            w.nested(&inner);
        }
        w.opt_u64(self.agent_slot.map(|s| s as u64));
        w.into_vec()
    }

    /// Checks that nothing is in flight on the host side. A snapshot is
    /// taken between instructions with every request the guest made already
    /// answered; the guest's own device state is all in RAM and the saved
    /// registers, but a disk read waiting for a chunk is half in the host.
    ///
    /// # Errors
    /// [`SaveError`] naming what is in flight.
    pub fn check_quiescent(&self) -> Result<(), SaveError> {
        if self.reset.is_some() {
            return Err(SaveError::ResetPending);
        }
        match self
            .bus
            .virtio
            .iter()
            .position(rvpod_devices::virtio::Mmio::is_busy)
        {
            Some(slot) => Err(SaveError::Busy { slot }),
            None => Ok(()),
        }
    }

    /// Writes the machine's state (not its RAM or disks).
    ///
    /// # Errors
    /// [`SaveError`] if the machine is not quiescent.
    pub fn save_state(&self) -> Result<MachineState, SaveError> {
        self.check_quiescent()?;
        let mut hart = Writer::new();
        self.hart.save_state(&mut hart);

        let bus = &self.bus;
        let mut p = Writer::new();
        p.u64(bus.mtime);
        p.u64(self.sbi_timer);
        p.u64(self.external_mip);
        p.bool(bus.irq_dirty);
        p.opt_u64(bus.tohost);
        p.opt_u64(bus.host_request);
        bus.clint.save_state(&mut p);
        bus.plic.save_state(&mut p);
        bus.uart.save_state(&mut p);

        let mut d = Writer::new();
        d.u32(bus.virtio.len() as u32);
        for slot in &bus.virtio {
            let mut inner = Writer::new();
            slot.save_state(&mut inner);
            d.nested(&inner);
        }
        Ok(MachineState {
            layout: self.layout(),
            hart: hart.into_vec(),
            platform: p.into_vec(),
            devices: d.into_vec(),
        })
    }

    /// The virtio device ID in each slot (2 is a disk, 3 a console, 4 an
    /// entropy source), from slot 0.
    #[must_use]
    pub fn virtio_device_ids(&self) -> Vec<u32> {
        self.bus
            .virtio
            .iter()
            .map(|slot| {
                let mut w = Writer::new();
                slot.layout(&mut w);
                Reader::new(w.as_bytes()).u32().unwrap_or(0)
            })
            .collect()
    }

    /// Checks that `saved` (from [`MachineState::layout`]) describes this
    /// machine: the same RAM and the same devices configured the same way.
    ///
    /// # Errors
    /// [`RestoreError::Layout`], saying what differs.
    pub fn check_layout(&self, saved: &[u8]) -> Result<(), RestoreError> {
        match self.layout_difference(saved) {
            Some(why) => Err(RestoreError::Layout(why)),
            None => Ok(()),
        }
    }

    /// Says how the saved layout differs from this machine's, in words.
    fn layout_difference(&self, saved: &[u8]) -> Option<String> {
        let ours = self.layout();
        if ours == saved {
            return None;
        }
        let (Ok(ours), Ok(theirs)) = (Shape::read(&ours), Shape::read(saved)) else {
            return Some(String::from("the layout record is unreadable"));
        };
        if ours.ram != theirs.ram {
            return Some(alloc::format!(
                "it had {} MiB of RAM and this machine has {} MiB",
                theirs.ram >> 20,
                ours.ram >> 20
            ));
        }
        if ours.slots.len() != theirs.slots.len() {
            return Some(alloc::format!(
                "it had {} virtio devices and this machine has {}",
                theirs.slots.len(),
                ours.slots.len()
            ));
        }
        for (slot, (a, b)) in ours.slots.iter().zip(&theirs.slots).enumerate() {
            if a != b {
                return Some(if a.get(..4) == b.get(..4) {
                    alloc::format!(
                        "the device in virtio slot {slot} is configured differently \
                         (a disk of another size, or read-only, say)"
                    )
                } else {
                    alloc::format!("virtio slot {slot} holds a different kind of device")
                });
            }
        }
        Some(String::from("the agent channel is in a different slot"))
    }

    /// Replaces the machine's state with `state`, which holds everything but
    /// RAM: the caller then fills [`Machine::ram_mut`] (the snapshot crate
    /// checks its RAM image first, so that cannot fail halfway). The host
    /// must already have attached the same devices (see
    /// [`Machine::layout`]); the caches are flushed. If this fails the
    /// machine is as it was.
    ///
    /// # Errors
    /// [`RestoreError`] if the layout differs or a section is damaged.
    pub fn restore_state(&mut self, state: &MachineState) -> Result<(), RestoreError> {
        if let Some(why) = self.layout_difference(&state.layout) {
            return Err(RestoreError::Layout(why));
        }

        // Read everything first.
        let mut hart = Hart::new(RAM_BASE);
        hart.load_state(&mut Reader::new(&state.hart))
            .map_err(section("hart"))?;
        let platform = Platform::load(&state.platform).map_err(section("platform"))?;
        let mut r = Reader::new(&state.devices);
        let n = r.u32().map_err(section("devices"))? as usize;
        if n != self.bus.virtio.len() {
            return Err(section("devices")(StateError::Invalid(
                "a different number of devices",
            )));
        }
        let mut blobs = Vec::with_capacity(n);
        for _ in 0..n {
            blobs.push(r.nested().map_err(section("devices"))?);
        }
        r.finish().map_err(section("devices"))?;

        // Then apply. Loading a device is the one thing left that can fail
        // (a device's own state is opaque to the checks above), so keep a
        // copy of each device's state to put back.
        let before: Vec<Vec<u8>> = self
            .bus
            .virtio
            .iter()
            .map(|slot| {
                let mut w = Writer::new();
                slot.save_state(&mut w);
                w.into_vec()
            })
            .collect();
        for (done, blob) in blobs.iter_mut().enumerate() {
            if let Err(error) = self.bus.virtio[done].load_state(blob) {
                for (slot, old) in self.bus.virtio.iter_mut().zip(&before).take(done) {
                    // The device wrote this itself a moment ago.
                    let _ = slot.load_state(&mut Reader::new(old));
                }
                return Err(section("devices")(error));
            }
        }

        // The host's configuration of the hart is not in the snapshot.
        hart.ebreak_halts = self.hart.ebreak_halts;
        hart.sbi_in_host = self.hart.sbi_in_host;
        self.hart = hart;
        let bus = &mut self.bus;
        bus.mtime = platform.mtime;
        bus.irq_dirty = platform.irq_dirty;
        bus.tohost = platform.tohost;
        bus.host_request = platform.host_request;
        bus.clint = platform.clint;
        bus.plic = platform.plic;
        bus.uart = platform.uart;
        self.sbi_timer = platform.sbi_timer;
        self.external_mip = platform.external_mip;
        self.reset = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;

    use rvpod_core::{Bus, Size};
    use rvpod_devices::virtio::{Block, Disk, DiskError, Ready};

    use super::*;
    use crate::bus::VIRTIO_BASE;

    /// A disk that is never ready, as one waiting for a chunk is.
    struct Waiting {
        ready: bool,
    }

    impl Disk for Waiting {
        fn size(&self) -> u64 {
            4096 * 8
        }
        fn ensure(&mut self, _: u64, _: u64, _: bool) -> Result<Ready, DiskError> {
            Ok(if self.ready {
                Ready::Ready
            } else {
                Ready::Pending
            })
        }
        fn read(&mut self, _: u64, buf: &mut [u8]) -> Result<(), DiskError> {
            buf.fill(7);
            Ok(())
        }
        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), DiskError> {
            Ok(())
        }
    }

    fn store(machine: &mut Machine, offset: u64, value: u64) {
        machine
            .bus
            .store(VIRTIO_BASE + offset, Size::Word, value)
            .unwrap();
    }

    /// Brings the disk's queue up and offers one read request.
    fn start_read(machine: &mut Machine) {
        let (desc, avail, used) = (RAM_BASE, RAM_BASE + 0x1000, RAM_BASE + 0x2000);
        let (header, data, status) = (RAM_BASE + 0x3000, RAM_BASE + 0x4000, RAM_BASE + 0x5000);
        store(machine, 0x070, 0);
        store(machine, 0x070, 3);
        store(machine, 0x024, 1);
        store(machine, 0x020, 1); // VERSION_1
        store(machine, 0x070, 11);
        store(machine, 0x030, 0);
        store(machine, 0x038, 8);
        for (offset, addr) in [(0x080, desc), (0x090, avail), (0x0a0, used)] {
            store(machine, offset, addr & 0xffff_ffff);
            store(machine, offset + 4, addr >> 32);
        }
        store(machine, 0x044, 1);
        store(machine, 0x070, 15);
        let descriptor = |addr: u64, len: u32, flags: u16, next: u16| {
            let mut d = [0u8; 16];
            d[..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..].copy_from_slice(&next.to_le_bytes());
            d
        };
        let table: Vec<u8> = [
            descriptor(header, 16, 1, 1),
            descriptor(data, 512, 1 | 2, 2),
            descriptor(status, 1, 2, 0),
        ]
        .concat();
        machine.load_raw(desc, &table).unwrap();
        machine.load_raw(header, &[0; 16]).unwrap(); // a read of sector 0
        machine.load_raw(avail + 2, &1u16.to_le_bytes()).unwrap(); // one chain offered
        store(machine, 0x050, 0);
    }

    #[test]
    fn a_request_waiting_for_the_host_stops_a_snapshot_until_it_is_served() {
        let mut machine = Machine::new(1 << 20);
        let slot = machine
            .add_virtio(Box::new(Block::new(
                Box::new(Waiting { ready: false }),
                false,
                "w",
            )))
            .unwrap();
        assert_eq!(machine.check_quiescent(), Ok(()));
        start_read(&mut machine);
        assert_eq!(machine.check_quiescent(), Err(SaveError::Busy { slot }));
        assert_eq!(machine.save_state(), Err(SaveError::Busy { slot }));
    }

    #[test]
    fn a_request_the_disk_can_serve_leaves_nothing_in_flight() {
        let mut machine = Machine::new(1 << 20);
        machine
            .add_virtio(Box::new(Block::new(
                Box::new(Waiting { ready: true }),
                false,
                "w",
            )))
            .unwrap();
        start_read(&mut machine);
        assert_eq!(machine.check_quiescent(), Ok(()));
        let state = machine.save_state().unwrap();
        assert!(!state.devices.is_empty());
    }

    #[test]
    fn a_device_that_fails_to_load_rolls_the_others_back() {
        use rvpod_devices::virtio::console::Console;
        let build = || {
            let mut m = Machine::new(1 << 16);
            m.add_agent_channel().unwrap();
            m.add_virtio(Box::new(Console::default())).unwrap();
            m
        };
        let mut a = build();
        a.agent_send(b"hello");
        let state = a.save_state().unwrap();

        // Damage the second console's state (an over-long buffer), which is
        // only found when it is loaded, after the first has been.
        let mut bad = state.clone();
        let tail = bad.devices.len();
        bad.devices.truncate(tail - 8);
        bad.devices.extend_from_slice(&[0xff; 8]);
        let mut b = build();
        b.agent_send(b"other");
        let before = b.save_state().unwrap();
        assert!(b.restore_state(&bad).is_err());
        assert_eq!(b.save_state().unwrap(), before);

        b.restore_state(&state).unwrap();
        assert_eq!(b.save_state().unwrap(), state);
    }
}
