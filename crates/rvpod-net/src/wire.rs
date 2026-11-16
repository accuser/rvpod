//! The Ethernet side: frames to and from the guest, and which of them the
//! stack looks at.
//!
//! [`Wire`] is the smoltcp device. The stack gets only what [`admit`] lets
//! through: the guest is a program that may send anything, and what the stack
//! answers is a small, fixed set (ARP for the gateway, ICMP echo to it, DNS to
//! it, TCP to anywhere, which only a synthetic address with an allowed port
//! gets a connection from, and a reset otherwise).

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use smoltcp::wire::Ipv4Address;

/// The gateway: the stack's own address, which is also the DNS server.
pub const GATEWAY_IP: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);
/// The guest's address, configured statically by init.
pub const GUEST_IP: Ipv4Address = Ipv4Address::new(10, 0, 2, 15);
/// The prefix length of the guest's network.
pub const PREFIX: u8 = 24;
/// The gateway's hardware address (locally administered, unicast).
pub const GATEWAY_MAC: [u8; 6] = [0x02, 0x72, 0x76, 0x70, 0x6f, 0x01];
/// The guest's hardware address.
pub const GUEST_MAC: [u8; 6] = [0x02, 0x72, 0x76, 0x70, 0x6f, 0x02];

/// The most frames waiting for the guest. The stack stops sending when it is
/// reached, and resumes when the guest takes some.
pub const TO_GUEST_LIMIT: usize = 256;
/// The most frames waiting for the stack.
pub const FROM_GUEST_LIMIT: usize = 512;

const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

/// The frames between the guest and the stack.
#[derive(Debug, Default)]
pub struct Wire {
    pub from_guest: VecDeque<Vec<u8>>,
    pub to_guest: VecDeque<Vec<u8>>,
}

#[derive(Debug)]
pub struct Rx(Vec<u8>);
#[derive(Debug)]
pub struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _now: Instant) -> Option<(Rx, Tx<'_>)> {
        // Do not take a frame the stack could not answer.
        if self.to_guest.len() >= TO_GUEST_LIMIT {
            return None;
        }
        let frame = self.from_guest.pop_front()?;
        Some((Rx(frame), Tx(&mut self.to_guest)))
    }

    fn transmit(&mut self, _now: Instant) -> Option<Tx<'_>> {
        if self.to_guest.len() < TO_GUEST_LIMIT {
            Some(Tx(&mut self.to_guest))
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        // An Ethernet header and a 1500-byte payload.
        caps.max_transmission_unit = 1514;
        caps
    }
}

/// What a frame from the guest is, for the stack's purposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admitted {
    /// Hand it to the stack.
    Pass,
    /// A TCP segment to `dst:port` that starts a connection (a SYN without an
    /// ACK): the stack may want a listener for it first.
    Syn {
        src_port: u16,
        dst: Ipv4Address,
        dst_port: u16,
    },
    /// Drop it.
    Drop,
}

fn be16(frame: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([frame[at], frame[at + 1]])
}

fn ipv4(frame: &[u8], at: usize) -> Ipv4Address {
    Ipv4Address::new(frame[at], frame[at + 1], frame[at + 2], frame[at + 3])
}

/// Decides what to do with a frame from the guest. Strict about the shape
/// and about who it is from and to, so the stack's own parsing sees only
/// frames of the kinds it is meant to serve.
#[must_use]
pub fn admit(frame: &[u8]) -> Admitted {
    // An Ethernet header, from the guest's own hardware address.
    if frame.len() < 14 || frame[6..12] != GUEST_MAC {
        return Admitted::Drop;
    }
    // Unicast to the gateway, or broadcast (ARP asks that way).
    let to = &frame[0..6];
    if to != GATEWAY_MAC && to != [0xff; 6] {
        return Admitted::Drop;
    }
    match be16(frame, 12) {
        ETHERTYPE_ARP => {
            // An Ethernet/IPv4 request or reply about the gateway or from the
            // guest, nothing else.
            if frame.len() < 42 || be16(frame, 14) != 1 || be16(frame, 16) != ETHERTYPE_IPV4 {
                return Admitted::Drop;
            }
            let (sender, target) = (ipv4(frame, 28), ipv4(frame, 38));
            let from_guest = sender == GUEST_IP || sender == Ipv4Address::UNSPECIFIED;
            // (A probe for the guest's own address must not be answered, as
            // AnyIP would have the stack do.)
            if from_guest && target == GATEWAY_IP {
                Admitted::Pass
            } else {
                Admitted::Drop
            }
        }
        ETHERTYPE_IPV4 => admit_ipv4(frame),
        _ => Admitted::Drop,
    }
}

