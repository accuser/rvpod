//! virtio-console (virtio 1.2, section 5.3): a byte stream to the guest.
//!
//! A single port, without the multiport extension: queue 0 carries bytes to
//! the guest, queue 1 bytes from it. rvpod uses it as the control channel
//! to the guest agent, which sees it as a `hvc` terminal. The host queues
//! bytes with [`Console::push_input`] and then kicks queue 0; bytes the
//! guest writes collect until [`Console::take_output`].

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::any::Any;

use super::{Chain, VirtioDevice};

/// The queue that carries bytes to the guest.
pub const RECEIVE_QUEUE: usize = 0;
/// The queue that carries bytes from the guest.
pub const TRANSMIT_QUEUE: usize = 1;

/// A single-port virtio-console device.
#[derive(Debug, Default)]
pub struct Console {
    input: VecDeque<u8>,
    output: Vec<u8>,
}

impl Console {
    /// Queues bytes for the guest. They are delivered when receive buffers
    /// are available: the host kicks [`RECEIVE_QUEUE`] after pushing, and
    /// the guest's own notifications deliver whatever is left.
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.input.extend(bytes);
    }

    /// Takes everything the guest has written so far.
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.output)
    }
}

impl VirtioDevice for Console {
    fn device_id(&self) -> u32 {
        3
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> usize {
        2
    }

    fn read_config(&self, _offset: u64, _len: usize) -> u64 {
        0 // the fields are only valid with features this device does not offer
    }

    /// A receive buffer is only used when there are bytes to put in it;
    /// otherwise the guest's empty buffers stay queued for later.
    fn ready(&self, queue: usize) -> bool {
        queue != RECEIVE_QUEUE || !self.input.is_empty()
    }

    fn process(&mut self, queue: usize, chain: &mut Chain<'_>) -> u32 {
        if queue == RECEIVE_QUEUE {
            let n = chain.writable_len().min(self.input.len());
            let bytes: Vec<u8> = self.input.drain(..n).collect();
            chain.write_all(&bytes).unwrap_or(0)
        } else {
            if let Ok(bytes) = chain.read_all() {
                self.output.extend_from_slice(&bytes);
            }
            0
        }
    }

    fn reset(&mut self) {
        self.output.clear();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::vec;

    use super::super::queue::F_WRITE;
    use super::super::tests::{AVAIL, DESC, QSIZE, Ram, USED, bring_up, offer, put_desc, used};
    use super::super::{F_VERSION_1, Mmio};
    use super::*;

    #[test]
    fn receive_buffers_wait_for_input() {
        let mut mmio = Mmio::new(Box::new(Console::default()));
        let mut ram = Ram(vec![0; 0x10000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        assert_eq!(mmio.read(0x008, 4), 3);

        // The guest offers a receive buffer before there is anything to say.
        put_desc(&mut ram, 0, 0x8000, 16, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(
            used(&ram, 0).0,
            0,
            "an empty receive buffer must not be used"
        );
        assert!(!mmio.interrupt());

        // The host pushes input and kicks the queue.
        mmio.device_mut()
            .as_any_mut()
            .downcast_mut::<Console>()
            .unwrap()
            .push_input(b"hello");
        mmio.kick(RECEIVE_QUEUE, &mut ram);
        assert_eq!(&ram.0[0x8000..0x8005], b"hello");
        assert_eq!(used(&ram, 0), (1, 0, 5));
        assert!(mmio.interrupt());
    }

    #[test]
    fn transmitted_bytes_collect_for_the_host() {
        let mut mmio = Mmio::new(Box::new(Console::default()));
        let mut ram = Ram(vec![0; 0x10000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        // Queue 1 at its own rings.
        let (desc, avail, usedr) = (DESC + 0x4000, AVAIL + 0x4000, USED + 0x4000);
        mmio.write(0x030, 1, &mut ram);
        mmio.write(0x038, u32::from(QSIZE), &mut ram);
        mmio.write(0x080, desc as u32, &mut ram);
        mmio.write(0x090, avail as u32, &mut ram);
        mmio.write(0x0a0, usedr as u32, &mut ram);
        mmio.write(0x044, 1, &mut ram);
        ram.0[0x9000..0x9003].copy_from_slice(b"out");
        let d = desc as usize;
        ram.0[d..d + 8].copy_from_slice(&0x9000u64.to_le_bytes());
        ram.0[d + 8..d + 12].copy_from_slice(&3u32.to_le_bytes());
        let a = avail as usize;
        ram.0[a + 2..a + 4].copy_from_slice(&1u16.to_le_bytes());
        mmio.write(0x050, 1, &mut ram);
        let console = mmio
            .device_mut()
            .as_any_mut()
            .downcast_mut::<Console>()
            .unwrap();
        assert_eq!(console.take_output(), b"out");
        assert!(console.take_output().is_empty());
    }
}
