//! The physical address space: RAM, the platform devices and the HTIF
//! `tohost` word used by bare-metal tests.

use alloc::vec::Vec;
use core::ops::Range;

use rvpod_core::{Bus, BusFault, Size};
use rvpod_devices::virtio::{self, GuestMemory, Mmio};
use rvpod_devices::{Clint, Plic, Uart16550, clint, plic, uart};

/// Where RAM starts (as on QEMU `virt`).
pub const RAM_BASE: u64 = 0x8000_0000;
pub const CLINT_BASE: u64 = 0x0200_0000;
pub const PLIC_BASE: u64 = 0x0c00_0000;
pub const UART_BASE: u64 = 0x1000_0000;
/// The UART's PLIC interrupt source.
pub const UART_IRQ: usize = 10;
/// The first of the virtio-mmio slots, each [`virtio::SIZE`] bytes apart.
pub const VIRTIO_BASE: u64 = 0x1000_1000;
/// How many virtio-mmio slots the board has.
pub const VIRTIO_SLOTS: usize = 8;
/// The PLIC interrupt source of virtio slot 0; slot n uses this plus n.
pub const VIRTIO_IRQ: usize = 1;

#[derive(Debug)]
pub(crate) struct SystemBus {
    pub ram: Vec<u8>,
    pub tohost: Option<u64>,
    pub host_request: Option<u64>,
    pub clint: Clint,
    pub plic: Plic,
    pub uart: Uart16550,
    /// The populated virtio-mmio slots, from slot 0 up.
    pub virtio: Vec<Mmio>,
    /// The platform timer, in ticks of the timebase.
    pub mtime: u64,
    /// A PLIC or UART register was touched, so the interrupt lines must be
    /// recomputed before the next step.
    pub irq_dirty: bool,
}

impl SystemBus {
    pub fn new(ram_size: usize) -> Self {
        Self {
            ram: alloc::vec![0; ram_size],
            tohost: None,
            host_request: None,
            clint: Clint::default(),
            plic: Plic::default(),
            uart: Uart16550::default(),
            virtio: Vec::new(),
            mtime: 0,
            irq_dirty: false,
        }
    }

    /// The RAM byte range for an access, if it lies wholly inside RAM.
    pub fn ram_range(&self, addr: u64, len: usize) -> Option<Range<usize>> {
        let start = usize::try_from(addr.checked_sub(RAM_BASE)?).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.ram.len()).then_some(start..end)
    }
}

/// RAM as virtio devices see it: guest physical addresses from [`RAM_BASE`].
struct Dma<'a>(&'a mut [u8]);

impl Dma<'_> {
    fn range(&self, addr: u64, len: usize) -> Option<Range<usize>> {
        let start = usize::try_from(addr.checked_sub(RAM_BASE)?).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.0.len()).then_some(start..end)
    }
}

impl GuestMemory for Dma<'_> {
    fn read(&mut self, addr: u64, buf: &mut [u8]) -> bool {
        match self.range(addr, buf.len()) {
            Some(range) => {
                buf.copy_from_slice(&self.0[range]);
                true
            }
            None => false,
        }
    }

    fn write(&mut self, addr: u64, data: &[u8]) -> bool {
        match self.range(addr, data.len()) {
            Some(range) => {
                self.0[range].copy_from_slice(data);
                true
            }
            None => false,
        }
    }
}

impl SystemBus {
    /// Processes `queue` of the device in virtio `slot` as if the guest had
    /// notified it, for work that starts on the host side.
    pub fn kick_virtio(&mut self, slot: usize, queue: usize) {
        self.virtio[slot].kick(queue, &mut Dma(&mut self.ram));
        self.irq_dirty = true;
    }
}

/// The populated virtio slot and offset `addr` falls in, if any.
fn virtio_slot(addr: u64, populated: usize) -> Option<(usize, u64)> {
    let offset = within(addr, VIRTIO_BASE, VIRTIO_SLOTS as u64 * virtio::SIZE)?;
    let slot = (offset / virtio::SIZE) as usize;
    (slot < populated).then_some((slot, offset % virtio::SIZE))
}

