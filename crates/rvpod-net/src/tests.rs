//! The stack against a guest that is itself a smoltcp interface, and a relay
//! that is a few lines of Rust: the whole path without a kernel.

use std::collections::BTreeMap;

use rvpod_relay_protocol::{INITIAL_CREDIT, MAX_DATA, Message, Policy, Refusal, VERSION};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};

use crate::dns::tests::query;
use crate::wire::Wire;
use crate::{GATEWAY_IP, GUEST_IP, GUEST_MAC, NetStack, PREFIX, RelayState};

/// What the fake relay does with the messages it gets.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct Relay {
    policy: Option<Policy>,
    /// Streams open, with the credit the stack has given for each.
    open: BTreeMap<u32, u32>,
    /// What the stack sent, per stream.
    received: BTreeMap<u32, Vec<u8>>,
    opens: Vec<(u32, String, u16)>,
    shutdowns: Vec<u32>,
    resets: Vec<u32>,
    /// Echo what arrives (granting credit for it), or keep it.
    echo: bool,
    /// Refuse every open.
    refuse: bool,
    /// Do not answer an open at all.
    silent: bool,
    /// Do not grant credit for received data.
    stingy: bool,
    /// Data waiting to go to the stack, per stream, and the credit for it.
    outbox: BTreeMap<u32, (Vec<u8>, u32)>,
}

impl Relay {
    fn new() -> Self {
        Self {
            policy: Some(Policy::production().with_rule("echo.test", &[7, 443])),
            echo: true,
            ..Self::default()
        }
    }

    fn handle(&mut self, bytes: &[u8], out: &mut Vec<Message>) {
        match Message::decode(bytes).expect("the stack sends well-formed messages") {
            Message::Open { stream, port, name } => {
                assert!(
                    self.policy.as_ref().unwrap().allows(&name, port),
                    "the stack asked for {name}:{port}"
                );
                self.opens.push((stream, name, port));
                if self.silent {
                    return;
                }
                if self.refuse {
                    out.push(Message::Refused {
                        stream,
                        reason: Refusal::Unreachable,
                    });
                } else {
                    self.open.insert(stream, INITIAL_CREDIT);
                    self.outbox.entry(stream).or_default().1 = INITIAL_CREDIT;
                    out.push(Message::Opened { stream });
                }
            }
            Message::Data { stream, bytes } => {
                let credit = self.open.get_mut(&stream).expect("data on an open stream");
                assert!(
                    *credit as usize >= bytes.len(),
                    "the stack overspent its credit"
                );
                *credit -= bytes.len() as u32;
                self.received
                    .entry(stream)
                    .or_default()
                    .extend_from_slice(&bytes);
                if !self.stingy {
                    *credit += bytes.len() as u32;
                    out.push(Message::Credit {
                        stream,
                        bytes: bytes.len() as u32,
                    });
                }
                if self.echo {
                    let entry = self.outbox.entry(stream).or_default();
                    entry.0.extend_from_slice(&bytes);
                }
            }
            Message::Credit { stream, bytes } => {
                self.outbox.entry(stream).or_default().1 += bytes;
            }
            Message::Shutdown { stream } => {
                self.shutdowns.push(stream);
                if self.echo {
                    out.push(Message::Shutdown { stream });
                }
            }
            Message::Reset { stream } => {
                self.resets.push(stream);
                self.open.remove(&stream);
                self.outbox.remove(&stream);
            }
            other => panic!("the stack sent {other:?}"),
        }
    }

    /// Sends what the stack has granted credit for.
    fn flush(&mut self, out: &mut Vec<Message>) {
        for (&stream, (data, credit)) in &mut self.outbox {
            while !data.is_empty() && *credit > 0 {
                let n = data.len().min(*credit as usize).min(MAX_DATA);
                let chunk: Vec<u8> = data.drain(..n).collect();
                *credit -= n as u32;
                out.push(Message::Data {
                    stream,
                    bytes: chunk,
                });
            }
        }
    }
}

struct World {
    stack: NetStack,
    relay: Relay,
    guest: Interface,
    wire: Wire,
    sockets: SocketSet<'static>,
    dns: SocketHandle,
    now: u64,
    /// Every frame the stack has sent the guest.
    seen: Vec<Vec<u8>>,
}

