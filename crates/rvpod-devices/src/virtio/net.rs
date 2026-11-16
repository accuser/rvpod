//! virtio-net (virtio 1.2, section 5.1): an Ethernet interface for the guest.
//!
//! The device is a pair of queues of Ethernet frames between the guest and
//! the host's network stack (`rvpod-net`). Queue 0 carries frames to the
//! guest, queue 1 frames from it. The host takes what the guest sent with
//! [`Net::take_transmitted`] and queues frames for the guest with
//! [`Net::push_received`], then kicks queue 0, as the console does for its
//! bytes.
//!
//! What is offered is the least that works: a MAC address (`VIRTIO_NET_F_MAC`)
//! and nothing else. There are no checksum or segmentation offloads, so every
//! frame is complete and every buffer holds one frame behind a 12-byte
//! `virtio_net_hdr` (the 1.x layout, with `num_buffers`), which is all zeroes
//! going to the guest and ignored coming from it. There is no mergeable
//! buffer feature either, so the guest posts buffers big enough for a whole
//! frame, and a larger frame is dropped.
//!
//! Both directions are bounded ([`QUEUE_LIMIT`] frames), so a guest that
//! sends faster than the host takes is held back (its buffers stay queued)
//! and a host that sends faster than the guest takes is told to stop
//! ([`Net::push_received`] says no). Frames are lost like on a real network
//! when the host drops them; a frame in transit is *not* part of a snapshot
//! (see [`Net::save_state`]).

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::any::Any;

use rvpod_state::{Reader, StateError, Writer};

use super::{BadQueue, Chain, VirtioDevice};

/// The queue that carries frames to the guest.
pub const RECEIVE_QUEUE: usize = 0;
/// The queue that carries frames from the guest.
pub const TRANSMIT_QUEUE: usize = 1;
/// The most frames held in each direction.
pub const QUEUE_LIMIT: usize = 256;
/// The size of the `virtio_net_hdr` before every frame.
pub const HEADER_LEN: usize = 12;
/// The largest frame accepted either way: an Ethernet header and a 1500-byte
/// payload, with room for a VLAN tag.
pub const MAX_FRAME: usize = 1518;

/// `VIRTIO_NET_F_MAC`: the device has a MAC address, in its configuration.
const F_MAC: u64 = 1 << 5;

/// A virtio-net device.
#[derive(Debug)]
pub struct Net {
    mac: [u8; 6],
    to_guest: VecDeque<Vec<u8>>,
    from_guest: VecDeque<Vec<u8>>,
}

impl Net {
    /// A device whose interface has the hardware address `mac`.
    #[must_use]
    pub const fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            to_guest: VecDeque::new(),
            from_guest: VecDeque::new(),
        }
    }

    /// The interface's hardware address.
    #[must_use]
    pub const fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Queues a frame for the guest and returns `true`; `false` if the queue
    /// is full or the frame is empty or longer than [`MAX_FRAME`], when
    /// nothing is queued. The host kicks [`RECEIVE_QUEUE`] after pushing.
    pub fn push_received(&mut self, frame: Vec<u8>) -> bool {
        if frame.is_empty() || frame.len() > MAX_FRAME || self.to_guest.len() >= QUEUE_LIMIT {
            return false;
        }
        self.to_guest.push_back(frame);
        true
    }

    /// How many more frames [`Net::push_received`] would take.
    #[must_use]
    pub fn receive_room(&self) -> usize {
        QUEUE_LIMIT - self.to_guest.len()
    }

    /// Takes the frames the guest has sent since the last call. The host
    /// then kicks [`TRANSMIT_QUEUE`], in case the guest was held back.
    pub fn take_transmitted(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.from_guest).into()
    }
}

impl VirtioDevice for Net {
    fn device_id(&self) -> u32 {
        1
    }

    fn features(&self) -> u64 {
        F_MAC
    }

    fn queues(&self) -> usize {
        2
    }

    /// The configuration space is the six bytes of the MAC address.
    fn read_config(&self, offset: u64, len: usize) -> u64 {
        let mut value = 0u64;
        for i in 0..len {
            let byte = usize::try_from(offset)
                .ok()
                .and_then(|o| self.mac.get(o.checked_add(i)?))
                .copied()
                .unwrap_or(0);
            value |= u64::from(byte) << (8 * i);
        }
        value
    }

    /// A receive buffer is used only when there is a frame for it, and a
    /// transmit buffer only while the host keeps up.
    fn ready(&self, queue: usize) -> bool {
        if queue == RECEIVE_QUEUE {
            !self.to_guest.is_empty()
        } else {
            self.from_guest.len() < QUEUE_LIMIT
        }
    }

