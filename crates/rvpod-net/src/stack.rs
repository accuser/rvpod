//! The network stack: smoltcp terminating the guest's TCP, DNS answered
//! locally, and each connection mirrored as a stream on a relay.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use rvpod_relay_protocol::{
    DecodeError, INITIAL_CREDIT, MAX_DATA, MAX_STREAMS, Message, Policy, VERSION,
};
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};

use crate::dns::{self, Names};
use crate::wire::{
    Admitted, FROM_GUEST_LIMIT, GATEWAY_IP, GATEWAY_MAC, GUEST_IP, GUEST_MAC, PREFIX, Wire, admit,
};

/// The size of each direction's buffer in a connection's socket. It equals the
/// credit a stream starts with, so what the relay may send always fits.
const WINDOW: usize = INITIAL_CREDIT as usize;
/// The most sockets (streams, and connections still closing) at once.
const MAX_SOCKETS: usize = 64;
/// How long a connection waits for the relay to open its far end, or a
/// listener for its SYN to arrive, before it is given up on.
const OPEN_TIMEOUT_MS: i64 = 30_000;
const LISTEN_TIMEOUT_MS: i64 = 5_000;

/// Whether there is a relay, and what it has said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayState {
    /// No relay: networking is off or the relay was lost. Lookups fail at once
    /// and connections are refused.
    Down,
    /// A transport to the relay is open, and the relay's `Hello` has not come.
    Waiting,
    /// The relay has said hello, and allows this many streams.
    Up { max_streams: u32 },
}

/// A relay that broke the protocol, or sent something this stack cannot use.
/// The stack has already dropped every stream and gone [`RelayState::Down`];
/// the host closes the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayError {
    Decode(DecodeError),
    /// A `Hello` for another protocol version.
    Version(u32),
    /// A message that this side of the protocol never receives, or that comes
    /// at the wrong time (before `Hello`, or a second `Hello`).
    Unexpected,
}

impl core::fmt::Display for RelayError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Decode(e) => e.fmt(f),
            Self::Version(v) => write!(f, "the relay speaks version {v} of the protocol"),
            Self::Unexpected => f.write_str("the relay sent a message out of turn"),
        }
    }
}

impl From<DecodeError> for RelayError {
    fn from(e: DecodeError) -> Self {
        Self::Decode(e)
    }
}

/// Counters, for a page that shows the network's activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Connections the relay opened.
    pub opened: u64,
    /// Connections the relay refused, or that failed before they opened.
    pub refused: u64,
    pub bytes_to_relay: u64,
    pub bytes_from_relay: u64,
    pub dns_queries: u64,
    /// Frames the stack would not look at (see `wire::admit`).
    pub dropped_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// A listener is waiting for the guest's SYN.
    Listening,
    /// The SYN came and the relay has been asked to open the far end; the
    /// SYN-ACK is held back until it says so.
    Opening,
    /// Data flows.
    Open,
}

pub(crate) struct Stream {
    pub(crate) handle: SocketHandle,
    key: (u16, u32, u16),
    name: String,
    port: u16,
    phase: Phase,
    started: Instant,
    /// How many bytes the relay will take from this stream.
    pub(crate) send_credit: u32,
    /// How many bytes the relay may still send us.
    granted: u32,
    /// What the relay sent that the socket could not yet take: the guest has
    /// not completed the handshake. At most one window.
    pending: Vec<u8>,
    sent_shutdown: bool,
    got_shutdown: bool,
    /// The guest's direction has been closed (after `pending` was written).
    closed_to_guest: bool,
}

/// The host's network stack for one guest.
pub struct NetStack {
    policy: Policy,
    names: Names,
    wire: Wire,
    iface: Interface,
    pub(crate) sockets: SocketSet<'static>,
    dns: SocketHandle,
    pub(crate) streams: BTreeMap<u32, Stream>,
    by_key: BTreeMap<(u16, u32, u16), u32>,
    /// Sockets of streams that are over but whose connection is closing.
    /// The flag says the socket was ended since the last poll: it is kept
    /// until its reset (if it owes one) has been sent.
    zombies: Vec<(SocketHandle, bool)>,
    next_stream: u32,
    relay: RelayState,
    to_relay: Vec<Vec<u8>>,
    now: Instant,
    stats: Stats,
}

