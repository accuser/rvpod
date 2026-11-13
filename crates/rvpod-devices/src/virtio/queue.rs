//! Split virtqueues (virtio 1.2, section 2.7).
//!
//! The driver puts buffers in a descriptor table, offers chains of them
//! through the available ring, and the device returns them through the used
//! ring. Indirect descriptors and event-index suppression are not offered,
//! so neither is handled here.

use alloc::vec::Vec;
use rvpod_state::{Reader, StateError, Writer};

use super::{GuestMemory, QUEUE_SIZE_MAX};

/// The descriptor continues in `next`.
pub const F_NEXT: u16 = 1;
/// The buffer is device-writable (otherwise device-readable).
pub const F_WRITE: u16 = 2;
/// The buffer holds an indirect descriptor table (not offered).
pub const F_INDIRECT: u16 = 4;
/// Available-ring flag: the driver does not want an interrupt.
const AVAIL_F_NO_INTERRUPT: u16 = 1;

/// The most bytes a device gathers from, or scatters into, one chain.
///
/// Descriptor lengths are the guest's to choose: 256 descriptors can claim
/// nearly a terabyte, and an allocation that size aborts the host rather
/// than failing. A longer chain is a [`BadQueue`]. Well-behaved drivers stay
/// under it: virtio-blk advertises `SEG_MAX` × `SIZE_MAX` below it.
pub const MAX_CHAIN_BYTES: u64 = 16 << 20;

/// One virtqueue's configuration and the device's progress through it.
#[derive(Clone, Copy, Debug)]
pub struct Queue {
    pub size: u16,
    pub ready: bool,
    /// Guest addresses of the descriptor table, available ring (the
    /// "driver area") and used ring (the "device area").
    pub desc: u64,
    pub driver: u64,
    pub device: u64,
    /// The next available-ring entry the device will take.
    next_avail: u16,
    /// The next used-ring index the device will fill.
    next_used: u16,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            size: QUEUE_SIZE_MAX,
            ready: false,
            desc: 0,
            driver: 0,
            device: 0,
            next_avail: 0,
            next_used: 0,
        }
    }
}

impl Queue {
    /// Writes the queue's configuration and the device's progress through it.
    pub fn save_state(&self, w: &mut Writer) {
        w.u16(self.size);
        w.bool(self.ready);
        w.u64(self.desc);
        w.u64(self.driver);
        w.u64(self.device);
        w.u16(self.next_avail);
        w.u16(self.next_used);
    }

    /// Reads what [`Queue::save_state`] wrote.
    ///
    /// # Errors
    /// [`StateError`] if the input is short, or the size is not a power of
    /// two within [`QUEUE_SIZE_MAX`].
    pub fn load_state(r: &mut Reader<'_>) -> Result<Self, StateError> {
        let queue = Self {
            size: r.u16()?,
            ready: r.bool()?,
            desc: r.u64()?,
            driver: r.u64()?,
            device: r.u64()?,
            next_avail: r.u16()?,
            next_used: r.u16()?,
        };
        if !queue.size.is_power_of_two() || queue.size > QUEUE_SIZE_MAX {
            return Err(StateError::Invalid("a queue size that is not allowed"));
        }
        Ok(queue)
    }
}

/// The driver's queue is malformed: a descriptor loop, a bad index, an
/// indirect table (not offered), a chain longer than [`MAX_CHAIN_BYTES`],
/// or a buffer outside guest memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadQueue;

/// What one round of queue processing did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Processed {
    /// Buffers were returned and the driver has not suppressed interrupts.
    pub interrupt: bool,
    /// Processing stopped at a malformed ring or chain.
    pub failed: bool,
}

/// A buffer within a chain.
#[derive(Clone, Copy, Debug)]
struct Buffer {
    addr: u64,
    len: u32,
    writable: bool,
}

/// A descriptor chain being processed: the driver's request, readable in
/// order, and room for the device's response.
pub struct Chain<'a> {
    memory: &'a mut dyn GuestMemory,
    buffers: Vec<Buffer>,
}

impl core::fmt::Debug for Chain<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Chain")
            .field("buffers", &self.buffers)
            .finish_non_exhaustive()
    }
}