impl World {
    fn new() -> Self {
        let mut wire = Wire::default();
        let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(GUEST_MAC)));
        config.random_seed = 7;
        let mut guest = Interface::new(config, &mut wire, Instant::from_millis(0));
        guest.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IP), PREFIX))
                .unwrap();
        });
        guest
            .routes_mut()
            .add_default_ipv4_route(GATEWAY_IP)
            .unwrap();
        let mut sockets = SocketSet::new(Vec::new());
        let buf = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]);
        let mut socket = udp::Socket::new(buf(), buf());
        socket.bind(5353).unwrap();
        let dns = sockets.add(socket);
        let mut stack = NetStack::new(Policy::production().with_rule("echo.test", &[7, 443]), 1, 0);
        stack.relay_connecting();
        let mut world = Self {
            stack,
            relay: Relay::new(),
            guest,
            wire,
            sockets,
            dns,
            now: 0,
            seen: Vec::new(),
        };
        // The relay says hello.
        world
            .stack
            .relay_message(
                &Message::Hello {
                    version: VERSION,
                    max_streams: 16,
                }
                .to_bytes(),
            )
            .unwrap();
        world
    }

    /// One millisecond: the guest, the stack, and the relay each take a turn.
    fn tick(&mut self) {
        self.now += 1;
        let now = Instant::from_millis(self.now as i64);
        self.guest.poll(now, &mut self.wire, &mut self.sockets);
        while let Some(frame) = self.wire.to_guest.pop_front() {
            self.stack.guest_frame(frame);
        }
        self.stack.poll(self.now);
        while let Some(frame) = self.stack.next_guest_frame() {
            self.seen.push(frame.clone());
            self.wire.from_guest.push_back(frame);
        }
        let mut replies = Vec::new();
        for message in self.stack.take_relay_messages() {
            self.relay.handle(&message, &mut replies);
        }
        self.relay.flush(&mut replies);
        for reply in replies {
            self.stack.relay_message(&reply.to_bytes()).unwrap();
        }
    }

    fn run(&mut self, ms: u32) {
        for _ in 0..ms {
            self.tick();
        }
    }

    fn lookup(&mut self, name: &str, kind: u16) -> (u16, Option<[u8; 4]>) {
        let socket = self.sockets.get_mut::<udp::Socket>(self.dns);
        let to = IpEndpoint::new(IpAddress::Ipv4(GATEWAY_IP), 53);
        socket.send_slice(&query(0x1234, name, kind), to).unwrap();
        for _ in 0..200 {
            self.tick();
            let socket = self.sockets.get_mut::<udp::Socket>(self.dns);
            if let Ok((reply, _)) = socket.recv() {
                assert_eq!(&reply[0..2], &[0x12, 0x34]);
                let code = u16::from_be_bytes([reply[2], reply[3]]) & 0xf;
                let address = (reply[7] == 1).then(|| reply[reply.len() - 4..].try_into().unwrap());
                return (code, address);
            }
        }
        panic!("no answer for {name}");
    }

    fn resolve(&mut self, name: &str) -> [u8; 4] {
        self.lookup(name, 1).1.expect("an address")
    }

    fn connect(&mut self, address: [u8; 4], port: u16) -> SocketHandle {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 65535]),
            tcp::SocketBuffer::new(vec![0; 65535]),
        );
        let remote = IpEndpoint::new(
            IpAddress::v4(address[0], address[1], address[2], address[3]),
            port,
        );
        let local = 40000 + self.sockets.iter().count() as u16;
        socket.connect(self.guest.context(), remote, local).unwrap();
        self.sockets.add(socket)
    }

    fn tcp(&mut self, handle: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket>(handle)
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        for _ in 0..60_000 {
            if done(self) {
                return;
            }
            self.tick();
        }
        panic!("timed out waiting for {what}");
    }
}

#[test]
fn a_listed_name_resolves_and_another_does_not() {
    let mut world = World::new();
    let (code, address) = world.lookup("pypi.org", 1);
    assert_eq!(code, 0);
    let address = address.unwrap();
    assert!(address[0] == 198 && (address[1] == 18 || address[1] == 19));
    assert_eq!(world.resolve("pypi.org"), address, "the same every time");
    assert_ne!(world.resolve("files.pythonhosted.org"), address);
    assert_eq!(world.lookup("example.com", 1), (3, None));
    assert_eq!(world.lookup("pypi.org", 28), (0, None), "no IPv6");
    assert_eq!(world.lookup("127.0.0.1", 1), (3, None));
    assert!(world.stack.stats().dns_queries >= 5);
}

