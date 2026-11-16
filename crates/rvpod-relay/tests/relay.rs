//! The relay against real sockets on this machine.

#![cfg(not(target_family = "wasm"))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use rvpod_relay::{Config, Relay};
use rvpod_relay_protocol::{INITIAL_CREDIT, MAX_DATA, Message, Policy, Refusal, VERSION};

/// A relay allowing `local.test` on port 443, which resolves to `server`.
fn relay_to(server: SocketAddr) -> (Relay, mpsc::Receiver<()>) {
    let (wake, woken) = mpsc::channel();
    let wake = std::sync::Mutex::new(wake);
    let config = Config::with_policy(Policy::production().with_rule("local.test", &[443]))
        .with_resolver(move |name, _| {
            assert_eq!(name, "local.test", "only the allowed name is ever resolved");
            Ok(vec![server])
        });
    let relay = Relay::start(config, move || {
        let _ = wake.lock().unwrap().send(());
    });
    (relay, woken)
}

/// Waits for the next message from the relay.
fn next(relay: &Relay, woken: &mpsc::Receiver<()>, pending: &mut Vec<Message>) -> Message {
    for _ in 0..200 {
        if !pending.is_empty() {
            return pending.remove(0);
        }
        pending.extend(
            relay
                .recv()
                .iter()
                .map(|m| Message::decode(m).expect("the relay sends well-formed messages")),
        );
        if pending.is_empty() {
            let _ = woken.recv_timeout(Duration::from_millis(50));
        }
    }
    panic!("no message from the relay");
}

fn open(relay: &Relay, stream: u32, name: &str, port: u16) {
    relay
        .send(
            &Message::Open {
                stream,
                port,
                name: name.into(),
            }
            .to_bytes(),
        )
        .unwrap();
}

#[test]
fn the_relay_says_hello_first() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, woken) = relay_to(listener.local_addr().unwrap());
    let hello = next(&relay, &woken, &mut Vec::new());
    assert_eq!(
        hello,
        Message::Hello {
            version: VERSION,
            max_streams: 16
        }
    );
}

#[test]
fn bytes_go_both_ways_and_both_ends_close() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, woken) = relay_to(listener.local_addr().unwrap());
    let mut queue = Vec::new();
    next(&relay, &woken, &mut queue); // hello
    open(&relay, 1, "local.test", 443);
    let (mut server, _) = listener.accept().unwrap();
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Opened { stream: 1 }
    );

    // To the server.
    relay
        .send(
            &Message::Data {
                stream: 1,
                bytes: b"hello".to_vec(),
            }
            .to_bytes(),
        )
        .unwrap();
    let mut got = [0u8; 5];
    server.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"hello");
    // The relay says how much it wrote, so the stack may send that much more.
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Credit {
            stream: 1,
            bytes: 5
        }
    );

    // From the server.
    server.write_all(b"world").unwrap();
    let Message::Data { stream: 1, bytes } = next(&relay, &woken, &mut queue) else {
        panic!("data");
    };
    assert_eq!(bytes, b"world");

    // The stack half-closes: the server sees end of file, and can still reply.
    relay
        .send(&Message::Shutdown { stream: 1 }.to_bytes())
        .unwrap();
    assert_eq!(server.read(&mut got).unwrap(), 0);
    server.write_all(b"bye").unwrap();
    drop(server);
    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Message::Shutdown { stream: 1 })) {
        seen.push(next(&relay, &woken, &mut queue));
    }
    assert!(seen.contains(&Message::Data {
        stream: 1,
        bytes: b"bye".to_vec()
    }));
}

#[test]
fn the_relay_reads_no_more_than_the_stack_has_given_credit_for() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, woken) = relay_to(listener.local_addr().unwrap());
    let mut queue = Vec::new();
    next(&relay, &woken, &mut queue);
    open(&relay, 1, "local.test", 443);
    let (mut server, _) = listener.accept().unwrap();
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Opened { stream: 1 }
    );

    // The server has far more to say than the window.
    let total = INITIAL_CREDIT as usize * 3;
    let writer = std::thread::spawn(move || {
        server.write_all(&vec![7u8; total]).unwrap();
        server
    });
    let mut received = 0;
    while received < INITIAL_CREDIT as usize {
        let Message::Data { bytes, .. } = next(&relay, &woken, &mut queue) else {
            panic!("data");
        };
        assert!(bytes.len() <= MAX_DATA);
        received += bytes.len();
    }
    // Nothing more comes until credit does.
    std::thread::sleep(Duration::from_millis(300));
    assert!(relay.recv().is_empty());
    relay
        .send(
            &Message::Credit {
                stream: 1,
                bytes: 1000,
            }
            .to_bytes(),
        )
        .unwrap();
    let Message::Data { bytes, .. } = next(&relay, &woken, &mut queue) else {
        panic!("data");
    };
    assert_eq!(bytes.len(), 1000);
    drop(writer);
}

