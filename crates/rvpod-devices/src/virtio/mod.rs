//! virtio over MMIO: the transport, split virtqueues, and the devices (block,
//! console, entropy and network).
//!
//! [`Mmio`] implements the modern (version 2) virtio-mmio register layout of
//! the virtio 1.2 specification, section 4.2.2, once for every device. A
//! device implements [`VirtioDevice`]: its ID, feature bits, configuration
//! space, and what to do with each descriptor chain the driver makes
//! available. Queues are processed synchronously when the driver writes
//! `QueueNotify`, so a request is complete, and its interrupt raised, before
//! the store that kicked it retires.
//!
//! Devices reach guest memory only through [`GuestMemory`], which the
//! machine provides for the duration of an MMIO access.

pub mod block;
pub mod console;
pub mod net;
mod queue;
pub mod rng;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::Any;

use rvpod_state::{Reader, StateError, Writer};

pub use block::{Block, Disk, DiskError, MemoryDisk, Ready};
pub use console::Console;
pub use net::Net;
pub use queue::{BadQueue, Chain, MAX_CHAIN_BYTES, Processed, Queue};
pub use rng::{Entropy, Rng};

/// The size of each virtio-mmio register window.
pub const SIZE: u64 = 0x1000;

/// `VIRTIO_F_VERSION_1`: the device follows virtio 1.x, not the legacy
/// interface. The transport always offers it, and refuses a driver that
/// does not accept it.
pub const F_VERSION_1: u64 = 1 << 32;

/// The device's view of guest physical memory.
pub trait GuestMemory {
    /// Copies guest memory at `addr` into `buf`. Returns `false`, copying
    /// nothing, if any of it is outside RAM.
    fn read(&mut self, addr: u64, buf: &mut [u8]) -> bool;
    /// Copies `data` into guest memory at `addr`. Returns `false`, writing
    /// nothing, if any of it is outside RAM.
    fn write(&mut self, addr: u64, data: &[u8]) -> bool;
}

/// A virtio device behind the MMIO transport.
pub trait VirtioDevice {
    /// The virtio device ID (1 for network, 2 for block, 3 for console, 4 for
    /// entropy).
    fn device_id(&self) -> u32;
    /// Device-specific feature bits. The transport adds [`F_VERSION_1`].
    fn features(&self) -> u64;
    /// How many virtqueues the device has.
    fn queues(&self) -> usize;
    /// Reads `len` bytes (1, 2, 4 or 8) of configuration space at `offset`.
    fn read_config(&self, offset: u64, len: usize) -> u64;
    /// Whether the device can use another chain from `queue` now. A device
    /// that answers `false` leaves the driver's buffers queued until a
    /// later notification or [`Mmio::kick`].
    fn ready(&self, _queue: usize) -> bool {
        true
    }
    /// Whether `chain` can be handled now. A device that answers `false`
    /// leaves the chain, and any after it, queued until a later
    /// notification or [`Mmio::kick`]: virtio-blk waits like this for data
    /// that is still being fetched. May read the chain, but must not
    /// change anything the guest sees.
    ///
    /// # Errors
    /// [`BadQueue`] for a chain no conforming driver would send.
    fn can_process(&mut self, _queue: usize, _chain: &mut Chain<'_>) -> Result<bool, BadQueue> {
        Ok(true)
    }
    /// Handles one descriptor chain from queue `queue`, returning how many
    /// bytes it wrote into the chain's device-writable buffers.
    ///
    /// # Errors
    /// [`BadQueue`] for a chain no conforming driver would send (too long,
    /// or outside guest memory); the device then needs a reset.
    fn process(&mut self, queue: usize, chain: &mut Chain<'_>) -> Result<u32, BadQueue>;
    /// Returns the device to its initial state when the driver resets it.
    fn reset(&mut self) {}
    /// Writes what the device's own state is, beyond the transport's: the
    /// bytes it is holding for the guest, say. Nothing by default. Host
    /// backends (a disk, an entropy source) are not state; the host
    /// re-attaches them.
    fn save_state(&self, _w: &mut Writer) {}
    /// Reads what [`VirtioDevice::save_state`] wrote. It must read and
    /// check everything before it changes anything, so that a failure
    /// leaves the device as it was.
    ///
    /// # Errors
    /// [`StateError`] for input the device could not have written.
    fn load_state(&mut self, r: &mut Reader<'_>) -> Result<(), StateError> {
        r.finish()
    }
    /// Writes what identifies the device's configuration (a disk's
    /// capacity, say), so a restore can check the host attached the same
    /// thing. Nothing by default.
    fn layout(&self, _w: &mut Writer) {}
    /// Whether the device has work in flight on the host side (a request
    /// waiting for data that is still being fetched). A snapshot refuses a
    /// machine for which this is true: the host's half of the request would
    /// be lost.
    fn is_busy(&self) -> bool {
        false
    }
    /// The device as [`Any`], so the host can reach a concrete device
    /// behind the transport (to feed a console, say).
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// The most entries a queue may have.
pub const QUEUE_SIZE_MAX: u16 = 256;

/// Device status bits the driver sets (virtio 1.2, 2.1).
pub mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
    pub const DEVICE_NEEDS_RESET: u32 = 64;
    pub const FAILED: u32 = 128;
}

/// `InterruptStatus` bits.
const INT_USED_BUFFER: u32 = 1;

/// A virtio-mmio transport around one device.
pub struct Mmio {
    device: Box<dyn VirtioDevice + Send>,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u32,
    queues: Vec<Queue>,
    interrupt_status: u32,
    status: u32,
}

impl core::fmt::Debug for Mmio {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Mmio")
            .field("device_id", &self.device.device_id())
            .field("status", &self.status)
            .field("interrupt_status", &self.interrupt_status)
            .finish_non_exhaustive()
    }
}