#[test]
fn with_the_relay_down_lookups_fail_and_connections_are_reset() {
    let mut world = World::new();
    let address = world.resolve("echo.test");
    world.stack.relay_closed();
    assert_eq!(world.stack.relay_state(), RelayState::Down);
    assert_eq!(world.lookup("echo.test", 1).0, 2, "SERVFAIL, at once");
    let socket = world.connect(address, 443);
    world.until("a reset", |w| w.tcp(socket).state() == tcp::State::Closed);
    assert!(world.relay.opens.is_empty());
}

#[test]
fn bytes_go_to_the_relay_and_come_back_and_both_ends_close() {
    let mut world = World::new();
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.until("established", |w| {
        w.tcp(socket).state() == tcp::State::Established
    });
    assert_eq!(world.relay.opens, vec![(1, "echo.test".to_string(), 443)]);

    // Far more than one window, both ways at once.
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut sent = 0;
    let mut got = Vec::new();
    world.until("the echo", |w| {
        let s = w.tcp(socket);
        if sent < data.len() && s.can_send() {
            sent += s.send_slice(&data[sent..]).unwrap();
        }
        while s.can_recv() {
            let _ = s.recv(|b| {
                got.extend_from_slice(b);
                (b.len(), ())
            });
        }
        got.len() == data.len()
    });
    assert_eq!(got, data);
    assert_eq!(world.relay.received[&1], data);

    world.tcp(socket).close();
    world.until("closed", |w| {
        w.tcp(socket).state() == tcp::State::Closed && w.stack.streams() == 0
    });
    assert_eq!(world.relay.shutdowns, vec![1]);
    assert!(world.relay.resets.is_empty());
    // The stack's side of the connection is gone once it has closed.
    world.run(15_000);
    assert_eq!(world.stack.streams(), 0);
    let stats = world.stack.stats();
    assert_eq!((stats.opened, stats.bytes_to_relay), (1, 300_000));
    assert_eq!(stats.bytes_from_relay, 300_000);
}

#[test]
fn a_relay_that_closes_first_gives_the_guest_the_rest_and_then_end_of_file() {
    let mut world = World::new();
    world.relay.echo = false;
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.until("established", |w| {
        w.tcp(socket).state() == tcp::State::Established
    });
    let mut replies = Vec::new();
    world.relay.outbox.get_mut(&1).unwrap().0 = b"hello".to_vec();
    world.relay.flush(&mut replies);
    replies.push(Message::Shutdown { stream: 1 });
    for r in replies {
        world.stack.relay_message(&r.to_bytes()).unwrap();
    }
    world.until("the data and the end", |w| {
        let s = w.tcp(socket);
        s.recv_queue() == 5 && s.state() == tcp::State::CloseWait
    });
    let mut got = Vec::new();
    let _ = world.tcp(socket).recv(|b| {
        got.extend_from_slice(b);
        (b.len(), ())
    });
    assert_eq!(got, b"hello");
    world.tcp(socket).close();
    world.until("done", |w| w.stack.streams() == 0);
    assert_eq!(world.relay.shutdowns, vec![1]);
}

#[test]
fn a_refused_open_is_a_reset_for_the_guest() {
    let mut world = World::new();
    world.relay.refuse = true;
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.until("a reset", |w| w.tcp(socket).state() == tcp::State::Closed);
    assert_eq!(world.relay.opens.len(), 1);
    assert_eq!(world.stack.streams(), 0);
    assert_eq!(world.stack.stats().refused, 1);
}

#[test]
fn a_relay_that_never_answers_is_given_up_on() {
    let mut world = World::new();
    world.relay.silent = true;
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.run(1000);
    assert_ne!(
        world.tcp(socket).state(),
        tcp::State::Established,
        "no SYN-ACK yet"
    );
    world.until("a reset", |w| w.tcp(socket).state() == tcp::State::Closed);
    assert_eq!(world.relay.resets, vec![1], "the relay is told to drop it");
}

#[test]
fn a_connection_the_policy_does_not_allow_never_reaches_the_relay() {
    let mut world = World::new();
    let allowed = world.resolve("echo.test");
    // A port that is not allowed, an address that is no name's, a real address,
    // the gateway itself, and an address next to a name's.
    let mut near = allowed;
    near[3] ^= 1;
    for (address, port) in [
        (allowed, 80),
        (allowed, 8443),
        ([198, 18, 200, 200], 443),
        ([8, 8, 8, 8], 443),
        ([10, 0, 2, 2], 443),
        (near, 443),
    ] {
        let socket = world.connect(address, port);
        world.until("a reset", |w| w.tcp(socket).state() == tcp::State::Closed);
        assert!(
            world.relay.opens.is_empty(),
            "{address:?}:{port} reached the relay"
        );
    }
}

