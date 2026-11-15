//! virtio-console (virtio 1.2, section 5.3): a byte stream to the guest.
//!
//! A single port, without the multiport extension: queue 0 carries bytes to
//! the guest, queue 1 bytes from it. rvpod uses it as the control channel
//! to the guest agent, which sees it as a `hvc` terminal. The host queues
//! bytes with [`Console::push_input`] and then kicks queue 0; bytes the
//! guest writes collect until [`Console::take_output`].
//!
//! Both directions are bounded. Once [`BUFFER_LIMIT`] bytes from the guest
//! are waiting for the host, the device stops taking transmit buffers, so a
//! guest writing without pause blocks instead of growing host memory; the
//! host kicks the transmit queue after draining it. Likewise at most
//! [`BUFFER_LIMIT`] bytes wait to go to the guest.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::any::Any;

use rvpod_state::{Reader, StateError, Writer};

use super::{BadQueue, Chain, VirtioDevice};

/// The queue that carries bytes to the guest.
pub const RECEIVE_QUEUE: usize = 0;
/// The queue that carries bytes from the guest.
pub const TRANSMIT_QUEUE: usize = 1;
/// The most bytes buffered in each direction.
pub const BUFFER_LIMIT: usize = 1 << 20;

/// A single-port virtio-console device.
#[derive(Debug, Default)]
pub struct Console {
    input: VecDeque<u8>,
    output: Vec<u8>,
    /// Offsets in `output` at which the guest was reset, so a new session's
    /// bytes begin. Ascending, without repeats, so never more than
    /// `output.len() + 1` of them, whatever the guest does. Not saved: a
    /// snapshot is taken with the host's reads up to date.
    session_starts: Vec<usize>,
}

impl Console {
    /// How many more bytes [`Console::push_input`] would take.
    #[must_use]
    pub fn input_room(&self) -> usize {
        BUFFER_LIMIT.saturating_sub(self.input.len())
    }

    /// Queues bytes for the guest, as many as fit under [`BUFFER_LIMIT`],
    /// and returns how many were taken. They are delivered when receive
    /// buffers are available: the host kicks [`RECEIVE_QUEUE`] after
    /// pushing, and the guest's own notifications deliver whatever is left.
    pub fn push_input(&mut self, bytes: &[u8]) -> usize {
        let n = bytes
            .len()
            .min(BUFFER_LIMIT.saturating_sub(self.input.len()));
        self.input.extend(&bytes[..n]);
        n
    }

    /// Takes everything the guest has written so far. The host should then
    /// kick [`TRANSMIT_QUEUE`], in case the guest was held back.
    pub fn take_output(&mut self) -> Vec<u8> {
        self.session_starts.clear();
        core::mem::take(&mut self.output)
    }