    fn process(&mut self, queue: usize, chain: &mut Chain<'_>) -> Result<u32, BadQueue> {
        if queue == RECEIVE_QUEUE {
            let room = usize::try_from(chain.writable_len()).unwrap_or(usize::MAX);
            let Some(frame) = self.to_guest.pop_front() else {
                return Ok(0);
            };
            if HEADER_LEN + frame.len() > room {
                // The guest's buffer cannot hold the frame (it is meant to
                // be able to): drop the frame, return the buffer empty.
                return Ok(0);
            }
            let mut packet = Vec::with_capacity(HEADER_LEN + frame.len());
            packet.extend_from_slice(&[0; HEADER_LEN]);
            // `num_buffers` is 1: a frame is never spread over several buffers.
            packet[10] = 1;
            packet.extend_from_slice(&frame);
            chain.write_all(&packet)
        } else {
            let packet = chain.read_all()?;
            if let Some(frame) = packet.get(HEADER_LEN..)
                && !frame.is_empty()
                && frame.len() <= MAX_FRAME
            {
                self.from_guest.push_back(frame.to_vec());
            }
            Ok(0)
        }
    }

    /// A reset drops what was waiting for the guest, which is not for its
    /// next session. Frames it sent stay for the host to take.
    fn reset(&mut self) {
        self.to_guest.clear();
    }

    /// Nothing but the transport's state is saved: a frame in transit is lost
    /// across a snapshot, as it would be if the cable were pulled, and TCP in
    /// the guest recovers from that. The host's side (its network stack and
    /// the connections it holds) is not the device's state either: the host
    /// attaches a new one on a restore.
    fn save_state(&self, _w: &mut Writer) {}

    /// A restored device starts with nothing in transit.
    fn load_state(&mut self, r: &mut Reader<'_>) -> Result<(), StateError> {
        r.finish()?;
        self.to_guest.clear();
        self.from_guest.clear();
        Ok(())
    }