#[test]
fn only_sixteen_connections_at_once() {
    let mut world = World::new();
    let address = world.resolve("echo.test");
    let mut open = Vec::new();
    for _ in 0..16 {
        let socket = world.connect(address, 443);
        open.push(socket);
        world.until("established", |w| {
            w.tcp(socket).state() == tcp::State::Established
        });
    }
    let seventeenth = world.connect(address, 443);
    world.until("refused", |w| {
        w.tcp(seventeenth).state() == tcp::State::Closed
    });
    assert_eq!(world.relay.opens.len(), 16);
    // One closing makes room.
    world.tcp(open[0]).abort();
    world.until("room", |w| w.stack.streams() == 15);
    let again = world.connect(address, 443);
    world.until("established", |w| {
        w.tcp(again).state() == tcp::State::Established
    });
}

#[test]
fn a_stingy_relay_holds_the_guest_back_to_one_window() {
    let mut world = World::new();
    world.relay.stingy = true;
    world.relay.echo = false;
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.until("established", |w| {
        w.tcp(socket).state() == tcp::State::Established
    });
    let data = vec![9u8; 200_000];
    let mut sent = 0;
    for _ in 0..5000 {
        let s = world.tcp(socket);
        if s.can_send() {
            sent += s.send_slice(&data[sent..]).unwrap();
        }
        world.tick();
    }
    assert_eq!(
        world.relay.received[&1].len(),
        INITIAL_CREDIT as usize,
        "no more than the credit it gave"
    );
    // Credit lets more through.
    world
        .stack
        .relay_message(
            &Message::Credit {
                stream: 1,
                bytes: 1000,
            }
            .to_bytes(),
        )
        .unwrap();
    world.relay.open.insert(1, 1000);
    world.run(500);
    assert_eq!(
        world.relay.received[&1].len(),
        INITIAL_CREDIT as usize + 1000
    );
}

#[test]
fn a_slow_guest_holds_the_relay_back_to_one_window() {
    let mut world = World::new();
    world.relay.echo = false;
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.until("established", |w| {
        w.tcp(socket).state() == tcp::State::Established
    });
    // The relay has a megabyte for the guest, which does not read any.
    world.relay.outbox.get_mut(&1).unwrap().0 = vec![3u8; 1 << 20];
    world.run(3000);
    // The guest's receive buffer (65535) and the stack's send buffer hold it;
    // the relay still has all but one window.
    assert!(world.tcp(socket).recv_queue() >= 65_000);
    assert!(world.relay.outbox[&1].0.len() >= (1 << 20) - 2 * INITIAL_CREDIT as usize);
    // Reading makes room, so the stack grants more credit, and it all arrives.
    let mut total = 0;
    world.until("everything", |w| {
        let s = w.tcp(socket);
        while s.can_recv() {
            let _ = s.recv(|b| {
                total += b.len();
                (b.len(), ())
            });
        }
        total == 1 << 20
    });
}

#[test]
fn a_relay_that_overspends_or_misbehaves_is_cut_off() {
    // Data beyond the credit given: the stream is reset, the relay told.
    let mut world = World::new();
    world.relay.echo = false;
    let address = world.resolve("echo.test");
    let socket = world.connect(address, 443);
    world.until("established", |w| {
        w.tcp(socket).state() == tcp::State::Established
    });
    for _ in 0..5 {
        world
            .stack
            .relay_message(
                &Message::Data {
                    stream: 1,
                    bytes: vec![0; MAX_DATA],
                }
                .to_bytes(),
            )
            .unwrap();
    }
    world.until("a reset", |w| w.tcp(socket).state() == tcp::State::Closed);
    world.run(10);
    assert_eq!(world.relay.resets, vec![1]);
    // Messages for streams that do not exist are ignored.
    world
        .stack
        .relay_message(
            &Message::Data {
                stream: 99,
                bytes: vec![1],
            }
            .to_bytes(),
        )
        .unwrap();
    world
        .stack
        .relay_message(&Message::Reset { stream: 99 }.to_bytes())
        .unwrap();

    // The wrong version, an Open from a relay, garbage, and a second Hello
    // each drop the relay and the streams with it.
    for bad in [
        Message::Hello {
            version: VERSION + 1,
            max_streams: 4,
        }
        .to_bytes(),
        vec![0x77],
        vec![],
    ] {
        let mut world = World::new();
        world.stack.relay_connecting();
        assert!(world.stack.relay_message(&bad).is_err());
        assert_eq!(world.stack.relay_state(), RelayState::Down);
    }
    let mut world = World::new();
    let hello = Message::Hello {
        version: VERSION,
        max_streams: 4,
    }
    .to_bytes();
    assert!(world.stack.relay_message(&hello).is_err(), "a second hello");
    let mut world = World::new();
    let open = Message::Open {
        stream: 1,
        port: 443,
        name: "pypi.org".into(),
    }
    .to_bytes();
    assert!(world.stack.relay_message(&open).is_err());
    // Before the hello, nothing but the hello is accepted.
    let mut world = World::new();
    world.stack.relay_connecting();
    assert!(
        world
            .stack
            .relay_message(&Message::Opened { stream: 1 }.to_bytes())
            .is_err()
    );
}

