//! The host's DNS: an allow-listed name gets an address of its own, from
//! 198.18.0.0/15; anything else does not exist.
//!
//! The guest never learns a real address, and nothing here asks the network
//! anything: [`Names`] maps names to addresses and back, and [`answer`] turns
//! a query into a response from that. A connection to one of these addresses
//! is a connection *by name* (the stack looks the name up again from the
//! address), which is what the relay is asked to open, so the allow-list is
//! applied to the name in the guest's resolver, again when a connection is
//! made, and a third time by the relay.
//!
//! 198.18.0.0/15 is the range RFC 2544 reserves for benchmarking: not used on
//! the internet, so these addresses cannot be mistaken for real ones, and a
//! guest that sends one out of the interface by mistake sends it nowhere.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use rvpod_relay_protocol::{Policy, canonical_name};
use smoltcp::wire::Ipv4Address;

/// The first synthetic address, 198.18.0.0.
const BASE: u32 = 0xc612_0000;
/// How many addresses there are: a /15.
const SIZE: u32 = 1 << 17;
/// The first and last 256 addresses are never used, so that none looks like
/// a network or broadcast address in any /24.
const MARGIN: u32 = 256;
/// The most names given addresses: a bound on the table, whatever the guest
/// asks and whatever suffix rules the policy has.
pub const MAX_NAMES: usize = 4096;

/// How long the guest may keep an answer, in seconds.
const TTL: u32 = 300;

/// Whether `addr` is in the range names are given addresses from.
#[must_use]
pub fn is_synthetic(addr: Ipv4Address) -> bool {
    let a = u32::from(addr);
    (BASE..BASE + SIZE).contains(&a)
}

/// The names that have addresses.
#[derive(Debug, Default)]
pub struct Names {
    by_address: BTreeMap<u32, String>,
    by_name: BTreeMap<String, u32>,
}

impl Names {
    /// A table that already has the policy's exact names, so a connection to
    /// an address the guest learned before a snapshot was taken (the table is
    /// not part of one) still means the name it did.
    #[must_use]
    pub fn new(policy: &Policy) -> Self {
        let mut names = Self::default();
        for name in policy.exact_names() {
            names.address(name);
        }
        names
    }

    /// The address of `name`, giving it one if it has none; `None` if the
    /// table is full. An address is a function of the name (a hash, moved on
    /// if another name has it), so a name has the same address in every
    /// session unless names that collide arrive in a different order.
    pub fn address(&mut self, name: &str) -> Option<Ipv4Address> {
        if let Some(&a) = self.by_name.get(name) {
            return Some(Ipv4Address::from(a));
        }
        if self.by_name.len() >= MAX_NAMES {
            return None;
        }
        let usable = SIZE - 2 * MARGIN;
        let mut index = fnv1a(name.as_bytes()) % usable;
        let address = loop {
            let a = BASE + MARGIN + index;
            if !self.by_address.contains_key(&a) {
                break a;
            }
            index = (index + 1) % usable;
        };
        self.by_address.insert(address, name.into());
        self.by_name.insert(name.into(), address);
        Some(Ipv4Address::from(address))
    }

    /// The name that has `addr`, if one does.
    #[must_use]
    pub fn name(&self, addr: Ipv4Address) -> Option<&str> {
        self.by_address.get(&u32::from(addr)).map(String::as_str)
    }
}

fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, &b| {
        (hash ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// DNS response codes.
mod rcode {
    pub const OK: u16 = 0;
    pub const SERVER_FAILURE: u16 = 2;
    pub const NAME_ERROR: u16 = 3;
    pub const NOT_IMPLEMENTED: u16 = 4;
}

const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;

/// A query's question, as far as the stack needs it.
struct Question<'a> {
    /// The question section as it was sent, to echo.
    raw: &'a [u8],
    /// The name, lower-cased, without a trailing dot.
    name: String,
    kind: u16,
    class: u16,
}

fn question(query: &[u8]) -> Option<Question<'_>> {
    let mut at = 12;
    let mut name = String::new();
    loop {
        let len = usize::from(*query.get(at)?);
        at += 1;
        if len == 0 {
            break;
        }
        // Compression has no place in a question; a label is at most 63.
        if len > 63 {
            return None;
        }
        let label = query.get(at..at + len)?;
        at += len;
        if !name.is_empty() {
            name.push('.');
        }
        name.extend(label.iter().map(|b| char::from(b.to_ascii_lowercase())));
        if name.len() > 253 {
            return None;
        }
    }
    let tail = query.get(at..at + 4)?;
    Some(Question {
        raw: &query[12..at + 4],
        name,
        kind: u16::from_be_bytes([tail[0], tail[1]]),
        class: u16::from_be_bytes([tail[2], tail[3]]),
    })
}