    /// The MAC address identifies the device, so a snapshot is restored only
    /// where the interface is the one it was taken with.
    fn layout(&self, w: &mut Writer) {
        w.bytes(&self.mac);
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

    const MAC: [u8; 6] = [2, 0x72, 0x76, 0x70, 0x6f, 2];

    fn net(mmio: &mut Mmio) -> &mut Net {
        mmio.device_mut()
            .as_any_mut()
            .downcast_mut::<Net>()
            .unwrap()
    }

    fn up() -> (Mmio, Ram) {
        let mut mmio = Mmio::new(Box::new(Net::new(MAC)));
        let mut ram = Ram(vec![0; 0x10000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1 | F_MAC);
        (mmio, ram)
    }

    /// Sets up queue 1 at its own rings.
    fn transmit_queue(mmio: &mut Mmio, ram: &mut Ram) -> (u64, u64, u64) {
        let (desc, avail, usedr) = (DESC + 0x4000, AVAIL + 0x4000, USED + 0x4000);
        mmio.write(0x030, 1, ram);
        mmio.write(0x038, u32::from(QSIZE), ram);
        mmio.write(0x080, desc as u32, ram);
        mmio.write(0x090, avail as u32, ram);
        mmio.write(0x0a0, usedr as u32, ram);
        mmio.write(0x044, 1, ram);
        (desc, avail, usedr)
    }

    #[test]
    fn identifies_itself_and_offers_a_mac() {
        let mut mmio = Mmio::new(Box::new(Net::new(MAC)));
        assert_eq!(mmio.read(0x008, 4), 1);
        assert_eq!(mmio.read(0x010, 4), 1 << 5);
        // The configuration space is the MAC, readable at any width.
        assert_eq!(mmio.read(0x100, 1), 2);
        assert_eq!(mmio.read(0x100, 4), 0x7076_7202);
        assert_eq!(mmio.read(0x104, 2), 0x0200 | 0x6f);
        assert_eq!(mmio.read(0x106, 2), 0, "nothing past the MAC");
        assert_eq!(mmio.read(0x1000, 4), 0);
    }

    #[test]
    fn a_driver_that_takes_what_is_not_offered_is_refused() {
        let mut mmio = Mmio::new(Box::new(Net::new(MAC)));
        let mut ram = Ram(vec![0; 0x1000]);
        mmio.write(0x024, 0, &mut ram);
        mmio.write(0x020, 1 << 1, &mut ram); // VIRTIO_NET_F_CSUM
        mmio.write(0x024, 1, &mut ram);
        mmio.write(0x020, 1, &mut ram);
        mmio.write(0x070, super::super::status::FEATURES_OK, &mut ram);
        assert_eq!(mmio.read(0x070, 4) & 8, 0);
    }

    #[test]
    fn received_frames_wait_for_buffers_and_carry_a_header() {
        let (mut mmio, mut ram) = up();
        // The guest offers a buffer before there is a frame: not used.
        put_desc(&mut ram, 0, 0x8000, 2048, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(used(&ram, 0).0, 0);
        assert!(net(&mut mmio).push_received(b"frame!".to_vec()));
        mmio.kick(RECEIVE_QUEUE, &mut ram);
        assert_eq!(used(&ram, 0), (1, 0, 18));
        assert_eq!(&ram.0[0x8000..0x800a], &[0; 10]);
        assert_eq!(&ram.0[0x800a..0x800c], &[1, 0], "num_buffers");
        assert_eq!(&ram.0[0x800c..0x8012], b"frame!");
        assert!(mmio.interrupt());
    }

    #[test]
    fn a_frame_that_does_not_fit_the_buffer_is_dropped() {
        let (mut mmio, mut ram) = up();
        put_desc(&mut ram, 0, 0x8000, 16, F_WRITE, 0);
        offer(&mut ram, 0);
        net(&mut mmio).push_received(vec![7; 100]);
        mmio.kick(RECEIVE_QUEUE, &mut ram);
        assert_eq!(used(&ram, 0), (1, 0, 0), "the buffer comes back empty");
        assert_eq!(net(&mut mmio).receive_room(), QUEUE_LIMIT);
    }

    #[test]
    fn a_buffer_in_two_parts_takes_a_frame() {
        let (mut mmio, mut ram) = up();
        put_desc(&mut ram, 0, 0x8000, 12, F_WRITE | 1, 1);
        put_desc(&mut ram, 1, 0x9000, 64, F_WRITE, 0);
        offer(&mut ram, 0);
        net(&mut mmio).push_received(b"abcdef".to_vec());
        mmio.kick(RECEIVE_QUEUE, &mut ram);
        assert_eq!(used(&ram, 0), (1, 0, 18));
        assert_eq!(&ram.0[0x9000..0x9006], b"abcdef");
    }

    #[test]
    fn transmitted_frames_lose_their_header_and_collect_for_the_host() {
        let (mut mmio, mut ram) = up();
        let (desc, avail, _) = transmit_queue(&mut mmio, &mut ram);
        ram.0[0x9000 + 12..0x9000 + 15].copy_from_slice(b"hey");
        let d = desc as usize;
        ram.0[d..d + 8].copy_from_slice(&0x9000u64.to_le_bytes());
        ram.0[d + 8..d + 12].copy_from_slice(&15u32.to_le_bytes());
        let a = avail as usize;
        ram.0[a + 4..a + 6].copy_from_slice(&0u16.to_le_bytes());
        ram.0[a + 2..a + 4].copy_from_slice(&1u16.to_le_bytes());
        mmio.write(0x050, 1, &mut ram);
        assert_eq!(net(&mut mmio).take_transmitted(), vec![b"hey".to_vec()]);
        assert!(net(&mut mmio).take_transmitted().is_empty());
    }

    #[test]
    fn the_host_is_told_when_the_guest_is_not_taking_frames() {
        let mut n = Net::new(MAC);
        for _ in 0..QUEUE_LIMIT {
            assert!(n.push_received(vec![1; 60]));
        }
        assert!(!n.push_received(vec![1; 60]));
        assert!(!Net::new(MAC).push_received(vec![]), "an empty frame");
        assert!(
            !Net::new(MAC).push_received(vec![0; MAX_FRAME + 1]),
            "a frame too long"
        );
        // And the guest is held back while the host is not taking its frames.
        let mut n = Net::new(MAC);
        n.from_guest = vec![vec![0; 60]; QUEUE_LIMIT].into();
        assert!(!n.ready(TRANSMIT_QUEUE));
        n.take_transmitted();
        assert!(n.ready(TRANSMIT_QUEUE));
    }

    #[test]
    fn a_reset_drops_what_was_for_the_guest_and_a_restore_starts_empty() {
        let mut n = Net::new(MAC);
        n.push_received(vec![1; 60]);
        n.from_guest.push_back(vec![2; 60]);
        n.reset();
        assert!(n.to_guest.is_empty());
        assert_eq!(n.take_transmitted().len(), 1, "what the guest sent stays");
        n.push_received(vec![1; 60]);
        n.load_state(&mut Reader::new(&[])).unwrap();
        assert!(n.to_guest.is_empty());
        assert!(n.load_state(&mut Reader::new(&[1])).is_err());
        let mut w = Writer::new();
        n.layout(&mut w);
        let mut other = Writer::new();
        Net::new([2, 0, 0, 0, 0, 9]).layout(&mut other);
        assert_ne!(w.as_bytes(), other.as_bytes());
    }
}