#[test]
fn losing_the_relay_resets_every_connection() {
    let mut world = World::new();
    let address = world.resolve("echo.test");
    let a = world.connect(address, 443);
    let b = world.connect(address, 443);
    world.until("both up", |w| {
        w.tcp(a).state() == tcp::State::Established && w.tcp(b).state() == tcp::State::Established
    });
    world.stack.relay_closed();
    world.until("both reset", |w| {
        w.tcp(a).state() == tcp::State::Closed && w.tcp(b).state() == tcp::State::Closed
    });
    assert_eq!(world.stack.streams(), 0);
    assert!(
        world.stack.take_relay_messages().is_empty(),
        "nothing to tell a lost relay"
    );
}

#[test]
fn the_gateway_answers_a_ping_and_nothing_else_does() {
    use crate::wire::tests::{checksum, ipv4_frame};
    let mut world = World::new();
    world.run(5);
    world.seen.clear();
    let echo = |dst: Ipv4Address| {
        let mut icmp = vec![8, 0, 0, 0, 0x12, 0x34, 0, 1, b'h', b'i'];
        let sum = checksum(&icmp);
        icmp[2..4].copy_from_slice(&sum.to_be_bytes());
        ipv4_frame(1, dst, &icmp)
    };
    world
        .stack
        .guest_frame(echo(Ipv4Address::new(198, 18, 9, 9)));
    world.stack.guest_frame(echo(Ipv4Address::new(8, 8, 8, 8)));
    world.run(5);
    assert_eq!(
        world.stack.stats().dropped_frames,
        2,
        "pings elsewhere are dropped"
    );
    assert!(world.seen.is_empty(), "and not answered");
    // To the gateway: it is answered. The stack has to ask who has the guest's
    // address first (it does not queue the packet it cannot yet address), so,
    // as a pinging guest would, the guest asks again.
    world.stack.guest_frame(echo(GATEWAY_IP));
    world.run(50);
    world.stack.guest_frame(echo(GATEWAY_IP));
    world.run(50);
    let reply = world
        .seen
        .iter()
        .any(|f| f.len() > 34 && f[12..14] == [8, 0] && f[23] == 1 && f[34] == 0);
    assert!(
        reply,
        "an echo reply: {:?}",
        world.seen.iter().map(Vec::len).collect::<Vec<_>>()
    );
}

#[test]
fn the_stack_knows_the_guests_hardware_address_from_the_start() {
    // As after a restore: the guest does not ask, it just sends. Its first
    // SYN is answered at once, not after an ARP exchange.
    let mut stack = NetStack::new(Policy::production(), 1, 0);
    stack.poll(0);
    let arp = stack
        .next_guest_frame()
        .expect("the stack answers its own question");
    assert_eq!(&arp[12..14], &[8, 6]);
    assert_eq!(&arp[20..22], &[0, 2], "an ARP reply");
    stack.relay_connecting();
    stack
        .relay_message(
            &Message::Hello {
                version: VERSION,
                max_streams: 16,
            }
            .to_bytes(),
        )
        .unwrap();
}

#[test]
fn a_refusal_reaches_the_guest_at_once_not_after_it_retransmits() {
    let mut world = World::new();
    world.relay.refuse = true;
    let address = world.resolve("echo.test");
    let before = world.now;
    let socket = world.connect(address, 443);
    world.until("a reset", |w| w.tcp(socket).state() == tcp::State::Closed);
    assert!(world.now - before < 500, "took {} ms", world.now - before);
}