impl Mmio {
    #[must_use]
    pub fn new(device: Box<dyn VirtioDevice + Send>) -> Self {
        let queues = (0..device.queues()).map(|_| Queue::default()).collect();
        Self {
            device,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            queues,
            interrupt_status: 0,
            status: 0,
        }
    }

    /// The device behind this transport.
    pub fn device_mut(&mut self) -> &mut dyn VirtioDevice {
        &mut *self.device
    }

    /// Processes `queue` as if the driver had notified it: for a device
    /// whose work starts on the host side, such as console input.
    pub fn kick(&mut self, queue: usize, memory: &mut dyn GuestMemory) {
        self.notify(queue, memory);
    }

    /// Writes the transport's registers, its queues and the device's own
    /// state. The guest's view of the device is all here.
    pub fn save_state(&self, w: &mut Writer) {
        w.u32(self.device.device_id());
        w.u32(self.device_features_sel);
        w.u64(self.driver_features);
        w.u32(self.driver_features_sel);
        w.u32(self.queue_sel);
        w.u32(self.interrupt_status);
        w.u32(self.status);
        w.u32(self.queues.len() as u32);
        for queue in &self.queues {
            queue.save_state(w);
        }
        let mut device = Writer::new();
        self.device.save_state(&mut device);
        w.nested(&device);
    }

    /// Reads what [`Mmio::save_state`] wrote into this transport, which must
    /// wrap the same kind of device. Nothing changes if this fails.
    ///
    /// # Errors
    /// [`StateError`] if the input is short or malformed, or was saved from a
    /// different kind of device.
    pub fn load_state(&mut self, r: &mut Reader<'_>) -> Result<(), StateError> {
        if r.u32()? != self.device.device_id() {
            return Err(StateError::Invalid("a different kind of virtio device"));
        }
        let device_features_sel = r.u32()?;
        let driver_features = r.u64()?;
        let driver_features_sel = r.u32()?;
        let queue_sel = r.u32()?;
        let interrupt_status = r.u32()?;
        let status = r.u32()?;
        if r.u32()? as usize != self.queues.len() {
            return Err(StateError::Invalid("a different number of queues"));
        }
        let mut queues = Vec::with_capacity(self.queues.len());
        for _ in 0..self.queues.len() {
            queues.push(Queue::load_state(r)?);
        }
        let mut device = r.nested()?;
        r.finish()?;
        self.device.load_state(&mut device)?;
        self.device_features_sel = device_features_sel;
        self.driver_features = driver_features;
        self.driver_features_sel = driver_features_sel;
        self.queue_sel = queue_sel;
        self.interrupt_status = interrupt_status;
        self.status = status;
        self.queues = queues;
        Ok(())
    }

