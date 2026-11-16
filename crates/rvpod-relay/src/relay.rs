//! The relay itself: streams over real sockets.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use rvpod_relay_protocol::{
    INITIAL_CREDIT, MAX_DATA, MAX_STREAMS, Message, Policy, Refusal, VERSION,
};

/// Turns a name and port into the addresses to connect to.
pub type Resolver = dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync;

/// What a relay allows, and how it reaches it.
#[derive(Clone)]
pub struct Config {
    policy: Policy,
    resolver: Arc<Resolver>,
    /// Whether to refuse an address that is not a public one.
    public_only: bool,
    max_streams: u32,
    connect_timeout: Duration,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("policy", &self.policy)
            .field("public_only", &self.public_only)
            .finish_non_exhaustive()
    }
}

impl Config {
    /// The production allow-list, names resolved by the operating system,
    /// and only public addresses connected to.
    #[must_use]
    pub fn production() -> Self {
        Self::with_policy(Policy::production())
    }

    /// As [`Config::production`], with `policy` as the allow-list.
    #[must_use]
    pub fn with_policy(policy: Policy) -> Self {
        Self {
            policy,
            resolver: Arc::new(|name, port| (name, port).to_socket_addrs().map(Iterator::collect)),
            public_only: true,
            max_streams: MAX_STREAMS,
            connect_timeout: Duration::from_secs(10),
        }
    }

    /// Resolves with `resolver` instead, and connects to whatever it says,
    /// loopback included: for tests, which connect to a server of their own.
    #[must_use]
    pub fn with_resolver(
        mut self,
        resolver: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
    ) -> Self {
        self.resolver = Arc::new(resolver);
        self.public_only = false;
        self
    }

    /// Puts back the refusal of non-public addresses that
    /// [`Config::with_resolver`] lifts (for a test of the refusal itself).
    #[must_use]
    pub const fn requiring_public_addresses(mut self) -> Self {
        self.public_only = true;
        self
    }

    /// The most streams at once (at most [`MAX_STREAMS`]).
    #[must_use]
    pub fn with_max_streams(mut self, max: u32) -> Self {
        self.max_streams = max.min(MAX_STREAMS);
        self
    }

    /// The allow-list.
    #[must_use]
    pub const fn policy(&self) -> &Policy {
        &self.policy
    }
}

/// A message that no conforming stack sends. The relay should be dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtocolError;

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a relay message no conforming stack sends")
    }
}

impl std::error::Error for ProtocolError {}

/// Credit to read from a connection: the stack's, spent as the relay reads.
#[derive(Debug)]
struct Credit {
    state: Mutex<(u32, bool)>,
    changed: Condvar,
}