#[test]
fn what_the_policy_does_not_allow_is_refused_without_a_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let (relay, woken) = relay_to(listener.local_addr().unwrap());
    let mut queue = Vec::new();
    next(&relay, &woken, &mut queue);
    let cases = [
        ("example.com", 443),
        ("local.test", 80),
        ("127.0.0.1", 443),
        ("LOCAL.TEST", 443),
        ("local.test.", 443),
        ("pypi.org", 22),
        ("localhost", 443),
        ("", 443),
    ];
    for (i, (name, port)) in cases.iter().enumerate() {
        let stream = i as u32 + 1;
        open(&relay, stream, name, *port);
        assert_eq!(
            next(&relay, &woken, &mut queue),
            Message::Refused {
                stream,
                reason: Refusal::NotAllowed
            },
            "{name}:{port}"
        );
    }
    assert!(listener.accept().is_err(), "nothing connected");
}

#[test]
fn a_stream_number_is_never_reused_and_the_limit_holds() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (wake, woken) = mpsc::channel();
    let wake = std::sync::Mutex::new(wake);
    let server = listener.local_addr().unwrap();
    let config = Config::with_policy(Policy::empty().with_rule("local.test", &[443]))
        .with_resolver(move |_, _| Ok(vec![server]))
        .with_max_streams(2);
    let relay = Relay::start(config, move || {
        let _ = wake.lock().unwrap().send(());
    });
    let mut queue = Vec::new();
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Hello {
            version: VERSION,
            max_streams: 2
        }
    );
    let mut held = Vec::new();
    for stream in 1..=2 {
        open(&relay, stream, "local.test", 443);
        held.push(listener.accept().unwrap());
        assert_eq!(next(&relay, &woken, &mut queue), Message::Opened { stream });
    }
    open(&relay, 3, "local.test", 443);
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Refused {
            stream: 3,
            reason: Refusal::Limit
        }
    );
    open(&relay, 1, "local.test", 443);
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Refused {
            stream: 1,
            reason: Refusal::Invalid
        }
    );
    // A reset frees a place, but not its number.
    relay
        .send(&Message::Reset { stream: 2 }.to_bytes())
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    open(&relay, 2, "local.test", 443);
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Refused {
            stream: 2,
            reason: Refusal::Invalid
        }
    );
    open(&relay, 4, "local.test", 443);
    held.push(listener.accept().unwrap());
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Opened { stream: 4 }
    );
}

#[test]
fn an_unreachable_name_is_refused_and_so_is_a_private_address() {
    // Nothing listens here: connection refused.
    let dead: SocketAddr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (relay, woken) = relay_to(dead);
    let mut queue = Vec::new();
    next(&relay, &woken, &mut queue);
    open(&relay, 1, "local.test", 443);
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Refused {
            stream: 1,
            reason: Refusal::Unreachable
        }
    );

    // The production rule refuses a name that points at the machine itself,
    // even if the policy allows the name.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = listener.local_addr().unwrap();
    let (wake, woken) = mpsc::channel();
    let wake = std::sync::Mutex::new(wake);
    let config = Config::with_policy(Policy::empty().with_rule("sneaky.test", &[443]))
        .with_resolver(move |_, _| Ok(vec![server]))
        .requiring_public_addresses();
    let relay = Relay::start(config, move || {
        let _ = wake.lock().unwrap().send(());
    });
    let mut queue = Vec::new();
    next(&relay, &woken, &mut queue);
    open(&relay, 1, "sneaky.test", 443);
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Refused {
            stream: 1,
            reason: Refusal::Unreachable
        }
    );
    listener.set_nonblocking(true).unwrap();
    assert!(listener.accept().is_err(), "nothing connected");
}

#[test]
fn a_stack_that_overspends_its_credit_is_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, woken) = relay_to(listener.local_addr().unwrap());
    let mut queue = Vec::new();
    next(&relay, &woken, &mut queue);
    open(&relay, 1, "local.test", 443);
    let (mut server, _) = listener.accept().unwrap();
    assert_eq!(
        next(&relay, &woken, &mut queue),
        Message::Opened { stream: 1 }
    );
    // The server never reads, so no credit comes back; the window is spent.
    let chunk = Message::Data {
        stream: 1,
        bytes: vec![0; MAX_DATA],
    }
    .to_bytes();
    let mut seen_reset = false;
    for _ in 0..20 {
        relay.send(&chunk).unwrap();
    }
    for _ in 0..100 {
        match next(&relay, &woken, &mut queue) {
            Message::Reset { stream: 1 } => {
                seen_reset = true;
                break;
            }
            Message::Credit { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(seen_reset);
    let mut sink = Vec::new();
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _ = server.read_to_end(&mut sink);
}

#[test]
fn messages_only_a_relay_sends_are_protocol_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, _woken) = relay_to(listener.local_addr().unwrap());
    for bad in [
        Message::Hello {
            version: 1,
            max_streams: 1,
        }
        .to_bytes(),
        Message::Opened { stream: 1 }.to_bytes(),
        Message::Refused {
            stream: 1,
            reason: Refusal::Limit,
        }
        .to_bytes(),
        vec![],
        vec![0xee],
    ] {
        assert!(relay.send(&bad).is_err());
    }
    // Messages about streams that do not exist are ignored.
    relay
        .send(
            &Message::Data {
                stream: 9,
                bytes: vec![1],
            }
            .to_bytes(),
        )
        .unwrap();
    relay
        .send(&Message::Reset { stream: 9 }.to_bytes())
        .unwrap();
    let _ = TcpStream::connect(listener.local_addr().unwrap());
}