/// The response to a DNS query, or `None` for a datagram that is not a query
/// to answer (a response, a runt, a query with other than one question).
///
/// With `relay_up` false every name fails with SERVFAIL, so a guest whose
/// network is off or whose relay is down finds out at once. Otherwise: a name
/// the policy allows gets one A record, and an empty answer for other types
/// (AAAA, say: there is no IPv6, and the guest should use the A record
/// without waiting); a name it does not allow does not exist (NXDOMAIN).
pub fn answer(query: &[u8], policy: &Policy, names: &mut Names, relay_up: bool) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([query[2], query[3]]);
    let counts = |at: usize| u16::from_be_bytes([query[at], query[at + 1]]);
    // Not a query, or not exactly one question: nothing to say.
    if flags & 0x8000 != 0 || counts(4) != 1 {
        return None;
    }
    let question = question(query)?;
    let opcode = (flags >> 11) & 0xf;

    let mut address = None;
    let code = if opcode != 0 {
        rcode::NOT_IMPLEMENTED
    } else if !relay_up {
        rcode::SERVER_FAILURE
    } else if question.class != CLASS_IN {
        rcode::OK
    } else if canonical_name(&question.name).is_none() || !policy.allows_name(&question.name) {
        rcode::NAME_ERROR
    } else if question.kind == TYPE_A {
        address = names.address(&question.name);
        if address.is_some() {
            rcode::OK
        } else {
            rcode::SERVER_FAILURE
        }
    } else {
        rcode::OK
    };

    let mut out = Vec::with_capacity(12 + question.raw.len() + 16);
    out.extend_from_slice(&query[0..2]);
    // A response, the query's opcode and recursion-desired, recursion available.
    let response = 0x8000 | (flags & 0x7800) | (flags & 0x0100) | 0x0080 | code;
    out.extend_from_slice(&response.to_be_bytes());
    out.extend_from_slice(&[0, 1, 0, u8::from(address.is_some()), 0, 0, 0, 0]);
    out.extend_from_slice(question.raw);
    if let Some(address) = address {
        out.extend_from_slice(&[0xc0, 0x0c]); // the name, as a pointer to the question
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&TTL.to_be_bytes());
        out.extend_from_slice(&[0, 4]);
        out.extend_from_slice(&address.octets());
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::vec;

    /// A query for `name` of `kind`, as a resolver sends it.
    pub(crate) fn query(id: u16, name: &str, kind: u16) -> Vec<u8> {
        let mut q = Vec::new();
        q.extend_from_slice(&id.to_be_bytes());
        q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&kind.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes());
        q
    }

    fn rcode_of(response: &[u8]) -> u16 {
        u16::from_be_bytes([response[2], response[3]]) & 0xf
    }

    #[test]
    fn a_listed_name_gets_its_address_and_nothing_else_does() {
        let policy = Policy::production();
        let mut names = Names::new(&policy);
        let response = answer(&query(7, "pypi.org", 1), &policy, &mut names, true).unwrap();
        assert_eq!(&response[0..2], &[0, 7]);
        assert_eq!(rcode_of(&response), 0);
        assert_eq!(response[2] & 0x80, 0x80, "a response");
        assert_eq!(response[7], 1, "one answer");
        let address = Ipv4Address::new(
            response[response.len() - 4],
            response[response.len() - 3],
            response[response.len() - 2],
            response[response.len() - 1],
        );
        assert!(is_synthetic(address));
        assert_eq!(names.name(address), Some("pypi.org"));

        for name in ["example.com", "pypi.org.evil.com", "localhost", "127.0.0.1"] {
            let response = answer(&query(1, name, 1), &policy, &mut names, true).unwrap();
            assert_eq!(rcode_of(&response), 3, "{name}");
            assert_eq!(response[7], 0, "{name}");
        }
    }

    #[test]
    fn case_is_folded_and_aaaa_is_an_empty_answer() {
        let policy = Policy::production();
        let mut names = Names::new(&policy);
        let upper = answer(&query(1, "PyPI.Org", 1), &policy, &mut names, true).unwrap();
        assert_eq!(rcode_of(&upper), 0);
        assert_eq!(upper[7], 1);
        let aaaa = answer(&query(2, "pypi.org", 28), &policy, &mut names, true).unwrap();
        assert_eq!((rcode_of(&aaaa), aaaa[7]), (0, 0));
        let aaaa = answer(&query(3, "example.com", 28), &policy, &mut names, true).unwrap();
        assert_eq!(rcode_of(&aaaa), 3);
    }

    #[test]
    fn with_the_relay_down_a_lookup_fails_at_once() {
        let policy = Policy::production();
        let mut names = Names::new(&policy);
        let response = answer(&query(1, "pypi.org", 1), &policy, &mut names, false).unwrap();
        assert_eq!(rcode_of(&response), 2);
        assert_eq!(response[7], 0);
    }

    #[test]
    fn what_is_not_a_query_is_not_answered() {
        let policy = Policy::production();
        let mut names = Names::new(&policy);
        let mut ask = |q: &[u8]| answer(q, &policy, &mut names, true);
        assert!(ask(&[]).is_none());
        assert!(ask(&[0; 11]).is_none());
        let mut response = query(1, "pypi.org", 1);
        response[2] |= 0x80;
        assert!(ask(&response).is_none(), "a response is not answered");
        let mut two = query(1, "pypi.org", 1);
        two[5] = 2;
        assert!(ask(&two).is_none());
        let mut cut = query(1, "pypi.org", 1);
        cut.truncate(cut.len() - 3);
        assert!(ask(&cut).is_none());
        // A compression pointer in the question.
        let mut pointer = query(1, "pypi.org", 1);
        pointer[12] = 0xc0;
        assert!(ask(&pointer).is_none());
        // A name of labels that never ends.
        let mut long = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for _ in 0..20 {
            long.push(60);
            long.extend_from_slice(&[b'a'; 60]);
        }
        assert!(ask(&long).is_none());
    }

    #[test]
    fn another_opcode_is_not_implemented() {
        let policy = Policy::production();
        let mut names = Names::new(&policy);
        let mut q = query(1, "pypi.org", 1);
        q[2] |= 2 << 3;
        let response = answer(&q, &policy, &mut names, true).unwrap();
        assert_eq!(rcode_of(&response), 4);
    }

    #[test]
    fn addresses_are_stable_distinct_and_in_range() {
        let policy = Policy::production();
        let a = Names::new(&policy);
        let b = Names::new(&policy);
        let mut seen = alloc::collections::BTreeSet::new();
        for name in policy.exact_names() {
            let x = a.by_name[name];
            assert_eq!(x, b.by_name[name], "the same in every session");
            assert!(seen.insert(x), "{name} has its own address");
            assert!(is_synthetic(Ipv4Address::from(x)));
            let low = x - BASE;
            assert!((MARGIN..SIZE - MARGIN).contains(&low));
        }
        assert!(!is_synthetic(Ipv4Address::new(198, 17, 255, 255)));
        assert!(!is_synthetic(Ipv4Address::new(198, 20, 0, 0)));
        assert!(!is_synthetic(Ipv4Address::new(10, 0, 2, 2)));
        assert_eq!(a.name(Ipv4Address::new(10, 0, 2, 2)), None);
    }

    #[test]
    fn colliding_names_are_moved_on_and_the_table_is_bounded() {
        let policy = Policy::empty().with_rule(".example.com", &[443]);
        let mut names = Names::new(&policy);
        let mut all = alloc::collections::BTreeSet::new();
        for i in 0..MAX_NAMES {
            let name = alloc::format!("h{i}.example.com");
            let a = names.address(&name).expect("room");
            assert!(all.insert(a), "no two names share an address");
            assert_eq!(names.name(a), Some(name.as_str()));
        }
        assert_eq!(names.address("one-too-many.example.com"), None);
        // A name that has one still answers.
        assert!(names.address("h0.example.com").is_some());
    }
}
