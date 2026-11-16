use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::*;

fn all() -> Vec<Message> {
    vec![
        Message::Hello {
            version: VERSION,
            max_streams: 16,
        },
        Message::Open {
            stream: 7,
            port: 443,
            name: "pypi.org".to_string(),
        },
        Message::Opened { stream: 7 },
        Message::Refused {
            stream: 7,
            reason: Refusal::NotAllowed,
        },
        Message::Data {
            stream: 7,
            bytes: vec![1, 2, 3],
        },
        Message::Credit {
            stream: 7,
            bytes: 65536,
        },
        Message::Shutdown { stream: 7 },
        Message::Reset { stream: 7 },
    ]
}

fn hex(bytes: &[u8]) -> String {
    use core::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[test]
fn every_message_round_trips() {
    for message in all() {
        assert_eq!(Message::decode(&message.to_bytes()), Ok(message));
    }
}

/// The same vectors are in the Worker's tests (`deploy/worker/test`): if a
/// byte moves here, the test there fails, and the other way round.
#[test]
fn the_wire_format_is_fixed() {
    let expected = [
        "010100000010000000",
        "1007000000bb0108707970692e6f7267",
        "1107000000",
        "120700000001",
        "2007000000010203",
        "210700000000000100",
        "3007000000",
        "3107000000",
    ];
    for (message, expected) in all().iter().zip(expected) {
        assert_eq!(hex(&message.to_bytes()), expected, "{message:?}");
    }
}

#[test]
fn damaged_messages_are_refused() {
    let decode = Message::decode;
    assert_eq!(decode(&[]), Err(DecodeError::Short));
    assert_eq!(decode(&[0x99]), Err(DecodeError::UnknownType(0x99)));
    // Every fixed-length message, cut short and with a byte too many.
    for message in all() {
        let bytes = message.to_bytes();
        if matches!(message, Message::Data { .. }) {
            continue;
        }
        assert!(decode(&bytes[..bytes.len() - 1]).is_err(), "{message:?}");
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(&longer).is_err(), "{message:?}");
    }
    // Data: empty, and over the limit.
    assert_eq!(
        decode(&[0x20, 1, 0, 0, 0]),
        Err(DecodeError::BadLength),
        "an empty data message"
    );
    let mut big = vec![0x20, 1, 0, 0, 0];
    big.resize(5 + MAX_DATA + 1, 0);
    assert_eq!(decode(&big), Err(DecodeError::BadLength));
    big.truncate(5 + MAX_DATA);
    assert!(decode(&big).is_ok());
    // An unknown refusal reason, and a name that is not UTF-8.
    assert_eq!(decode(&[0x12, 1, 0, 0, 0, 9]), Err(DecodeError::Invalid));
    assert_eq!(
        decode(&[0x10, 1, 0, 0, 0, 0xbb, 1, 2, 0xff, 0xfe]),
        Err(DecodeError::Invalid)
    );
    // A name whose length runs past the message.
    assert_eq!(
        decode(&[0x10, 1, 0, 0, 0, 0xbb, 1, 9, b'a']),
        Err(DecodeError::Short)
    );
}

#[test]
fn a_name_too_long_to_send_is_cut_and_so_refused() {
    let name = "a".repeat(300);
    let bytes = Message::Open {
        stream: 1,
        port: 443,
        name,
    }
    .to_bytes();
    let Ok(Message::Open { name, .. }) = Message::decode(&bytes) else {
        panic!("decodes");
    };
    assert_eq!(name.len(), 255);
    assert!(!Policy::production().allows(&name, 443));
}

#[test]
fn production_policy_is_the_listed_names_on_443() {
    let policy = Policy::production();
    let names: Vec<&str> = policy.exact_names().collect();
    assert_eq!(
        names,
        [
            "pypi.org",
            "files.pythonhosted.org",
            "github.com",
            "codeload.github.com",
            "objects.githubusercontent.com",
            "dl-cdn.alpinelinux.org",
        ]
    );
    for name in &names {
        assert!(policy.allows(name, 443), "{name}");
        // Only 443: not plain http, not ssh, not an arbitrary port.
        for port in [0, 22, 80, 444, 8443, 65535] {
            assert!(!policy.allows(name, port), "{name}:{port}");
        }
    }
}