impl core::fmt::Debug for NetStack {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NetStack")
            .field("relay", &self.relay)
            .field("streams", &self.streams.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl NetStack {
    /// A stack that allows what `policy` does. `seed` seeds the TCP initial
    /// sequence numbers and should differ from run to run; `now_ms` is the
    /// host's monotonic clock in milliseconds. The stack starts with no relay.
    #[must_use]
    pub fn new(policy: Policy, seed: u64, now_ms: u64) -> Self {
        let now = instant(now_ms);
        let mut wire = Wire::default();
        let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(GATEWAY_MAC)));
        config.random_seed = seed;
        let mut iface = Interface::new(config, &mut wire, now);
        iface.update_ip_addrs(|addrs| {
            // The only address is the gateway's own: the guest's network is
            // 10.0.2.0/24 with the gateway at .2.
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(GATEWAY_IP), PREFIX));
        });
        // The stack answers for any address (the synthetic ones are not its
        // own), but only to the frames `admit` lets through.
        iface.set_any_ip(true);

        let mut sockets = SocketSet::new(Vec::new());
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 4096]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        let _ = socket.bind(IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(GATEWAY_IP)),
            port: 53,
        });
        let dns = sockets.add(socket);

        // The stack learns the guest's hardware address from an ARP request,
        // and only from one. A guest restored from a snapshot has the stack's
        // address cached already and never asks, so its first connection would
        // wait a second for the SYN-ACK the stack could not yet address. So the
        // stack starts as if the guest had just asked who has the gateway.
        wire.from_guest.push_back(arp_request());

        let names = Names::new(&policy);
        Self {
            policy,
            names,
            wire,
            iface,
            sockets,
            dns,
            streams: BTreeMap::new(),
            by_key: BTreeMap::new(),
            zombies: Vec::new(),
            next_stream: 1,
            relay: RelayState::Down,
            to_relay: Vec::new(),
            now,
            stats: Stats::default(),
        }
    }

    /// What the relay is doing.
    #[must_use]
    pub const fn relay_state(&self) -> RelayState {
        self.relay
    }

    /// The counters.
    #[must_use]
    pub const fn stats(&self) -> Stats {
        self.stats
    }

    /// How many connections are open or opening.
    #[must_use]
    pub fn streams(&self) -> usize {
        self.streams.len()
    }

    // ---- the guest's side ----

    /// Takes a frame the guest sent. Nothing happens until [`NetStack::poll`].
    pub fn guest_frame(&mut self, frame: Vec<u8>) {
        match admit(&frame) {
            Admitted::Drop => {
                self.stats.dropped_frames += 1;
                return;
            }
            Admitted::Pass => {}
            Admitted::Syn {
                src_port,
                dst,
                dst_port,
            } => self.listen_for(src_port, dst, dst_port),
        }
        if self.wire.from_guest.len() < FROM_GUEST_LIMIT {
            self.wire.from_guest.push_back(frame);
        } else {
            self.stats.dropped_frames += 1;
        }
    }

    /// Takes the next frame for the guest, if there is one.
    pub fn next_guest_frame(&mut self) -> Option<Vec<u8>> {
        self.wire.to_guest.pop_front()
    }

    /// Whether a frame is waiting for the guest.
    #[must_use]
    pub fn has_guest_frames(&self) -> bool {
        !self.wire.to_guest.is_empty()
    }

    /// Puts a frame back at the head of the queue for the guest, for a host
    /// that took it and could not deliver it.
    pub fn return_guest_frame(&mut self, frame: Vec<u8>) {
        self.wire.to_guest.push_front(frame);
    }

    /// Makes a listener for a SYN, if the connection is one the guest may
    /// have: the relay is up with room, the address is one of a name the
    /// policy allows on this port, and it is not a retransmission of a SYN
    /// already being served. Otherwise nothing is listening, and the stack
    /// answers the SYN with a reset.
    fn listen_for(&mut self, src_port: u16, dst: smoltcp::wire::Ipv4Address, dst_port: u16) {
        let RelayState::Up { max_streams } = self.relay else {
            return;
        };
        let key = (src_port, u32::from(dst), dst_port);
        if self.by_key.contains_key(&key) {
            return;
        }
        if self.streams.len() >= max_streams.min(MAX_STREAMS) as usize
            || self.streams.len() + self.zombies.len() >= MAX_SOCKETS
        {
            self.stats.refused += 1;
            return;
        }
        let Some(name) = self.names.name(dst).map(String::from) else {
            return;
        };
        if !self.policy.allows(&name, dst_port) {
            return;
        }
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; WINDOW]),
            tcp::SocketBuffer::new(vec![0; WINDOW]),
        );
        // The guest's small writes (a TLS handshake) go out as they come.
        socket.set_nagle_enabled(false);
        socket.pause_synack(true);
        let listening = socket.listen(IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(dst)),
            port: dst_port,
        });
        if listening.is_err() {
            return;
        }
        let handle = self.sockets.add(socket);
        let id = self.next_stream;
        self.next_stream += 1;
        self.by_key.insert(key, id);
        self.streams.insert(
            id,
            Stream {
                handle,
                key,
                name,
                port: dst_port,
                phase: Phase::Listening,
                started: self.now,
                send_credit: 0,
                granted: INITIAL_CREDIT,
                pending: Vec::new(),
                sent_shutdown: false,
                got_shutdown: false,
                closed_to_guest: false,
            },
        );
    }

    // ---- the relay's side ----

    /// The transport to the relay is open; its `Hello` is awaited. Until it
    /// comes, lookups fail and connections are refused, as when there is no
    /// relay.
    pub fn relay_connecting(&mut self) {
        self.drop_streams();
        self.relay = RelayState::Waiting;
    }

    /// The transport to the relay is gone (or networking was turned off):
    /// every connection is reset.
    pub fn relay_closed(&mut self) {
        self.drop_streams();
        self.relay = RelayState::Down;
        self.to_relay.clear();
    }

    /// Takes the messages for the relay, each as the bytes of one transport
    /// message.
    pub fn take_relay_messages(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.to_relay)
    }

    fn send(&mut self, message: &Message) {
        self.to_relay.push(message.to_bytes());
    }

    /// Takes one message from the relay.
    ///
    /// # Errors
    /// [`RelayError`] if the relay broke the protocol. The stack has then
    /// reset every connection and gone [`RelayState::Down`], and the host
    /// should close the transport.
    pub fn relay_message(&mut self, bytes: &[u8]) -> Result<(), RelayError> {
        let result = Message::decode(bytes)
            .map_err(RelayError::from)
            .and_then(|message| self.handle(message));
        if result.is_err() {
            self.relay_closed();
        }
        result
    }

    fn handle(&mut self, message: Message) -> Result<(), RelayError> {
        match (&self.relay, message) {
            (
                RelayState::Waiting,
                Message::Hello {
                    version,
                    max_streams,
                },
            ) => {
                if version != VERSION {
                    return Err(RelayError::Version(version));
                }
                self.relay = RelayState::Up {
                    max_streams: max_streams.min(MAX_STREAMS),
                };
                Ok(())
            }
            (RelayState::Up { .. }, message) => self.stream_message(message),
            _ => Err(RelayError::Unexpected),
        }
    }

    fn stream_message(&mut self, message: Message) -> Result<(), RelayError> {
        match message {
            Message::Hello { .. } | Message::Open { .. } => return Err(RelayError::Unexpected),
            Message::Opened { stream } => {
                if let Some(s) = self.streams.get_mut(&stream)
                    && s.phase == Phase::Opening
                {
                    s.phase = Phase::Open;
                    s.send_credit = INITIAL_CREDIT;
                    self.stats.opened += 1;
                    // Let the SYN-ACK go: the far end is there.
                    self.sockets
                        .get_mut::<tcp::Socket>(s.handle)
                        .pause_synack(false);
                }
            }
            Message::Refused { stream, .. } => {
                if self
                    .streams
                    .get(&stream)
                    .is_some_and(|s| s.phase == Phase::Opening)
                {
                    self.stats.refused += 1;
                    // The guest's connect() fails with a reset.
                    self.end_stream(stream, false);
                }
            }
            Message::Data { stream, bytes } => {
                let Some(s) = self.streams.get_mut(&stream) else {
                    return Ok(());
                };
                let n = bytes.len() as u32;
                let socket = self.sockets.get_mut::<tcp::Socket>(s.handle);
                if s.phase != Phase::Open || n > s.granted || s.got_shutdown {
                    // More than it was allowed, or out of order: reset it.
                    self.end_stream(stream, true);
                    return Ok(());
                }
                s.granted -= n;
                self.stats.bytes_from_relay += u64::from(n);
                // The window equals the credit granted, so it fits, unless the
                // guest has yet to complete the handshake (it cannot be sent
                // to until it has): keep it until it can.
                let taken = if s.pending.is_empty() {
                    socket.send_slice(&bytes).unwrap_or(0)
                } else {
                    0
                };
                s.pending.extend_from_slice(&bytes[taken..]);
            }
            Message::Credit { stream, bytes } => {
                if let Some(s) = self.streams.get_mut(&stream) {
                    s.send_credit = s.send_credit.saturating_add(bytes);
                }
            }
            Message::Shutdown { stream } => {
                if let Some(s) = self.streams.get_mut(&stream)
                    && s.phase == Phase::Open
                {
                    // After what is queued: the guest reads to the end, then EOF
                    // (see `serve_open`, which closes once nothing is pending).
                    s.got_shutdown = true;
                }
            }
            Message::Reset { stream } => {
                if self.streams.contains_key(&stream) {
                    self.end_stream(stream, false);
                }
            }
        }
        Ok(())
    }

    /// Ends a stream and aborts the guest's connection (the guest sees a
    /// reset); tells the relay if `tell` is set.
    fn end_stream(&mut self, id: u32, tell: bool) {
        let Some(s) = self.streams.remove(&id) else {
            return;
        };
        self.by_key.remove(&s.key);
        self.sockets.get_mut::<tcp::Socket>(s.handle).abort();
        self.zombies.push((s.handle, true));
        if tell {
            self.send(&Message::Reset { stream: id });
        }
    }

    fn drop_streams(&mut self) {
        let ids: Vec<u32> = self.streams.keys().copied().collect();
        for id in ids {
            self.end_stream(id, false);
        }
    }

    // ---- running ----

    /// Runs the stack to the host's time `now_ms`: frames in and out, DNS,
    /// and each stream's data and state, until nothing more happens.
    pub fn poll(&mut self, now_ms: u64) {
        self.now = instant(now_ms);
        for _ in 0..16 {
            let moved =
                self.iface.poll(self.now, &mut self.wire, &mut self.sockets) != PollResult::None;
            let answered = self.serve_dns();
            let served = self.serve_streams();
            if !(moved || answered || served) {
                break;
            }
        }
    }

    /// How long until the stack next needs [`NetStack::poll`] with nothing
    /// else happening (a retransmission, say), in milliseconds.
    pub fn poll_delay(&mut self, now_ms: u64) -> Option<u64> {
        let now = instant(now_ms);
        let tcp = self
            .iface
            .poll_delay(now, &self.sockets)
            .map(|d| d.total_millis());
        // Streams waiting for the relay or for a SYN have deadlines of their own.
        let waiting = self
            .streams
            .values()
            .any(|s| s.phase != Phase::Open)
            .then_some(250);
        match (tcp, waiting) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn serve_dns(&mut self) -> bool {
        let socket = self.sockets.get_mut::<udp::Socket>(self.dns);
        let up = matches!(self.relay, RelayState::Up { .. });
        let mut replies = Vec::new();
        while let Ok((query, meta)) = socket.recv() {
            self.stats.dns_queries += 1;
            if let Some(reply) = dns::answer(query, &self.policy, &mut self.names, up) {
                replies.push((reply, meta));
            }
        }
        let any = !replies.is_empty();
        for (reply, meta) in replies {
            let _ = socket.send_slice(&reply, meta);
        }
        any
    }

    fn serve_streams(&mut self) -> bool {
        let mut worked = false;
        let ids: Vec<u32> = self.streams.keys().copied().collect();
        for id in ids {
            worked |= self.serve_stream(id);
        }
        // Closing connections are over when they reach Closed.
        // They are kept for one more poll after they are ended, so that the
        // reset an aborted connection owes the guest is sent first.
        let sockets = &mut self.sockets;
        self.zombies.retain_mut(|(handle, fresh)| {
            if sockets.get::<tcp::Socket>(*handle).state() != tcp::State::Closed {
                return true;
            }
            if *fresh {
                *fresh = false;
                worked = true;
                return true;
            }
            sockets.remove(*handle);
            false
        });
        worked
    }

    fn serve_stream(&mut self, id: u32) -> bool {
        let Some(stream) = self.streams.get(&id) else {
            return false;
        };
        let (handle, phase) = (stream.handle, stream.phase);
        let age = self.now - stream.started;
        let state = self.sockets.get::<tcp::Socket>(handle).state();
        match phase {
            Phase::Listening => match state {
                tcp::State::SynReceived => {
                    let (name, port) = (stream.name.clone(), stream.port);
                    if let Some(s) = self.streams.get_mut(&id) {
                        s.phase = Phase::Opening;
                        s.started = self.now;
                    }
                    self.send(&Message::Open {
                        stream: id,
                        port,
                        name,
                    });
                    true
                }
                tcp::State::Listen if age.total_millis() as i64 > LISTEN_TIMEOUT_MS => {
                    self.end_stream(id, false);
                    true
                }
                tcp::State::Listen | tcp::State::Closed => {
                    if state == tcp::State::Closed {
                        self.end_stream(id, false);
                    }
                    false
                }
                _ => false,
            },
            Phase::Opening => {
                if state == tcp::State::Closed || age.total_millis() as i64 > OPEN_TIMEOUT_MS {
                    self.stats.refused += 1;
                    self.end_stream(id, true);
                    return true;
                }
                false
            }
            Phase::Open => self.serve_open(id),
        }
    }

    fn serve_open(&mut self, id: u32) -> bool {
        let mut worked = false;
        let Some(stream) = self.streams.get_mut(&id) else {
            return false;
        };
        let socket = self.sockets.get_mut::<tcp::Socket>(stream.handle);

        // The handshake is not complete (the guest's ACK of our SYN-ACK is
        // due): there is nothing to read or write yet.
        if socket.state() == tcp::State::SynReceived {
            return false;
        }

        // The connection is gone: reset by the guest, or finished.
        if socket.state() == tcp::State::Closed {
            let finished = stream.sent_shutdown && stream.got_shutdown;
            self.end_stream(id, !finished);
            return true;
        }

        // What the relay sent while the handshake was incomplete, and then its
        // end of the stream.
        if !stream.pending.is_empty() && socket.may_send() {
            let n = socket.send_slice(&stream.pending).unwrap_or(0);
            stream.pending.drain(..n);
            worked |= n > 0;
        }
        if stream.got_shutdown && stream.pending.is_empty() && !stream.closed_to_guest {
            stream.closed_to_guest = true;
            socket.close();
            worked = true;
        }

        // What the guest wrote, to the relay, as far as it has credit.
        let mut outgoing = Vec::new();
        while stream.send_credit > 0 && socket.can_recv() {
            let n = (stream.send_credit as usize).min(MAX_DATA);
            let mut chunk = Vec::new();
            let _ = socket.recv(|buf| {
                let k = buf.len().min(n);
                chunk.extend_from_slice(&buf[..k]);
                (k, ())
            });
            if chunk.is_empty() {
                break;
            }
            stream.send_credit -= chunk.len() as u32;
            self.stats.bytes_to_relay += chunk.len() as u64;
            outgoing.push(Message::Data {
                stream: id,
                bytes: chunk,
            });
        }
        // The guest's FIN, once it has been read to the end.
        if !stream.sent_shutdown && !socket.may_recv() && socket.recv_queue() == 0 {
            stream.sent_shutdown = true;
            outgoing.push(Message::Shutdown { stream: id });
        }
        // Room in the guest's direction, as credit for the relay.
        if !stream.got_shutdown {
            let capacity = socket.send_capacity();
            let used = socket.send_queue() + stream.pending.len() + stream.granted as usize;
            let room = capacity.saturating_sub(used);
            if room >= capacity / 4 {
                stream.granted += room as u32;
                outgoing.push(Message::Credit {
                    stream: id,
                    bytes: room as u32,
                });
            }
        }
        let over = stream.sent_shutdown && stream.got_shutdown;
        worked |= !outgoing.is_empty();
        for message in &outgoing {
            self.send(message);
        }
        if over {
            // Both directions are done; the connection finishes closing by
            // itself and its socket is removed when it has.
            if let Some(s) = self.streams.remove(&id) {
                self.by_key.remove(&s.key);
                self.zombies.push((s.handle, true));
            }
            worked = true;
        }
        worked
    }
}

/// The ARP request a guest at its address and hardware address would send for
/// the gateway's.
fn arp_request() -> Vec<u8> {
    let mut frame = Vec::with_capacity(42);
    frame.extend_from_slice(&[0xff; 6]);
    frame.extend_from_slice(&GUEST_MAC);
    frame.extend_from_slice(&[0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 1]);
    frame.extend_from_slice(&GUEST_MAC);
    frame.extend_from_slice(&GUEST_IP.octets());
    frame.extend_from_slice(&[0; 6]);
    frame.extend_from_slice(&GATEWAY_IP.octets());
    frame
}

fn instant(ms: u64) -> Instant {
    Instant::from_millis(i64::try_from(ms).unwrap_or(i64::MAX))
}