impl Chain<'_> {
    /// The total length of the device-readable buffers. Cannot overflow: at
    /// most 256 buffers of at most 4 GiB each.
    #[must_use]
    pub fn readable_len(&self) -> u64 {
        self.buffers
            .iter()
            .filter(|b| !b.writable)
            .map(|b| u64::from(b.len))
            .sum()
    }

    /// The total length of the device-writable buffers.
    #[must_use]
    pub fn writable_len(&self) -> u64 {
        self.buffers
            .iter()
            .filter(|b| b.writable)
            .map(|b| u64::from(b.len))
            .sum()
    }

    /// Gathers the first `n` bytes of the device-readable buffers (fewer if
    /// there are fewer), so a device can look at a request's header without
    /// copying its data.
    ///
    /// # Errors
    /// If a buffer lies outside guest memory.
    pub fn read_prefix(&mut self, n: usize) -> Result<Vec<u8>, BadQueue> {
        let mut out = Vec::new();
        for b in self.buffers.iter().filter(|b| !b.writable) {
            let take = (b.len as usize).min(n - out.len());
            let at = out.len();
            out.resize(at + take, 0);
            if !self.memory.read(b.addr, &mut out[at..]) {
                return Err(BadQueue);
            }
            if out.len() == n {
                break;
            }
        }
        Ok(out)
    }

    /// Gathers every device-readable buffer, in order.
    ///
    /// # Errors
    /// If a buffer lies outside guest memory, or the buffers add up to more
    /// than [`MAX_CHAIN_BYTES`].
    pub fn read_all(&mut self) -> Result<Vec<u8>, BadQueue> {
        let len = self.readable_len();
        if len > MAX_CHAIN_BYTES {
            return Err(BadQueue);
        }
        let mut out = alloc::vec![0; len as usize];
        let mut at = 0;
        for b in self.buffers.iter().filter(|b| !b.writable) {
            let end = at + b.len as usize;
            if !self.memory.read(b.addr, &mut out[at..end]) {
                return Err(BadQueue);
            }
            at = end;
        }
        Ok(out)
    }

    /// Scatters `data` across the device-writable buffers, in order,
    /// returning how many bytes were written (all of `data`, or as much as
    /// fits).
    ///
    /// # Errors
    /// If a buffer lies outside guest memory.
    pub fn write_all(&mut self, data: &[u8]) -> Result<u32, BadQueue> {
        let mut rest = data;
        for b in self.buffers.iter().filter(|b| b.writable) {
            if rest.is_empty() {
                break;
            }
            let n = rest.len().min(b.len as usize);
            if !self.memory.write(b.addr, &rest[..n]) {
                return Err(BadQueue);
            }
            rest = &rest[n..];
        }
        Ok((data.len() - rest.len()) as u32)
    }
}

impl Queue {
    fn read_u16(memory: &mut dyn GuestMemory, addr: u64) -> Result<u16, BadQueue> {
        let mut b = [0; 2];
        if memory.read(addr, &mut b) {
            Ok(u16::from_le_bytes(b))
        } else {
            Err(BadQueue)
        }
    }

    fn write_bytes(memory: &mut dyn GuestMemory, addr: u64, data: &[u8]) -> Result<(), BadQueue> {
        if memory.write(addr, data) {
            Ok(())
        } else {
            Err(BadQueue)
        }
    }

    /// Follows the chain starting at descriptor `head`.
    fn chain(&self, memory: &mut dyn GuestMemory, head: u16) -> Result<Vec<Buffer>, BadQueue> {
        let mut buffers = Vec::new();
        let mut index = head;
        loop {
            // A chain longer than the table must loop.
            if index >= self.size || buffers.len() >= usize::from(self.size) {
                return Err(BadQueue);
            }
            let mut d = [0u8; 16];
            if !memory.read(self.desc + 16 * u64::from(index), &mut d) {
                return Err(BadQueue);
            }
            let addr = u64::from_le_bytes(d[0..8].try_into().unwrap_or_default());
            let len = u32::from_le_bytes(d[8..12].try_into().unwrap_or_default());
            let flags = u16::from_le_bytes([d[12], d[13]]);
            let next = u16::from_le_bytes([d[14], d[15]]);
            if flags & F_INDIRECT != 0 {
                return Err(BadQueue);
            }
            buffers.push(Buffer {
                addr,
                len,
                writable: flags & F_WRITE != 0,
            });
            if flags & F_NEXT == 0 {
                return Ok(buffers);
            }
            index = next;
        }
    }

    /// Processes newly available chains with `handle`, which returns how
    /// many bytes it wrote, `None` to leave this chain (and any after it)
    /// queued for later, or [`BadQueue`] for a request it cannot accept.
    /// Stops at the first malformed ring or chain, keeping the progress
    /// made before it.
    pub fn process(
        &mut self,
        memory: &mut dyn GuestMemory,
        mut handle: impl FnMut(&mut Chain<'_>) -> Result<Option<u32>, BadQueue>,
    ) -> Processed {
        let mut used = false;
        let failed = self.process_chains(memory, &mut handle, &mut used).is_err();
        let suppressed = Self::read_u16(memory, self.driver)
            .is_ok_and(|flags| flags & AVAIL_F_NO_INTERRUPT != 0);
        Processed {
            interrupt: used && !suppressed,
            failed,
        }
    }

    fn process_chains(
        &mut self,
        memory: &mut dyn GuestMemory,
        handle: &mut impl FnMut(&mut Chain<'_>) -> Result<Option<u32>, BadQueue>,
        used: &mut bool,
    ) -> Result<(), BadQueue> {
        let size = self.size;
        let avail_idx = Self::read_u16(memory, self.driver + 2)?;
        while self.next_avail != avail_idx {
            let slot = self.driver + 4 + 2 * u64::from(self.next_avail % size);
            let head = Self::read_u16(memory, slot)?;
            let buffers = self.chain(memory, head)?;
            let Some(written) = handle(&mut Chain {
                memory: &mut *memory,
                buffers,
            })?
            else {
                break;
            };
            // The request has been carried out: never take it again, even if
            // the used ring cannot be written, or a write could be repeated.
            self.next_avail = self.next_avail.wrapping_add(1);

            let entry = self.device + 4 + 8 * u64::from(self.next_used % size);
            let mut element = [0u8; 8];
            element[..4].copy_from_slice(&u32::from(head).to_le_bytes());
            element[4..].copy_from_slice(&written.to_le_bytes());
            Self::write_bytes(memory, entry, &element)?;
            self.next_used = self.next_used.wrapping_add(1);
            Self::write_bytes(memory, self.device + 2, &self.next_used.to_le_bytes())?;
            *used = true;
        }
        Ok(())
    }
}