fn admit_ipv4(frame: &[u8]) -> Admitted {
    let ip = &frame[14..];
    if ip.len() < 20 || ip[0] >> 4 != 4 {
        return Admitted::Drop;
    }
    let header = usize::from(ip[0] & 0xf) * 4;
    let total = usize::from(be16(ip, 2));
    // Fragments are not reassembled: a fragment is dropped, and TCP's own
    // segment size keeps the guest from needing any.
    let fragment = be16(ip, 6) & 0x3fff != 0;
    if header < 20 || total < header || total > ip.len() || fragment {
        return Admitted::Drop;
    }
    let (src, dst) = (ipv4(ip, 12), ipv4(ip, 16));
    if src != GUEST_IP {
        return Admitted::Drop;
    }
    let payload = &ip[header..total];
    match ip[9] {
        PROTO_ICMP => {
            if dst == GATEWAY_IP {
                Admitted::Pass
            } else {
                Admitted::Drop
            }
        }
        PROTO_UDP => {
            // Only DNS, to the gateway.
            if dst == GATEWAY_IP && payload.len() >= 8 && be16(payload, 2) == 53 {
                Admitted::Pass
            } else {
                Admitted::Drop
            }
        }
        PROTO_TCP => {
            if payload.len() < 20 {
                return Admitted::Drop;
            }
            let flags = payload[13];
            let (syn, ack, rst) = (flags & 0x02 != 0, flags & 0x10 != 0, flags & 0x04 != 0);
            if syn && !ack && !rst {
                Admitted::Syn {
                    src_port: be16(payload, 0),
                    dst,
                    dst_port: be16(payload, 2),
                }
            } else {
                Admitted::Pass
            }
        }
        _ => Admitted::Drop,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An Ethernet frame from the guest to the gateway carrying an IPv4
    /// packet of `protocol` and `payload` to `dst`, with a valid header.
    pub(crate) fn ipv4_frame(protocol: u8, dst: Ipv4Address, payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&GATEWAY_MAC);
        f.extend_from_slice(&GUEST_MAC);
        f.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let total = 20 + payload.len();
        f.extend_from_slice(&[0x45, 0]);
        f.extend_from_slice(&(total as u16).to_be_bytes());
        f.extend_from_slice(&[0, 0, 0x40, 0, 64, protocol, 0, 0]);
        f.extend_from_slice(&GUEST_IP.octets());
        f.extend_from_slice(&dst.octets());
        let sum = checksum(&f[14..34]);
        f[24..26].copy_from_slice(&sum.to_be_bytes());
        f.extend_from_slice(payload);
        f
    }

    /// The Internet checksum of `data`.
    pub(crate) fn checksum(data: &[u8]) -> u16 {
        let mut sum = 0u32;
        for pair in data.chunks(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn tcp(src: u16, dst: u16, flags: u8) -> Vec<u8> {
        let mut t = vec![0; 20];
        t[0..2].copy_from_slice(&src.to_be_bytes());
        t[2..4].copy_from_slice(&dst.to_be_bytes());
        t[12] = 5 << 4;
        t[13] = flags;
        t
    }

    #[test]
    fn a_syn_is_recognised_and_other_segments_pass() {
        let dst = Ipv4Address::new(198, 18, 1, 1);
        let syn = ipv4_frame(PROTO_TCP, dst, &tcp(4000, 443, 0x02));
        assert_eq!(
            admit(&syn),
            Admitted::Syn {
                src_port: 4000,
                dst,
                dst_port: 443
            }
        );
        for flags in [0x12, 0x10, 0x18, 0x11, 0x04, 0x14] {
            let segment = ipv4_frame(PROTO_TCP, dst, &tcp(4000, 443, flags));
            assert_eq!(admit(&segment), Admitted::Pass, "{flags:#x}");
        }
        // SYN with RST is not a connection attempt either.
        let both = ipv4_frame(PROTO_TCP, dst, &tcp(4000, 443, 0x06));
        assert_eq!(admit(&both), Admitted::Pass);
    }

    #[test]
    fn only_dns_and_ping_to_the_gateway_pass() {
        let udp = |dport: u16| {
            let mut u = vec![0; 12];
            u[0..2].copy_from_slice(&5000u16.to_be_bytes());
            u[2..4].copy_from_slice(&dport.to_be_bytes());
            u[4..6].copy_from_slice(&12u16.to_be_bytes());
            u
        };
        assert_eq!(
            admit(&ipv4_frame(PROTO_UDP, GATEWAY_IP, &udp(53))),
            Admitted::Pass
        );
        assert_eq!(
            admit(&ipv4_frame(PROTO_UDP, GATEWAY_IP, &udp(123))),
            Admitted::Drop
        );
        let elsewhere = Ipv4Address::new(8, 8, 8, 8);
        assert_eq!(
            admit(&ipv4_frame(PROTO_UDP, elsewhere, &udp(53))),
            Admitted::Drop
        );
        let echo = [8, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            admit(&ipv4_frame(PROTO_ICMP, GATEWAY_IP, &echo)),
            Admitted::Pass
        );
        assert_eq!(
            admit(&ipv4_frame(PROTO_ICMP, elsewhere, &echo)),
            Admitted::Drop
        );
        assert_eq!(admit(&ipv4_frame(47, GATEWAY_IP, &echo)), Admitted::Drop);
    }

    #[test]
    fn a_frame_that_is_not_the_guests_or_is_malformed_is_dropped() {
        let dst = Ipv4Address::new(198, 18, 1, 1);
        let good = ipv4_frame(PROTO_TCP, dst, &tcp(1, 443, 0x02));
        assert_ne!(admit(&good), Admitted::Drop);
        // Another source address (spoofed), source hardware address, or
        // destination hardware address.
        let mut spoofed = good.clone();
        spoofed[26..30].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(admit(&spoofed), Admitted::Drop);
        let mut mac = good.clone();
        mac[6] ^= 1;
        assert_eq!(admit(&mac), Admitted::Drop);
        let mut to = good.clone();
        to[0] ^= 1;
        assert_eq!(admit(&to), Admitted::Drop);
        // Runts, a bad version, a length longer than the frame, a fragment.
        assert_eq!(admit(&good[..13]), Admitted::Drop);
        assert_eq!(admit(&good[..30]), Admitted::Drop);
        assert_eq!(admit(&good[..good.len() - 1]), Admitted::Drop);
        let mut v6 = good.clone();
        v6[14] = 0x65;
        assert_eq!(admit(&v6), Admitted::Drop);
        let mut fragment = good.clone();
        fragment[14 + 6] = 0x20; // more fragments
        assert_eq!(admit(&fragment), Admitted::Drop);
        let mut ihl = good.clone();
        ihl[14] = 0x44;
        assert_eq!(admit(&ihl), Admitted::Drop);
        // IPv6 and unknown ethertypes.
        let mut other = good.clone();
        other[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
        assert_eq!(admit(&other), Admitted::Drop);
    }

    #[test]
    fn arp_is_for_the_gateway_from_the_guest() {
        let arp = |sender: Ipv4Address, target: Ipv4Address| {
            let mut f = Vec::new();
            f.extend_from_slice(&[0xff; 6]);
            f.extend_from_slice(&GUEST_MAC);
            f.extend_from_slice(&ETHERTYPE_ARP.to_be_bytes());
            f.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
            f.extend_from_slice(&GUEST_MAC);
            f.extend_from_slice(&sender.octets());
            f.extend_from_slice(&[0; 6]);
            f.extend_from_slice(&target.octets());
            f
        };
        assert_eq!(admit(&arp(GUEST_IP, GATEWAY_IP)), Admitted::Pass);
        assert_eq!(
            admit(&arp(Ipv4Address::UNSPECIFIED, GATEWAY_IP)),
            Admitted::Pass
        );
        assert_eq!(
            admit(&arp(Ipv4Address::UNSPECIFIED, GUEST_IP)),
            Admitted::Drop
        );
        assert_eq!(
            admit(&arp(GUEST_IP, Ipv4Address::new(10, 0, 2, 99))),
            Admitted::Drop
        );
        assert_eq!(
            admit(&arp(Ipv4Address::new(10, 0, 2, 99), GATEWAY_IP)),
            Admitted::Drop
        );
    }
}