/// The offset of `addr` within `[base, base + size)`, if it falls there.
fn within(addr: u64, base: u64, size: u64) -> Option<u64> {
    addr.checked_sub(base).filter(|&offset| offset < size)
}

impl Bus for SystemBus {
    fn load(&mut self, addr: u64, size: Size) -> Result<u64, BusFault> {
        let len = size.bytes();
        if let Some(range) = self.ram_range(addr, len) {
            let mut buf = [0u8; 8];
            buf[..len].copy_from_slice(&self.ram[range]);
            return Ok(u64::from_le_bytes(buf));
        }
        if let Some(offset) = within(addr, CLINT_BASE, clint::SIZE) {
            return Ok(self.clint.read(offset, len, self.mtime));
        }
        if let Some(offset) = within(addr, PLIC_BASE, plic::SIZE) {
            // A read of the claim register changes state.
            self.irq_dirty = true;
            let word = u64::from(self.plic.read(offset & !3));
            return Ok(word >> (8 * (offset & 3)));
        }
        if let Some(offset) = within(addr, UART_BASE, uart::SIZE) {
            self.irq_dirty = true;
            return Ok(u64::from(self.uart.read(offset)));
        }
        if let Some((slot, offset)) = virtio_slot(addr, self.virtio.len()) {
            return Ok(self.virtio[slot].read(offset, len));
        }
        Err(BusFault { addr })
    }

    fn store(&mut self, addr: u64, size: Size, value: u64) -> Result<(), BusFault> {
        let len = size.bytes();
        if let Some(range) = self.ram_range(addr, len) {
            self.ram[range].copy_from_slice(&value.to_le_bytes()[..len]);
            if Some(addr) == self.tohost && value != 0 {
                self.host_request = Some(value);
            }
            return Ok(());
        }
        if let Some(offset) = within(addr, CLINT_BASE, clint::SIZE) {
            if let clint::Write::SetTime(time) = self.clint.write(offset, len, value, self.mtime) {
                self.mtime = time;
            }
            return Ok(());
        }
        if let Some(offset) = within(addr, PLIC_BASE, plic::SIZE) {
            self.irq_dirty = true;
            self.plic.write(offset & !3, value as u32);
            return Ok(());
        }
        if let Some(offset) = within(addr, UART_BASE, uart::SIZE) {
            self.irq_dirty = true;
            self.uart.write(offset, value as u8);
            return Ok(());
        }
        if let Some((slot, offset)) = virtio_slot(addr, self.virtio.len()) {
            // A queue notification reads and writes RAM, and may raise or
            // (on an interrupt acknowledgement) lower the device's line.
            self.irq_dirty = true;
            self.virtio[slot].write(offset, value as u32, &mut Dma(&mut self.ram));
            return Ok(());
        }
        Err(BusFault { addr })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tohost_requests() {
        let mut bus = SystemBus::new(64);
        bus.tohost = Some(RAM_BASE + 32);
        bus.store(RAM_BASE + 32, Size::Word, 1).unwrap();
        assert_eq!(bus.host_request.take(), Some(1));
        bus.store(RAM_BASE + 32, Size::Word, 0).unwrap();
        assert_eq!(bus.host_request, None);
    }

    #[test]
    fn unmapped_accesses_fault() {
        let mut bus = SystemBus::new(16);
        assert!(bus.load(RAM_BASE + 12, Size::Word).is_ok());
        assert_eq!(
            bus.load(RAM_BASE + 13, Size::Word),
            Err(BusFault {
                addr: RAM_BASE + 13
            })
        );
        assert_eq!(bus.load(0, Size::Byte), Err(BusFault { addr: 0 }));
    }

    #[test]
    fn devices_are_mapped() {
        let mut bus = SystemBus::new(16);
        bus.store(UART_BASE, Size::Byte, u64::from(b'A')).unwrap();
        assert_eq!(bus.uart.output, b"A");
        bus.mtime = 1234;
        assert_eq!(bus.load(CLINT_BASE + 0xbff8, Size::Double), Ok(1234));
        bus.store(CLINT_BASE + 0x4000, Size::Double, 99).unwrap();
        assert_eq!(bus.clint.mtimecmp, 99);
        assert!(bus.load(PLIC_BASE + 0x1000, Size::Word).is_ok());
    }
}