#[test]
fn a_name_that_is_not_listed_is_refused() {
    let policy = Policy::production();
    for name in [
        "example.com",
        "evil.com",
        "pypi.org.evil.com",
        "evilpypi.org",
        "www.pypi.org",
        "mirror.pypi.org",
        "githubusercontent.com",
        "raw.githubusercontent.com",
        "registry-1.docker.io",
        "ghcr.io",
        "localhost",
        "pypi",
    ] {
        assert!(!policy.allows(name, 443), "{name}");
        assert!(!policy.allows_name(name), "{name}");
    }
}

#[test]
fn spellings_that_are_not_canonical_are_refused() {
    let policy = Policy::production();
    for name in [
        "PYPI.ORG",
        "Pypi.org",
        "pypi.org.",
        ".pypi.org",
        "pypi..org",
        " pypi.org",
        "pypi.org ",
        "pypi.org\0",
        "pypi.org\n",
        "pypi.org:443",
        "pypi.org/",
        "pypi.org@evil.com",
        "evil.com#pypi.org",
        "pypi。org",
        "pypi.org\u{200b}",
        "xn--pypi-9ua.org",
        "",
    ] {
        assert!(!policy.allows(name, 443), "{name:?}");
    }
}

#[test]
fn an_address_is_never_a_name() {
    let policy = Policy::production()
        .with_rule(".example.net", &[443])
        .with_rule("a.example.org", &[80]);
    for name in [
        "127.0.0.1",
        "1.2.3.4",
        "10.0.2.2",
        "198.18.0.10",
        "169.254.169.254",
        "2130706433",
        "0x7f000001",
        "0x7f.1",
        "127.1",
        "[::1]",
        "::1",
        "::ffff:127.0.0.1",
        "1.1.1.1.example.net.0",
        "127.0.0.1.example.net.1",
    ] {
        assert!(!policy.allows(name, 443), "{name}");
        assert!(canonical_name(name).is_none(), "{name}");
    }
    // A numeric label below a suffix is still a name, as it is for DNS.
    assert!(policy.allows("127.0.0.1.example.net", 443));
}

#[test]
fn suffix_rules_match_below_the_suffix_only() {
    let policy = Policy::empty().with_rule(".example.com", &[443]);
    assert!(policy.allows("a.example.com", 443));
    assert!(policy.allows("a.b.example.com", 443));
    assert!(!policy.allows("example.com", 443));
    assert!(!policy.allows("notexample.com", 443));
    assert!(!policy.allows("a.notexample.com", 443));
    assert!(!policy.allows("a.example.com.evil.com", 443));
    assert!(!policy.allows("a.example.com", 80));
    assert!(!policy.allows(".example.com", 443));
}

#[test]
fn policy_text_is_parsed_strictly() {
    assert_eq!(Policy::parse("# nothing\n\n").unwrap(), Policy::empty());
    let p = Policy::parse("a.example.com 80,443\n.b.example.com 443\n").unwrap();
    assert!(p.allows("a.example.com", 80));
    assert!(p.allows("x.b.example.com", 443));
    for bad in [
        "a.example.com",
        "a.example.com 443 extra",
        "a.example.com 0",
        "a.example.com 70000",
        "a.example.com 443,",
        "*.example.com 443",
        "A.example.com 443",
        "1.2.3.4 443",
        "localhost 443",
        "..example.com 443",
    ] {
        assert!(Policy::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_shipped_list_parses() {
    let policy = Policy::parse(ALLOWLIST).unwrap();
    assert!(!policy.rules().is_empty());
    assert_eq!(policy, Policy::production());
}