    /// As [`Console::take_output`], and with the offsets in the bytes at
    /// which the guest was reset (an offset of 0 means a reset since the last
    /// call, with nothing written in between). Each is where one session's
    /// stream ends and the next one's begins: a host reassembling frames must
    /// end its frame parser's session there, or the head of a frame the old
    /// session never finished swallows the new session's first bytes.
    pub fn take_session_output(&mut self) -> (Vec<u8>, Vec<usize>) {
        (
            core::mem::take(&mut self.output),
            core::mem::take(&mut self.session_starts),
        )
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

    /// A receive buffer is only used when there are bytes to put in it, and
    /// a transmit buffer only while the host is keeping up; otherwise the
    /// guest's buffers stay queued for later.
    fn ready(&self, queue: usize) -> bool {
        if queue == RECEIVE_QUEUE {
            !self.input.is_empty()
        } else {
            self.output.len() < BUFFER_LIMIT
        }
    }

    fn process(&mut self, queue: usize, chain: &mut Chain<'_>) -> Result<u32, BadQueue> {
        if queue == RECEIVE_QUEUE {
            let room = usize::try_from(chain.writable_len()).unwrap_or(usize::MAX);
            let n = room.min(self.input.len());
            let bytes: Vec<u8> = self.input.drain(..n).collect();
            chain.write_all(&bytes)
        } else {
            self.output.extend_from_slice(&chain.read_all()?);
            Ok(0)
        }
    }

    /// A reset starts a new session, so what the host had queued for the old
    /// one is dropped: a command meant for a guest that has gone is not
    /// for its successor. What the guest had already sent is *kept*. It is
    /// the guest's, complete and delivered, and the host has not read it yet;
    /// the kernel resets its virtio devices as it powers off, so dropping it
    /// lost the agent's `ShuttingDown` reply whenever the host did not happen
    /// to read between the reply and the power-off (traced: 13 bytes dropped).
    /// A host that reboots the guest gets the old session's bytes first, with
    /// the point where the new session begins ([`Console::take_session_output`]).
    /// Output stays bounded: it is the same buffer, held to [`BUFFER_LIMIT`]
    /// by `ready`, and a reset adds only a boundary, not bytes.
    fn reset(&mut self) {
        self.input.clear();
        if self.session_starts.last() != Some(&self.output.len()) {
            self.session_starts.push(self.output.len());
        }
    }

    fn save_state(&self, w: &mut Writer) {
        let input: Vec<u8> = self.input.iter().copied().collect();
        w.bytes(&input);
        w.bytes(&self.output);
    }

    fn load_state(&mut self, r: &mut Reader<'_>) -> Result<(), StateError> {
        let input: VecDeque<u8> = r.bytes()?.iter().copied().collect();
        let output = r.bytes()?.to_vec();
        r.finish()?;
        if input.len() > BUFFER_LIMIT || output.len() > BUFFER_LIMIT {
            return Err(StateError::Invalid("a console buffer over its limit"));
        }
        self.input = input;
        self.output = output;
        Ok(())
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

    /// The room a host checks before it sends a whole frame: it is what
    /// `push_input` would take, and runs out exactly when the buffer does.
    #[test]
    fn input_room_is_what_push_input_would_take() {
        let mut console = Console::default();
        assert_eq!(console.input_room(), BUFFER_LIMIT);
        assert_eq!(console.push_input(&[0; 1000]), 1000);
        assert_eq!(console.input_room(), BUFFER_LIMIT - 1000);
        assert_eq!(
            console.push_input(&vec![0; BUFFER_LIMIT]),
            BUFFER_LIMIT - 1000
        );
        assert_eq!(console.input_room(), 0);
    }

    fn console(mmio: &mut Mmio) -> &mut Console {
        mmio.device_mut()
            .as_any_mut()
            .downcast_mut::<Console>()
            .unwrap()
    }

    /// Sets up queue 1 at its own rings, after `bring_up` set up queue 0.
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

    /// Offers `len` bytes at `addr` on the transmit queue as entry `n`.
    fn transmit(ram: &mut Ram, (desc, avail, _): (u64, u64, u64), n: u16, addr: u64, len: u32) {
        let d = (desc + 16 * u64::from(n)) as usize;
        ram.0[d..d + 8].copy_from_slice(&addr.to_le_bytes());
        ram.0[d + 8..d + 12].copy_from_slice(&len.to_le_bytes());
        ram.0[d + 12..d + 14].copy_from_slice(&0u16.to_le_bytes());
        let a = avail as usize;
        let slot = a + 4 + 2 * usize::from(n % QSIZE);
        ram.0[slot..slot + 2].copy_from_slice(&n.to_le_bytes());
        ram.0[a + 2..a + 4].copy_from_slice(&(n + 1).to_le_bytes());
    }

    #[test]
    fn state_round_trips_and_an_overfull_buffer_is_refused() {
        let mut a = Console::default();
        a.push_input(b"to the guest");
        a.output.extend_from_slice(b"from the guest");
        let mut w = Writer::new();
        a.save_state(&mut w);
        let mut b = Console::default();
        b.load_state(&mut Reader::new(w.as_bytes())).unwrap();
        assert_eq!(b.input, a.input);
        assert_eq!(b.take_output(), b"from the guest");

        let mut huge = Writer::new();
        huge.bytes(&vec![0; BUFFER_LIMIT + 1]);
        huge.bytes(b"");
        assert!(b.load_state(&mut Reader::new(huge.as_bytes())).is_err());
        assert_eq!(b.input, a.input, "a refused state changes nothing");
    }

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
        assert_eq!(console(&mut mmio).push_input(b"hello"), 5);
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
        let rings = transmit_queue(&mut mmio, &mut ram);
        ram.0[0x9000..0x9003].copy_from_slice(b"out");
        transmit(&mut ram, rings, 0, 0x9000, 3);
        mmio.write(0x050, 1, &mut ram);
        assert_eq!(console(&mut mmio).take_output(), b"out");
        assert!(console(&mut mmio).take_output().is_empty());
    }

    #[test]
    fn a_guest_that_outpaces_the_host_is_held_back() {
        let mut mmio = Mmio::new(Box::new(Console::default()));
        let mut ram = Ram(vec![0; 0x10000]);
        bring_up(&mut mmio, &mut ram, F_VERSION_1);
        let rings = transmit_queue(&mut mmio, &mut ram);
        // Fill the host's side to the limit.
        console(&mut mmio).output = vec![0; BUFFER_LIMIT];
        transmit(&mut ram, rings, 0, 0x9000, 4);
        mmio.write(0x050, 1, &mut ram);
        let used_idx = |ram: &Ram| {
            u16::from_le_bytes([ram.0[rings.2 as usize + 2], ram.0[rings.2 as usize + 3]])
        };
        assert_eq!(used_idx(&ram), 0, "the buffer waits while the host is full");
        // The host drains, kicks, and the buffer goes through.
        assert_eq!(console(&mut mmio).take_output().len(), BUFFER_LIMIT);
        mmio.kick(TRANSMIT_QUEUE, &mut ram);
        assert_eq!(used_idx(&ram), 1);
        assert_eq!(console(&mut mmio).take_output().len(), 4);
    }

    #[test]
    fn a_reset_does_not_lift_the_limit_on_what_the_guest_may_leave_unread() {
        let mut c = Console {
            output: vec![0; BUFFER_LIMIT],
            ..Console::default()
        };
        assert!(!c.ready(TRANSMIT_QUEUE));
        // Resets, however many, keep the bytes (the host has not read them)
        // and add boundaries only, never bytes: still held back.
        for _ in 0..1000 {
            c.reset();
        }
        assert!(!c.ready(TRANSMIT_QUEUE), "the guest is still held back");
        assert_eq!(c.output.len(), BUFFER_LIMIT);
        let (bytes, starts) = c.take_session_output();
        assert_eq!((bytes.len(), starts), (BUFFER_LIMIT, vec![BUFFER_LIMIT]));
        assert!(c.ready(TRANSMIT_QUEUE));
    }

    #[test]
    fn the_host_is_told_where_a_session_ends() {
        let mut c = Console::default();
        c.output.extend_from_slice(b"torn fra");
        c.reset();
        c.reset(); // twice at one place: one boundary
        c.output.extend_from_slice(b"ready");
        let (bytes, starts) = c.take_session_output();
        assert_eq!((bytes.as_slice(), starts), (&b"torn fraready"[..], vec![8]));
        // A reset after the host has read everything is a boundary at 0.
        c.reset();
        assert_eq!(c.take_session_output(), (vec![], vec![0]));
        assert_eq!(c.take_session_output(), (vec![], vec![]));
    }

    #[test]
    fn input_is_bounded_and_a_reset_clears_what_was_queued_for_the_guest_only() {
        let mut c = Console::default();
        assert_eq!(c.push_input(&vec![1; BUFFER_LIMIT + 10]), BUFFER_LIMIT);
        assert_eq!(c.push_input(b"more"), 0);
        c.output.extend_from_slice(b"old");
        c.reset();
        assert!(c.input.is_empty());
        assert_eq!(
            c.take_output(),
            b"old",
            "the guest's last words survive its reset"
        );
        assert_eq!(c.push_input(b"new"), 3);
    }
}
