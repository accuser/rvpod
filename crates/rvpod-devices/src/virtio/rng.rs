//! virtio-rng (virtio 1.2, section 5.4): an entropy source.
//!
//! The guest's `hw_random` driver offers writable buffers and the device
//! fills them from an [`Entropy`] source the host supplies: the operating
//! system natively, `crypto.getRandomValues` in the browser. The kernel
//! then has entropy early in boot instead of waiting for jitter.

use alloc::boxed::Box;
use alloc::vec;

use super::{BadQueue, Chain, VirtioDevice};

/// A source of random bytes.
pub trait Entropy {
    /// Fills `buf` with random bytes, returning `false` (and the device
    /// hands out nothing) if the source failed: predictable bytes must
    /// never pass for entropy.
    fn fill(&mut self, buf: &mut [u8]) -> bool;
}

/// A virtio-rng device.
pub struct Rng {
    source: Box<dyn Entropy + Send>,
}

impl core::fmt::Debug for Rng {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rng").finish_non_exhaustive()
    }
}

impl Rng {
    #[must_use]
    pub fn new(source: Box<dyn Entropy + Send>) -> Self {
        Self { source }
    }
}

/// The most bytes handed out per request, so one greedy buffer cannot
/// stall the hart.
const MAX_REQUEST: usize = 4096;

impl VirtioDevice for Rng {
    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }

    fn device_id(&self) -> u32 {
        4
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> usize {
        1
    }

    fn read_config(&self, _offset: u64, _len: usize) -> u64 {
        0 // no configuration space
    }

    fn process(&mut self, _queue: usize, chain: &mut Chain<'_>) -> Result<u32, BadQueue> {
        let len = chain.writable_len().min(MAX_REQUEST as u64) as usize;
        let mut bytes = vec![0u8; len];
        if !self.source.fill(&mut bytes) {
            return Ok(0); // the driver sees no data and asks again later
        }
        chain.write_all(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::super::queue::F_WRITE;
    use super::super::tests::{Ram, bring_up, offer, put_desc, used};
    use super::super::{F_VERSION_1, Mmio};
    use super::*;

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) -> bool {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
            true
        }
    }

    #[test]
    fn fills_the_offered_buffer() {
        let mut mmio = Mmio::new(Box::new(Rng::new(Box::new(Counter(0)))));
        let mut ram = Ram(vec![0; 0x8000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        assert_eq!(mmio.read(0x008, 4), 4);
        put_desc(&mut ram, 0, 0x4000, 8, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(&ram.0[0x4000..0x4008], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(used(&ram, 0), (1, 0, 8));
        assert!(mmio.interrupt());
    }
}