impl Credit {
    fn lock(&self) -> MutexGuard<'_, (u32, bool)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn add(&self, bytes: u32) {
        let mut state = self.lock();
        state.0 = state.0.saturating_add(bytes);
        self.changed.notify_all();
    }

    fn close(&self) {
        self.lock().1 = true;
        self.changed.notify_all();
    }

    /// Waits for credit and takes up to `most` of it; `None` once closed.
    fn take(&self, most: usize) -> Option<usize> {
        let mut state = self.lock();
        loop {
            if state.1 {
                return None;
            }
            if state.0 > 0 {
                let n = most.min(state.0 as usize);
                state.0 -= n as u32;
                return Some(n);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Gives back credit taken for a read that got less.
    fn give_back(&self, bytes: usize) {
        self.lock().0 += bytes as u32;
    }
}

enum ToSocket {
    Data(Vec<u8>),
    Shutdown,
}

/// What the relay holds for a stream.
enum Entry {
    /// Connecting: set to cancel it.
    Connecting(Arc<AtomicBool>),
    Open(Open),
}

struct Open {
    writer: Sender<ToSocket>,
    /// Credit the stack has for sending us data, not yet spent.
    host_credit: Arc<AtomicU32>,
    /// Credit we have for reading and sending the stack data.
    credit: Arc<Credit>,
    socket: TcpStream,
}

struct Inner {
    config: Config,
    streams: Mutex<HashMap<u32, Entry>>,
    /// Every stream number ever used: they are never reused.
    used: Mutex<HashSet<u32>>,
    out: Sender<Vec<u8>>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Inner {
    fn streams(&self) -> MutexGuard<'_, HashMap<u32, Entry>> {
        self.streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn emit(&self, message: &Message) {
        if self.out.send(message.to_bytes()).is_ok() {
            (self.wake)();
        }
    }

    /// Ends a stream for good: closes its socket, which ends its threads.
    fn drop_stream(&self, id: u32) {
        if let Some(Entry::Open(open)) = self.streams().remove(&id) {
            open.credit.close();
            let _ = open.socket.shutdown(Shutdown::Both);
        }
    }

    /// Notes that one direction of a stream is over, and drops it when both are.
    fn finish(&self, id: u32, done: &Mutex<(bool, bool)>, reading: bool) {
        let both = {
            let mut done = done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reading {
                done.0 = true;
            } else {
                done.1 = true;
            }
            done.0 && done.1
        };
        if both {
            self.drop_stream(id);
        }
    }
}

/// The relay for one guest's network.
pub struct Relay {
    inner: Arc<Inner>,
    messages: Receiver<Vec<u8>>,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay")
            .field("streams", &self.inner.streams().len())
            .finish_non_exhaustive()
    }
}

impl Relay {
    /// Starts a relay. Its first message, ready to [`Relay::recv`], is its
    /// `Hello`. `wake` is called, from any thread, after each message the
    /// relay queues.
    pub fn start(config: Config, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (out, messages) = mpsc::channel();
        let inner = Arc::new(Inner {
            config,
            streams: Mutex::new(HashMap::new()),
            used: Mutex::new(HashSet::new()),
            out,
            wake: Box::new(wake),
        });
        inner.emit(&Message::Hello {
            version: VERSION,
            max_streams: inner.config.max_streams,
        });
        Self { inner, messages }
    }

    /// Takes the messages for the stack that are ready.
    #[must_use]
    pub fn recv(&self) -> Vec<Vec<u8>> {
        self.messages.try_iter().collect()
    }

    /// Ends every stream.
    pub fn shutdown(&self) {
        let ids: Vec<u32> = self.inner.streams().keys().copied().collect();
        for id in ids {
            self.cancel(id);
        }
    }

    fn cancel(&self, id: u32) {
        let entry = self.inner.streams().get(&id).map(|e| match e {
            Entry::Connecting(cancel) => Some(Arc::clone(cancel)),
            Entry::Open(_) => None,
        });
        match entry {
            Some(Some(cancel)) => {
                cancel.store(true, Ordering::SeqCst);
                self.inner.streams().remove(&id);
            }
            Some(None) => self.inner.drop_stream(id),
            None => {}
        }
    }

    /// Takes one message from the stack.
    ///
    /// # Errors
    /// [`ProtocolError`] for a message no conforming stack sends: one that
    /// does not decode, or that only a relay sends.
    pub fn send(&self, bytes: &[u8]) -> Result<(), ProtocolError> {
        match Message::decode(bytes).map_err(|_| ProtocolError)? {
            Message::Open { stream, port, name } => self.open(stream, port, name),
            Message::Data { stream, bytes } => {
                let streams = self.inner.streams();
                if let Some(Entry::Open(open)) = streams.get(&stream) {
                    let n = bytes.len() as u32;
                    // The stack may send only what the relay has said it may.
                    let allowed = open
                        .host_credit
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |c| c.checked_sub(n))
                        .is_ok();
                    if allowed {
                        let _ = open.writer.send(ToSocket::Data(bytes));
                    } else {
                        drop(streams);
                        self.reset(stream);
                    }
                }
            }
            Message::Credit { stream, bytes } => {
                if let Some(Entry::Open(open)) = self.inner.streams().get(&stream) {
                    open.credit.add(bytes);
                }
            }
            Message::Shutdown { stream } => {
                if let Some(Entry::Open(open)) = self.inner.streams().get(&stream) {
                    let _ = open.writer.send(ToSocket::Shutdown);
                }
            }
            Message::Reset { stream } => self.cancel(stream),
            Message::Hello { .. } | Message::Opened { .. } | Message::Refused { .. } => {
                return Err(ProtocolError);
            }
        }
        Ok(())
    }

    /// Resets a stream because the stack broke the rules for it.
    fn reset(&self, id: u32) {
        self.cancel(id);
        self.inner.emit(&Message::Reset { stream: id });
    }

    fn open(&self, stream: u32, port: u16, name: String) {
        let refuse = |reason| {
            self.inner.emit(&Message::Refused { stream, reason });
        };
        if !self
            .inner
            .used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(stream)
        {
            return refuse(Refusal::Invalid);
        }
        // The allow-list, on the name and port as the stack asked for them:
        // the stack applied it too, but a relay trusts nothing.
        if !self.inner.config.policy.allows(&name, port) {
            return refuse(Refusal::NotAllowed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut streams = self.inner.streams();
            if streams.len() >= self.inner.config.max_streams as usize {
                drop(streams);
                return refuse(Refusal::Limit);
            }
            streams.insert(stream, Entry::Connecting(Arc::clone(&cancel)));
        }
        let inner = Arc::clone(&self.inner);
        thread::spawn(move || connect(&inner, stream, port, &name, &cancel));
    }
}

/// Connects a stream, on its own thread, then runs its reader and writer.
fn connect(inner: &Arc<Inner>, id: u32, port: u16, name: &str, cancel: &AtomicBool) {
    let socket = resolve_and_connect(&inner.config, name, port);
    let socket = match socket {
        Ok(socket) if !cancel.load(Ordering::SeqCst) => socket,
        Ok(_) => return, // cancelled while connecting: dropped
        Err(_) => {
            if inner.streams().remove(&id).is_some() {
                inner.emit(&Message::Refused {
                    stream: id,
                    reason: Refusal::Unreachable,
                });
            }
            return;
        }
    };
    let _ = socket.set_nodelay(true);
    let (Ok(read_half), Ok(write_half), Ok(keep)) =
        (socket.try_clone(), socket.try_clone(), socket.try_clone())
    else {
        inner.streams().remove(&id);
        inner.emit(&Message::Refused {
            stream: id,
            reason: Refusal::Unreachable,
        });
        return;
    };
    let (writer, commands) = mpsc::channel();
    let credit = Arc::new(Credit {
        state: Mutex::new((INITIAL_CREDIT, false)),
        changed: Condvar::new(),
    });
    let host_credit = Arc::new(AtomicU32::new(INITIAL_CREDIT));
    let done = Arc::new(Mutex::new((false, false)));
    {
        let mut streams = inner.streams();
        // Reset while connecting: the entry is gone.
        if !matches!(streams.get(&id), Some(Entry::Connecting(_))) {
            return;
        }
        streams.insert(
            id,
            Entry::Open(Open {
                writer,
                host_credit: Arc::clone(&host_credit),
                credit: Arc::clone(&credit),
                socket: keep,
            }),
        );
    }
    inner.emit(&Message::Opened { stream: id });

    {
        let (inner, done) = (Arc::clone(inner), Arc::clone(&done));
        thread::spawn(move || read_loop(&inner, id, read_half, &credit, &done));
    }
    {
        let inner = Arc::clone(inner);
        thread::spawn(move || write_loop(&inner, id, write_half, &commands, &host_credit, &done));
    }
}

fn resolve_and_connect(config: &Config, name: &str, port: u16) -> io::Result<TcpStream> {
    let addresses = (config.resolver)(name, port)?;
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the name has no address");
    for address in addresses {
        if config.public_only && !is_public(address.ip()) {
            last = io::Error::new(io::ErrorKind::PermissionDenied, "not a public address");
            continue;
        }
        match TcpStream::connect_timeout(&address, config.connect_timeout) {
            Ok(socket) => return Ok(socket),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Whether `ip` is one the open internet could have given a server: not
/// loopback, private, link-local, shared, multicast, documentation or
/// unspecified.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1])) // shared address space
                || (o[0] == 198 && (18..20).contains(&o[1])) // benchmarking: the guest's own names
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            // An IPv4-mapped address is judged as the IPv4 address it holds.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80) // link local
        }
    }
}

/// Reads the connection and sends the stack what it says, as far as the
/// stack has given credit.
fn read_loop(
    inner: &Inner,
    id: u32,
    mut socket: TcpStream,
    credit: &Credit,
    done: &Mutex<(bool, bool)>,
) {
    let mut buffer = vec![0u8; MAX_DATA];
    loop {
        let Some(n) = credit.take(MAX_DATA) else {
            return; // the stream was dropped
        };
        match socket.read(&mut buffer[..n]) {
            Ok(0) => {
                credit.give_back(n);
                // An end of file that we caused (a reset, which removes the
                // stream and then shuts its socket down) is not the far end
                // closing: saying `Shutdown` for it would put a half-close
                // ahead of the `Reset` the stack is about to be sent.
                if inner.streams().contains_key(&id) {
                    inner.emit(&Message::Shutdown { stream: id });
                }
                inner.finish(id, done, true);
                return;
            }
            Ok(read) => {
                credit.give_back(n - read);
                inner.emit(&Message::Data {
                    stream: id,
                    bytes: buffer[..read].to_vec(),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => credit.give_back(n),
            Err(_) => {
                // Dropped by us (a reset or both ends done) is silent; a
                // connection that failed is a reset for the stack.
                if inner.streams().contains_key(&id) {
                    inner.drop_stream(id);
                    inner.emit(&Message::Reset { stream: id });
                }
                return;
            }
        }
    }
}

/// Writes what the stack sends, and says how much the connection took.
fn write_loop(
    inner: &Inner,
    id: u32,
    mut socket: TcpStream,
    commands: &Receiver<ToSocket>,
    host_credit: &AtomicU32,
    done: &Mutex<(bool, bool)>,
) {
    while let Ok(command) = commands.recv() {
        match command {
            ToSocket::Data(bytes) => {
                if socket.write_all(&bytes).is_err() {
                    if inner.streams().contains_key(&id) {
                        inner.drop_stream(id);
                        inner.emit(&Message::Reset { stream: id });
                    }
                    return;
                }
                let n = bytes.len() as u32;
                host_credit.fetch_add(n, Ordering::SeqCst);
                inner.emit(&Message::Credit {
                    stream: id,
                    bytes: n,
                });
            }
            ToSocket::Shutdown => {
                let _ = socket.shutdown(Shutdown::Write);
                inner.finish(id, done, false);
                return;
            }
        }
    }
}

// Threads and sockets: not on wasm (the relay is a host-only tool there, as it compiles but cannot run).
#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_public() {
        let public = [
            "1.1.1.1",
            "151.101.0.223",
            "140.82.112.3",
            "2606:4700::1111",
        ];
        let not = [
            "127.0.0.1",
            "127.1.2.3",
            "10.0.2.2",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "198.18.0.10",
            "198.19.255.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
        ];
        for ip in public {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in not {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
