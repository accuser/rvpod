//! The host's network for the guest.
//!
//! The guest has an Ethernet interface (virtio-net) and nothing on the other
//! end of it but this crate. [`NetStack`] is a TCP/IP stack (smoltcp) that
//! answers the guest's ARP, pings and DNS itself, ends its TCP connections,
//! and carries what they say over a relay (`rvpod-relay-protocol`): in the
//! browser a Worker that opens the real connections, natively a thread that
//! does. The stack decides nothing about what the guest may reach beyond the
//! allow-list ([`rvpod_relay_protocol::Policy`]); the relay checks it again.
//!
//! # The guest's network
//!
//! | | |
//! | --- | --- |
//! | Guest | 10.0.2.15/24, `eth0`, hardware address `02:72:76:70:6f:02` |
//! | Gateway and DNS server | 10.0.2.2, `02:72:76:70:6f:01` |
//! | Names | an allow-listed name resolves to an address in 198.18.0.0/15 that stands for it |
//!
//! The guest is configured statically (by `guest/init`): there is no DHCP.
//! There is no IPv6. A TCP connection to a synthetic address on an allowed
//! port is a connection to the name; any other TCP connection is reset at
//! once, and any other UDP, ICMP or other traffic is dropped.
//!
//! # Time
//!
//! The stack runs on the host's clock in milliseconds ([`NetStack::poll`]),
//! not the guest's: TCP retransmission is the host's concern.
//!
//! # After a snapshot is restored
//!
//! A stack is not part of a snapshot. A restored guest carries on with the
//! connections it had; the host's new stack knows none of them and answers
//! their segments with resets, so the guest's connections fail and it opens
//! new ones. Its interface, address and routes are in the restored RAM, and
//! its idea of the gateway's hardware address is the same fixed one, so it
//! needs nothing else: a name looked up before the snapshot still means the
//! same name (see [`dns::Names`]).

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod dns;
mod stack;
pub mod wire;

#[cfg(test)]
mod tests;

use rvpod_machine::Machine;

pub use stack::{NetStack, RelayError, RelayState, Stats};
pub use wire::{GATEWAY_IP, GATEWAY_MAC, GUEST_IP, GUEST_MAC, PREFIX};

/// Moves frames between a machine's network interface and a stack, and runs
/// the stack: what the host does between slices of the guest. Returns whether
/// any frame moved either way, so a host knows the guest may have work.
pub fn pump(stack: &mut NetStack, machine: &mut Machine, now_ms: u64) -> bool {
    let mut moved = false;
    for frame in machine.net_transmitted() {
        stack.guest_frame(frame);
        moved = true;
    }
    stack.poll(now_ms);
    while stack.has_guest_frames() && machine.net_receive_room() > 0 {
        let Some(frame) = stack.next_guest_frame() else {
            break;
        };
        // A frame the device would not take (it checks its length) is dropped.
        machine.net_receive(frame);
        moved = true;
    }
    moved
}
