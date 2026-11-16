//! The native relay: what the Worker is in the browser.
//!
//! [`Relay`] speaks the relay protocol (`rvpod-relay-protocol`) from the relay's
//! end. It takes messages from a network stack, and turns each `Open` into a
//! real TCP connection, with threads: one connects, one reads and one writes
//! for each stream. It applies the same allow-list, by name and port, and does
//! its own name resolution, so a guest can reach exactly what the browser's
//! relay would let it (minus the Worker's limits on bytes and rate, which are
//! about an anonymous public service; a developer's machine has no need of
//! them). Its flow control is the protocol's: it reads from a connection only
//! while the stack has given it credit, and tells the stack how much it has
//! written.
//!
//! [`Config::production`] resolves names through the operating system and
//! refuses an answer that is not a public address (loopback, private, link
//! local and the like), so an allowed name that resolves to a machine on the
//! developer's own network is not a way to it. Tests that must connect to a
//! local server give [`Config::with_resolver`] a resolver of their own, which
//! also lifts that refusal, and add the test's name to the policy.
//!
//! [`HostNet`] ties a [`NetStack`] to a machine and a relay: what a host
//! calls between slices of the guest.

mod relay;

pub use relay::{Config, ProtocolError, Relay, Resolver};

use std::time::{Duration, Instant};

use rvpod_machine::Machine;
use rvpod_net::{NetStack, RelayState};

/// A guest's network, host side: the stack, and the relay it talks to.
pub struct HostNet {
    stack: NetStack,
    relay: Option<Relay>,
    started: Instant,
}

impl std::fmt::Debug for HostNet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostNet")
            .field("stack", &self.stack)
            .finish_non_exhaustive()
    }
}

impl HostNet {
    /// A network whose relay opens connections as `config` allows. `wake` is
    /// called, from the relay's threads, whenever something has arrived for the
    /// stack, so a host that is waiting for the guest can stop.
    pub fn new(config: Config, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let policy = config.policy().clone();
        let started = Instant::now();
        let mut stack = NetStack::new(policy, seed(), 0);
        let relay = Relay::start(config, wake);
        stack.relay_connecting();
        Self {
            stack,
            relay: Some(relay),
            started,
        }
    }

    /// A network with no relay: lookups fail and connections are refused at
    /// once, as in a browser with networking off. The guest's interface is
    /// still there.
    #[must_use]
    pub fn offline() -> Self {
        Self {
            stack: NetStack::new(rvpod_relay_protocol::Policy::empty(), seed(), 0),
            relay: None,
            started: Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The stack.
    #[must_use]
    pub const fn stack(&self) -> &NetStack {
        &self.stack
    }

    /// Moves what has arrived from the relay and from the guest along, and
    /// what the stack has to say to each, to each.
    pub fn pump(&mut self, machine: &mut Machine) {
        if let Some(relay) = &self.relay {
            for message in relay.recv() {
                if let Err(e) = self.stack.relay_message(&message) {
                    eprintln!("rvpod: the network relay broke the protocol: {e}");
                    relay.shutdown();
                    break;
                }
            }
        }
        let now = self.now_ms();
        rvpod_net::pump(&mut self.stack, machine, now);
        if let Some(relay) = &self.relay {
            if self.stack.relay_state() == RelayState::Down {
                return;
            }
            for message in self.stack.take_relay_messages() {
                if relay.send(&message).is_err() {
                    eprintln!("rvpod: the stack broke the relay protocol");
                    relay.shutdown();
                    self.stack.relay_closed();
                    return;
                }
            }
        }
    }

    /// How long the host may wait for the guest before the stack needs
    /// another [`HostNet::pump`] (a TCP timer, say).
    pub fn poll_delay(&mut self) -> Option<Duration> {
        let now = self.now_ms();
        self.stack.poll_delay(now).map(Duration::from_millis)
    }
}

/// A seed that differs from run to run.
fn seed() -> u64 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    hasher.finish()
}