    /// Writes what identifies the device attached here: its ID and its own
    /// configuration (see [`VirtioDevice::layout`]).
    pub fn layout(&self, w: &mut Writer) {
        w.u32(self.device.device_id());
        self.device.layout(w);
    }

    /// Whether the device has work in flight on the host side.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.device.is_busy()
    }

    /// Whether the device's interrupt line is asserted.
    #[must_use]
    pub const fn interrupt(&self) -> bool {
        self.interrupt_status != 0
    }

    fn features(&self) -> u64 {
        self.device.features() | F_VERSION_1
    }

    fn selected(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn reset(&mut self) {
        self.device.reset();
        for queue in &mut self.queues {
            *queue = Queue::default();
        }
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.status = 0;
    }

    /// Reads a register. Registers are 32 bits; configuration space (from
    /// 0x100) may be read at any width.
    pub fn read(&mut self, offset: u64, len: usize) -> u64 {
        if offset >= 0x100 {
            return self.device.read_config(offset - 0x100, len);
        }
        let value: u32 = match offset {
            0x000 => 0x7472_6976, // "virt"
            0x004 => 2,           // version: modern
            0x008 => self.device.device_id(),
            0x00c => 0x646f_7072, // vendor: "rpod"
            0x010 => match self.device_features_sel {
                0 => self.features() as u32,
                1 => (self.features() >> 32) as u32,
                _ => 0,
            },
            0x034 => {
                if self.selected().is_some() {
                    u32::from(QUEUE_SIZE_MAX)
                } else {
                    0
                }
            }
            0x044 => self.selected().map_or(0, |q| u32::from(q.ready)),
            0x060 => self.interrupt_status,
            0x070 => self.status,
            // Everything else, including the configuration generation (the
            // configuration never changes), reads as zero.
            _ => 0,
        };
        u64::from(value)
    }

    /// Writes a register, processing a queue if the driver notifies one.
    pub fn write(&mut self, offset: u64, value: u32, memory: &mut dyn GuestMemory) {
        let set_low = |field: &mut u64| *field = (*field & !0xffff_ffff) | u64::from(value);
        let set_high = |field: &mut u64| *field = (*field & 0xffff_ffff) | u64::from(value) << 32;
        match offset {
            0x014 => self.device_features_sel = value,
            0x020 => match self.driver_features_sel {
                0 => set_low(&mut self.driver_features),
                1 => set_high(&mut self.driver_features),
                _ => {}
            },
            0x024 => self.driver_features_sel = value,
            0x030 => self.queue_sel = value,
            0x038 => {
                if let Some(q) = self.selected() {
                    // A size must be a power of two no larger than the maximum.
                    let size = value as u16;
                    if value <= u32::from(QUEUE_SIZE_MAX) && size.is_power_of_two() {
                        q.size = size;
                    }
                }
            }
            0x044 => {
                if let Some(q) = self.selected() {
                    q.ready = value & 1 != 0;
                }
            }
            0x050 => self.notify(value as usize, memory),
            0x064 => self.interrupt_status &= !value,
            0x070 => {
                if value == 0 {
                    self.reset();
                } else {
                    let mut value = value;
                    // FEATURES_OK sticks only if the driver accepted a subset
                    // of what was offered, including VERSION_1.
                    let accepted = self.driver_features & !self.features() == 0
                        && self.driver_features & F_VERSION_1 != 0;
                    if value & status::FEATURES_OK != 0 && !accepted {
                        value &= !status::FEATURES_OK;
                    }
                    self.status = value;
                }
            }
            0x080 => self.selected().map_or((), |q| set_low(&mut q.desc)),
            0x084 => self.selected().map_or((), |q| set_high(&mut q.desc)),
            0x090 => self.selected().map_or((), |q| set_low(&mut q.driver)),
            0x094 => self.selected().map_or((), |q| set_high(&mut q.driver)),
            0x0a0 => self.selected().map_or((), |q| set_low(&mut q.device)),
            0x0a4 => self.selected().map_or((), |q| set_high(&mut q.device)),
            _ => {}
        }
    }

    /// Processes every chain the driver has made available on `queue`.
    fn notify(&mut self, index: usize, memory: &mut dyn GuestMemory) {
        // A device that needs a reset does nothing until it gets one.
        if self.status & status::DRIVER_OK == 0 || self.status & status::DEVICE_NEEDS_RESET != 0 {
            return;
        }
        let Some(queue) = self.queues.get_mut(index) else {
            return;
        };
        if !queue.ready {
            return;
        }
        let device = &mut self.device;
        // A device that is not ready, or cannot yet handle this chain, leaves
        // it queued for later.
        let handle = |chain: &mut Chain<'_>| {
            if device.ready(index) && device.can_process(index, chain)? {
                device.process(index, chain).map(Some)
            } else {
                Ok(None)
            }
        };
        let processed = queue.process(memory, handle);
        // Chains completed before a failure still need their interrupt.
        if processed.interrupt {
            self.interrupt_status |= INT_USED_BUFFER;
        }
        if processed.failed {
            // The specification also has the device send a configuration
            // change interrupt here; Linux notices DEVICE_NEEDS_RESET on its
            // next status read without one, so none is sent.
            self.status |= status::DEVICE_NEEDS_RESET;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::virtio::console::Console;
    use alloc::vec;

    /// Flat guest memory starting at address 0.
    pub struct Ram(pub Vec<u8>);

    impl GuestMemory for Ram {
        fn read(&mut self, addr: u64, buf: &mut [u8]) -> bool {
            let start = addr as usize;
            match self.0.get(start..start + buf.len()) {
                Some(src) => {
                    buf.copy_from_slice(src);
                    true
                }
                None => false,
            }
        }
        fn write(&mut self, addr: u64, data: &[u8]) -> bool {
            let start = addr as usize;
            match self.0.get_mut(start..start + data.len()) {
                Some(dst) => {
                    dst.copy_from_slice(data);
                    true
                }
                None => false,
            }
        }
    }

    pub const DESC: u64 = 0x1000;
    pub const AVAIL: u64 = 0x2000;
    pub const USED: u64 = 0x3000;
    pub const QSIZE: u16 = 8;

    /// Drives a transport through the virtio initialisation sequence with
    /// one queue of `QSIZE` at fixed addresses.
    pub fn bring_up(mmio: &mut Mmio, ram: &mut Ram, features: u64) {
        mmio.write(0x070, 0, ram);
        mmio.write(0x070, status::ACKNOWLEDGE | status::DRIVER, ram);
        mmio.write(0x024, 0, ram);
        mmio.write(0x020, features as u32, ram);
        mmio.write(0x024, 1, ram);
        mmio.write(0x020, (features >> 32) as u32, ram);
        mmio.write(
            0x070,
            status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK,
            ram,
        );
        assert_ne!(mmio.read(0x070, 4) as u32 & status::FEATURES_OK, 0);
        mmio.write(0x030, 0, ram);
        mmio.write(0x038, u32::from(QSIZE), ram);
        mmio.write(0x080, DESC as u32, ram);
        mmio.write(0x090, AVAIL as u32, ram);
        mmio.write(0x0a0, USED as u32, ram);
        mmio.write(0x044, 1, ram);
        mmio.write(
            0x070,
            status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK,
            ram,
        );
    }

    /// Writes descriptor `index`.
    pub fn put_desc(ram: &mut Ram, index: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let at = (DESC + 16 * u64::from(index)) as usize;
        ram.0[at..at + 8].copy_from_slice(&addr.to_le_bytes());
        ram.0[at + 8..at + 12].copy_from_slice(&len.to_le_bytes());
        ram.0[at + 12..at + 14].copy_from_slice(&flags.to_le_bytes());
        ram.0[at + 14..at + 16].copy_from_slice(&next.to_le_bytes());
    }

    /// Makes the chain starting at `head` available as the next entry.
    pub fn offer(ram: &mut Ram, head: u16) {
        let idx_at = (AVAIL + 2) as usize;
        let idx = u16::from_le_bytes([ram.0[idx_at], ram.0[idx_at + 1]]);
        let slot = (AVAIL + 4 + 2 * u64::from(idx % QSIZE)) as usize;
        ram.0[slot..slot + 2].copy_from_slice(&head.to_le_bytes());
        ram.0[idx_at..idx_at + 2].copy_from_slice(&idx.wrapping_add(1).to_le_bytes());
    }

    /// The used ring's index and its entry `n` as (id, len).
    pub fn used(ram: &Ram, n: u16) -> (u16, u32, u32) {
        let r = |at: u64, len: usize| {
            let at = at as usize;
            let mut b = [0u8; 8];
            b[..len].copy_from_slice(&ram.0[at..at + len]);
            u64::from_le_bytes(b)
        };
        let entry = USED + 4 + 8 * u64::from(n % QSIZE);
        (
            r(USED + 2, 2) as u16,
            r(entry, 4) as u32,
            r(entry + 4, 4) as u32,
        )
    }

    struct Echo;

    impl VirtioDevice for Echo {
        fn device_id(&self) -> u32 {
            0x42
        }
        fn features(&self) -> u64 {
            1 << 3
        }
        fn queues(&self) -> usize {
            1
        }
        fn read_config(&self, offset: u64, _len: usize) -> u64 {
            offset + 0x10
        }
        /// Writes the readable bytes back reversed.
        fn process(&mut self, _queue: usize, chain: &mut Chain<'_>) -> Result<u32, BadQueue> {
            let mut data = chain.read_all()?;
            data.reverse();
            chain.write_all(&data)
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[test]
    fn identifies_itself_and_offers_version_1() {
        let mut mmio = Mmio::new(Box::new(Echo));
        let mut ram = Ram(vec![0; 0x4000]);
        assert_eq!(mmio.read(0x000, 4), 0x7472_6976);
        assert_eq!(mmio.read(0x004, 4), 2);
        assert_eq!(mmio.read(0x008, 4), 0x42);
        mmio.write(0x014, 1, &mut ram);
        assert_eq!(mmio.read(0x010, 4), 1); // bit 32 = VERSION_1
        mmio.write(0x014, 0, &mut ram);
        assert_eq!(mmio.read(0x010, 4), 1 << 3);
        assert_eq!(mmio.read(0x104, 4), 0x14);
    }

    #[test]
    fn refuses_a_driver_without_version_1() {
        let mut mmio = Mmio::new(Box::new(Echo));
        let mut ram = Ram(vec![0; 0x4000]);
        mmio.write(0x020, 1 << 3, &mut ram);
        mmio.write(0x070, status::FEATURES_OK, &mut ram);
        assert_eq!(mmio.read(0x070, 4) as u32 & status::FEATURES_OK, 0);
    }

    #[test]
    fn processes_a_chain_and_interrupts() {
        let mut mmio = Mmio::new(Box::new(Echo));
        let mut ram = Ram(vec![0; 0x8000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        ram.0[0x4000..0x4004].copy_from_slice(b"abcd");
        // A readable buffer chained to a writable one.
        put_desc(&mut ram, 0, 0x4000, 4, queue::F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 4, queue::F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(&ram.0[0x5000..0x5004], b"dcba");
        assert_eq!(used(&ram, 0), (1, 0, 4));
        assert!(mmio.interrupt());
        mmio.write(0x064, 1, &mut ram);
        assert!(!mmio.interrupt());
    }

    #[test]
    fn a_huge_descriptor_needs_a_reset_instead_of_an_allocation() {
        let mut mmio = Mmio::new(Box::new(Echo));
        let mut ram = Ram(vec![0; 0x8000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        // A good chain, then one claiming 4 GiB, in the same notification.
        ram.0[0x4000..0x4002].copy_from_slice(b"ok");
        put_desc(&mut ram, 0, 0x4000, 2, queue::F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 2, queue::F_WRITE, 0);
        put_desc(&mut ram, 2, 0x4000, u32::MAX, 0, 0);
        offer(&mut ram, 0);
        offer(&mut ram, 2);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(used(&ram, 0), (1, 0, 2), "the first chain completes");
        assert!(mmio.interrupt(), "and is signalled despite the failure");
        assert_ne!(mmio.read(0x070, 4) as u32 & status::DEVICE_NEEDS_RESET, 0);
        // Further notifications do nothing until a reset.
        mmio.write(0x064, 1, &mut ram);
        mmio.write(0x050, 0, &mut ram);
        assert!(!mmio.interrupt());
    }

    #[test]
    fn transport_state_round_trips_and_a_restored_transport_carries_on() {
        let mut a = Mmio::new(Box::new(Echo));
        let mut ram = Ram(vec![0; 0x8000]);
        bring_up(&mut a, &mut ram, F_VERSION_1);
        ram.0[0x4000..0x4004].copy_from_slice(b"abcd");
        put_desc(&mut ram, 0, 0x4000, 4, queue::F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 4, queue::F_WRITE, 0);
        offer(&mut ram, 0);
        a.write(0x050, 0, &mut ram);
        a.write(0x014, 1, &mut ram);
        assert!(a.interrupt());

        let mut w = Writer::new();
        a.save_state(&mut w);
        let bytes = w.into_vec();
        let mut b = Mmio::new(Box::new(Echo));
        b.load_state(&mut Reader::new(&bytes)).unwrap();
        let mut again = Writer::new();
        b.save_state(&mut again);
        assert_eq!(again.as_bytes(), &bytes[..]);
        assert!(b.interrupt());
        assert_eq!(b.read(0x070, 4), a.read(0x070, 4));
        assert_eq!(
            b.read(0x010, 4),
            a.read(0x010, 4),
            "the feature selector too"
        );

        // Both take the next chain from the same place in the ring.
        let mut ram_b = Ram(ram.0.clone());
        ram.0[0x4000..0x4004].copy_from_slice(b"wxyz");
        ram_b.0[0x4000..0x4004].copy_from_slice(b"wxyz");
        offer(&mut ram, 0);
        offer(&mut ram_b, 0);
        a.write(0x050, 0, &mut ram);
        b.write(0x050, 0, &mut ram_b);
        assert_eq!(ram.0, ram_b.0);
        assert_eq!(used(&ram_b, 1), (2, 0, 4));
    }

    #[test]
    fn transport_state_for_another_device_or_damaged_is_refused() {
        let mut a = Mmio::new(Box::new(Echo));
        let mut w = Writer::new();
        a.save_state(&mut w);
        let bytes = w.into_vec();

        let mut console = Mmio::new(Box::new(Console::default()));
        assert!(console.load_state(&mut Reader::new(&bytes)).is_err());
        // A queue size that is not a power of two.
        let mut bad = bytes.clone();
        let size_at = 4 + 4 + 8 + 4 + 4 + 4 + 4 + 4; // after the registers and the queue count
        bad[size_at] = 3;
        assert!(a.load_state(&mut Reader::new(&bad)).is_err());
        assert!(
            a.load_state(&mut Reader::new(&bytes[..bytes.len() - 1]))
                .is_err()
        );
        assert!(a.load_state(&mut Reader::new(&bytes)).is_ok());
    }

    #[test]
    fn a_descriptor_loop_needs_a_reset() {
        let mut mmio = Mmio::new(Box::new(Echo));
        let mut ram = Ram(vec![0; 0x8000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        put_desc(&mut ram, 0, 0x4000, 4, queue::F_NEXT, 1);
        put_desc(&mut ram, 1, 0x4000, 4, queue::F_NEXT, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_ne!(mmio.read(0x070, 4) as u32 & status::DEVICE_NEEDS_RESET, 0);
        mmio.write(0x070, 0, &mut ram);
        assert_eq!(mmio.read(0x070, 4), 0);
    }
}
