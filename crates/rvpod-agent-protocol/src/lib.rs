//! The wire protocol between the host and the rvpod guest agent.
//!
//! The agent listens on a virtio-console port. Each message, in either
//! direction, is a frame: the four bytes [`MAGIC`], a little-endian `u32`
//! payload length, then the payload. A payload starts with a one-byte
//! message type and a `u32` request ID, which a response echoes so the host
//! can match it to its request. Strings and byte strings are a `u32` length
//! then the bytes.
//!
//! # Starting a session
//!
//! The agent sends [`Response::Ready`] once its port is set up, and a host
//! sends nothing before it: until then the guest's terminal may still echo
//! or rewrite bytes. Anything that arrives before `Ready` (or between
//! frames) is not a frame, and a [`Deframer`] skips it by searching for the
//! next [`MAGIC`]. A corrupt or oversized frame header is skipped the same
//! way, so one bad frame never ends the session.
//!
//! # Requests
//!
//! Version 1 serves one request at a time:
//!
//! | Request | Response |
//! | --- | --- |
//! | [`Request::Ping`] | [`Response::Pong`] with the agent's version |
//! | [`Request::Run`] a command | [`Response::Exited`] with its status and output |
//! | [`Request::Reseed`] fresh random bytes | [`Response::Reseeded`] saying how they were used |
//! | [`Request::Shutdown`] | [`Response::ShuttingDown`], then the guest powers off |
//!
//! Any request the agent cannot carry out gets [`Response::Error`]. Request
//! ID 0 is reserved: `Ready` uses it, and so does an `Error` answering a
//! payload too short to hold an ID. Hosts number their requests from 1.

#![no_std]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

/// The protocol version this crate speaks.
pub const VERSION: u32 = 1;

/// Marks the start of every frame.
pub const MAGIC: [u8; 4] = *b"RVPA";

/// The largest payload either side accepts. A frame header announcing more
/// is treated as corrupt and skipped.
pub const MAX_PAYLOAD: u32 = 16 << 20;

/// The most bytes of each of a command's standard output and standard error
/// the agent returns; the rest is read and discarded, and the response says
/// so ([`Response::Exited::truncated`]).
pub const OUTPUT_LIMIT: usize = 1 << 20;

/// The fewest bytes a [`Request::Reseed`] may carry: 256 bits, the strength
/// the kernel wants before it treats its generator as seeded.
pub const RESEED_MIN: usize = 32;

/// The most bytes a [`Request::Reseed`] may carry (the kernel's pool is 4096
/// bits, so more could not be credited anyway).
pub const RESEED_MAX: usize = 512;

// An Exited response (two capped streams plus fields) always fits a frame.
const _: () = assert!(2 * OUTPUT_LIMIT + 64 <= MAX_PAYLOAD as usize);

/// The request ID reserved for messages that answer no request.
pub const NO_ID: u32 = 0;

/// A request from the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Is the agent there? Answered with [`Response::Pong`].
    Ping { id: u32 },
    /// Runs `argv[0]` with the remaining arguments, without a shell, and
    /// waits for it. Standard input is empty. If `timeout_ms` is not zero
    /// and the command is still running after that many milliseconds, the
    /// agent kills it.
    Run {
        id: u32,
        argv: Vec<String>,
        timeout_ms: u32,
    },
    /// Mixes `entropy`, fresh bytes from the host's random-number generator
    /// ([`RESEED_MIN`] to [`RESEED_MAX`] of them), into the guest kernel's
    /// generator and makes it reseed now.
    ///
    /// A host sends this straight after restoring a snapshot, before it
    /// sends anything else: every guest restored from one snapshot starts
    /// with the same kernel random state, and this is what makes them
    /// differ. The agent credits the bytes as entropy and forces a reseed
    /// where the kernel allows it (`RNDADDENTROPY`, `RNDRESEEDCRNG`), and
    /// otherwise writes them to `/dev/urandom`, which mixes them in without
    /// credit; [`Response::Reseeded`] says which happened.
    Reseed { id: u32, entropy: Vec<u8> },
    /// Syncs the disks and powers the guest off.
    Shutdown { id: u32 },
}

/// A message from the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    /// Sent once, unprompted, when the agent is listening.
    Ready {
        version: u32,
    },
    Pong {
        id: u32,
        version: u32,
    },
    /// The command ran: its exit status (or 128 + signal number if a signal
    /// ended it), and what it wrote to standard output and error, each cut
    /// to [`OUTPUT_LIMIT`].
    Exited {
        id: u32,
        status: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        /// Some output was cut off at [`OUTPUT_LIMIT`].
        truncated: bool,
        /// The command ran past its timeout and was killed.
        timed_out: bool,
    },
    /// The entropy of a [`Request::Reseed`] is in the kernel's pool.
    Reseeded {
        id: u32,
        /// The kernel credited the bytes as entropy (`RNDADDENTROPY`),
        /// rather than only mixing them in by a write to `/dev/urandom`.
        credited: bool,
        /// The kernel's generator was made to reseed from the pool now
        /// (`RNDRESEEDCRNG`) instead of at its next scheduled time.
        reseeded: bool,
    },
    ShuttingDown {
        id: u32,
    },
    /// The request could not be carried out (for example, the command does
    /// not exist, or the request was malformed).
    Error {
        id: u32,
        message: String,
    },
}

const PING: u8 = 1;
const RUN: u8 = 2;
const SHUTDOWN: u8 = 3;
const RESEED: u8 = 4;
const READY: u8 = 0x80;
const PONG: u8 = 0x81;
const EXITED: u8 = 0x82;
const SHUTTING_DOWN: u8 = 0x83;
const RESEEDED: u8 = 0x84;
const ERROR: u8 = 0xff;

/// Why a payload could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The payload ended early.
    Truncated,
    /// An unknown message type.
    UnknownType(u8),
    /// A string was not UTF-8.
    NotUtf8,
    /// Bytes were left over after the message.
    TrailingBytes,
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Truncated => f.write_str("message truncated"),
            Self::UnknownType(t) => write!(f, "unknown message type {t:#04x}"),
            Self::NotUtf8 => f.write_str("string is not UTF-8"),
            Self::TrailingBytes => f.write_str("bytes left over after the message"),
        }
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn new(kind: u8, id: u32) -> Self {
        let mut w = Self(Vec::new());
        w.0.push(kind);
        w.u32(id);
        w
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.0.len() < n {
            return Err(DecodeError::Truncated);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn bool(&mut self) -> Result<bool, DecodeError> {
        Ok(self.u8()? != 0)
    }
    fn bytes(&mut self) -> Result<Vec<u8>, DecodeError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    fn string(&mut self) -> Result<String, DecodeError> {
        String::from_utf8(self.bytes()?).map_err(|_| DecodeError::NotUtf8)
    }
    fn finish(&self) -> Result<(), DecodeError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes)
        }
    }
}

/// The request ID in a payload that may not decode, or [`NO_ID`] if the
/// payload is too short to hold one, so even a malformed request can be
/// answered with its own ID.
#[must_use]
pub fn id_of(payload: &[u8]) -> u32 {
    match payload.get(1..5) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => NO_ID,
    }
}

impl Request {
    /// The request's ID.
    #[must_use]
    pub const fn id(&self) -> u32 {
        match self {
            Self::Ping { id }
            | Self::Run { id, .. }
            | Self::Reseed { id, .. }
            | Self::Shutdown { id } => *id,
        }
    }

    /// The request as a payload (without the frame header).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Ping { id } => Writer::new(PING, *id).0,
            Self::Run {
                id,
                argv,
                timeout_ms,
            } => {
                let mut w = Writer::new(RUN, *id);
                w.u32(*timeout_ms);
                w.u32(argv.len() as u32);
                for arg in argv {
                    w.bytes(arg.as_bytes());
                }
                w.0
            }
            Self::Reseed { id, entropy } => {
                let mut w = Writer::new(RESEED, *id);
                w.bytes(entropy);
                w.0
            }
            Self::Shutdown { id } => Writer::new(SHUTDOWN, *id).0,
        }
    }

    /// Decodes a payload.
    ///
    /// # Errors
    /// If the payload is not a well-formed request.
    pub fn decode(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader(payload);
        let kind = r.u8()?;
        let id = r.u32()?;
        let request = match kind {
            PING => Self::Ping { id },
            RUN => {
                let timeout_ms = r.u32()?;
                let count = r.u32()?;
                let mut argv = Vec::new();
                for _ in 0..count {
                    argv.push(r.string()?);
                }
                Self::Run {
                    id,
                    argv,
                    timeout_ms,
                }
            }
            RESEED => Self::Reseed {
                id,
                entropy: r.bytes()?,
            },
            SHUTDOWN => Self::Shutdown { id },
            other => return Err(DecodeError::UnknownType(other)),
        };
        r.finish()?;
        Ok(request)
    }
}

impl Response {
    /// The ID of the request this answers ([`NO_ID`] for `Ready`).
    #[must_use]
    pub const fn id(&self) -> u32 {
        match self {
            Self::Ready { .. } => NO_ID,
            Self::Pong { id, .. }
            | Self::Exited { id, .. }
            | Self::Reseeded { id, .. }
            | Self::ShuttingDown { id }
            | Self::Error { id, .. } => *id,
        }
    }

    /// The response as a payload (without the frame header).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Ready { version } => {
                let mut w = Writer::new(READY, NO_ID);
                w.u32(*version);
                w.0
            }
            Self::Pong { id, version } => {
                let mut w = Writer::new(PONG, *id);
                w.u32(*version);
                w.0
            }
            Self::Exited {
                id,
                status,
                stdout,
                stderr,
                truncated,
                timed_out,
            } => {
                let mut w = Writer::new(EXITED, *id);
                w.u32(*status as u32);
                w.bool(*truncated);
                w.bool(*timed_out);
                w.bytes(stdout);
                w.bytes(stderr);
                w.0
            }
            Self::Reseeded {
                id,
                credited,
                reseeded,
            } => {
                let mut w = Writer::new(RESEEDED, *id);
                w.bool(*credited);
                w.bool(*reseeded);
                w.0
            }
            Self::ShuttingDown { id } => Writer::new(SHUTTING_DOWN, *id).0,
            Self::Error { id, message } => {
                let mut w = Writer::new(ERROR, *id);
                w.bytes(message.as_bytes());
                w.0
            }
        }
    }

    /// Decodes a payload.
    ///
    /// # Errors
    /// If the payload is not a well-formed response.
    pub fn decode(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader(payload);
        let kind = r.u8()?;
        let id = r.u32()?;
        let response = match kind {
            READY => Self::Ready { version: r.u32()? },
            PONG => Self::Pong {
                id,
                version: r.u32()?,
            },
            EXITED => {
                let status = r.u32()? as i32;
                let truncated = r.bool()?;
                let timed_out = r.bool()?;
                Self::Exited {
                    id,
                    status,
                    stdout: r.bytes()?,
                    stderr: r.bytes()?,
                    truncated,
                    timed_out,
                }
            }
            RESEEDED => Self::Reseeded {
                id,
                credited: r.bool()?,
                reseeded: r.bool()?,
            },
            SHUTTING_DOWN => Self::ShuttingDown { id },
            ERROR => Self::Error {
                id,
                message: r.string()?,
            },
            other => return Err(DecodeError::UnknownType(other)),
        };
        r.finish()?;
        Ok(response)
    }
}

/// Wraps a payload in a frame.
#[must_use]
pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Reassembles frames from a byte stream that may arrive in pieces, skipping
/// anything that is not a frame.
#[derive(Debug, Default)]
pub struct Deframer {
    buffer: Vec<u8>,
    /// Payloads of frames that were whole when their session ended, and have
    /// not been asked for yet.
    finished: VecDeque<Vec<u8>>,
    skipped: u64,
}

impl Deframer {
    /// Adds bytes from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// How many bytes have been skipped as not part of any frame: stray
    /// output before `Ready`, or a corrupt header.
    #[must_use]
    pub const fn skipped(&self) -> u64 {
        self.skipped
    }

    fn skip(&mut self, n: usize) {
        self.buffer.drain(..n);
        self.skipped += n as u64;
    }

    /// Adds `bytes`, which may span console sessions: `session_starts` are the
    /// offsets in `bytes` at which a new session began (as the device's
    /// `Console::take_session_output` reports them), in ascending order.
    /// At each the old session is ended with [`Deframer::end_session`].
    pub fn push_sessions(&mut self, bytes: &[u8], session_starts: &[usize]) {
        let mut from = 0;
        for &start in session_starts {
            let start = start.min(bytes.len());
            self.push(&bytes[from..start]);
            self.end_session();
            from = start;
        }
        self.push(&bytes[from..]);
    }

    /// The stream's session has ended (the guest was reset): the frames that
    /// are whole stay available, and a frame cut short is dropped. Without
    /// this the head of a half-sent frame, with its magic and length, would
    /// swallow the first bytes of the next session's `Ready` as its tail.
    pub fn end_session(&mut self) {
        while let Some(payload) = self.parse() {
            self.finished.push_back(payload);
        }
        self.skip(self.buffer.len());
    }

    /// The next complete payload, if one has arrived.
    pub fn next_payload(&mut self) -> Option<Vec<u8>> {
        if let Some(payload) = self.finished.pop_front() {
            return Some(payload);
        }
        self.parse()
    }

    fn parse(&mut self) -> Option<Vec<u8>> {
        loop {
            // Drop everything before the next possible start of a frame.
            let Some(start) = self.buffer.windows(MAGIC.len()).position(|w| w == MAGIC) else {
                // Keep a tail that could be the start of a split magic.
                let keep = self.buffer.len().min(MAGIC.len() - 1);
                self.skip(self.buffer.len() - keep);
                return None;
            };
            self.skip(start);
            let header = self.buffer.get(4..8)?;
            let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            if len > MAX_PAYLOAD {
                // Not a real header: look for the next magic after this one.
                self.skip(1);
                continue;
            }
            let end = 8 + len as usize;
            if self.buffer.len() < end {
                return None;
            }
            let payload = self.buffer[8..end].to_vec();
            self.buffer.drain(..end);
            return Some(payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn a_frame_cut_short_by_a_session_end_does_not_swallow_the_next_sessions() {
        let whole = frame(&Response::ShuttingDown { id: 6 }.encode());
        let ready = frame(&Response::Ready { version: 1 }.encode());
        let torn = &frame(&Response::Pong { id: 1, version: 1 }.encode())[..10];
        let mut stream = whole.clone();
        stream.extend_from_slice(torn);
        let boundary = stream.len();
        stream.extend_from_slice(&ready);

        // Without the boundary the torn frame eats the start of `Ready`.
        let mut plain = Deframer::default();
        plain.push(&stream);
        assert_eq!(
            Response::decode(&plain.next_payload().unwrap()).unwrap(),
            Response::ShuttingDown { id: 6 }
        );
        let swallowed = plain.next_payload().and_then(|p| Response::decode(&p).ok());
        assert_ne!(swallowed, Some(Response::Ready { version: 1 }));

        // With it: the whole frame, then `Ready` intact, in one read or in
        // pieces, with the boundary at the start of a read too.
        let mut d = Deframer::default();
        d.push_sessions(&stream, &[boundary]);
        assert_eq!(
            Response::decode(&d.next_payload().unwrap()).unwrap(),
            Response::ShuttingDown { id: 6 }
        );
        assert_eq!(
            Response::decode(&d.next_payload().unwrap()).unwrap(),
            Response::Ready { version: 1 }
        );
        assert!(d.next_payload().is_none());

        let mut d = Deframer::default();
        d.push_sessions(&stream[..boundary], &[]);
        assert_eq!(
            Response::decode(&d.next_payload().unwrap()).unwrap(),
            Response::ShuttingDown { id: 6 }
        );
        d.push_sessions(&stream[boundary..], &[0]);
        assert_eq!(
            Response::decode(&d.next_payload().unwrap()).unwrap(),
            Response::Ready { version: 1 }
        );
    }

    #[test]
    fn requests_round_trip() {
        for request in [
            Request::Ping { id: 1 },
            Request::Run {
                id: 2,
                argv: vec!["uname".to_string(), "-m".to_string()],
                timeout_ms: 5000,
            },
            Request::Reseed {
                id: 4,
                entropy: vec![7; 64],
            },
            Request::Shutdown { id: 3 },
        ] {
            assert_eq!(Request::decode(&request.encode()), Ok(request));
        }
    }

    #[test]
    fn responses_round_trip() {
        for response in [
            Response::Ready { version: VERSION },
            Response::Pong {
                id: 1,
                version: VERSION,
            },
            Response::Exited {
                id: 2,
                status: -1,
                stdout: b"riscv64\n".to_vec(),
                stderr: vec![],
                truncated: true,
                timed_out: false,
            },
            Response::Reseeded {
                id: 5,
                credited: true,
                reseeded: false,
            },
            Response::ShuttingDown { id: 3 },
            Response::Error {
                id: 4,
                message: "no such command".to_string(),
            },
        ] {
            assert_eq!(Response::decode(&response.encode()), Ok(response));
        }
    }

    #[test]
    fn malformed_payloads_are_rejected_but_keep_their_id() {
        assert_eq!(Request::decode(&[]), Err(DecodeError::Truncated));
        assert_eq!(
            Request::decode(&[9, 7, 0, 0, 0]),
            Err(DecodeError::UnknownType(9))
        );
        assert_eq!(id_of(&[9, 7, 0, 0, 0]), 7);
        assert_eq!(id_of(&[9, 7]), NO_ID);
        assert_eq!(
            Request::decode(&[1, 0, 0, 0, 0, 7]),
            Err(DecodeError::TrailingBytes)
        );
        // A Run claiming one argument of 100 bytes, with none present.
        assert_eq!(
            Request::decode(&[2, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 100, 0, 0, 0]),
            Err(DecodeError::Truncated)
        );
    }

    #[test]
    fn frames_survive_arriving_in_pieces() {
        let mut stream = frame(&Request::Ping { id: 7 }.encode());
        stream.extend(frame(&Request::Shutdown { id: 8 }.encode()));
        let mut deframer = Deframer::default();
        let mut got = Vec::new();
        for byte in stream {
            deframer.push(&[byte]);
            while let Some(payload) = deframer.next_payload() {
                got.push(Request::decode(&payload).unwrap());
            }
        }
        assert_eq!(got, [Request::Ping { id: 7 }, Request::Shutdown { id: 8 }]);
        assert_eq!(deframer.skipped(), 0);
    }

    #[test]
    fn garbage_and_bad_headers_are_skipped() {
        let mut stream = b"^@^Ecooked-mode echo RVP".to_vec(); // includes a partial magic
        stream.extend_from_slice(&MAGIC);
        stream.extend_from_slice(&(MAX_PAYLOAD + 1).to_le_bytes()); // an impossible length
        stream.extend(frame(&Request::Ping { id: 9 }.encode()));
        let mut deframer = Deframer::default();
        deframer.push(&stream);
        let payload = deframer.next_payload().expect("the real frame is found");
        assert_eq!(Request::decode(&payload), Ok(Request::Ping { id: 9 }));
        assert!(deframer.skipped() > 0);
        assert_eq!(deframer.next_payload(), None);
    }

    #[test]
    fn a_magic_split_across_pushes_is_kept() {
        let stream = frame(&Request::Ping { id: 3 }.encode());
        let mut deframer = Deframer::default();
        deframer.push(b"noise");
        deframer.push(&stream[..2]);
        assert_eq!(deframer.next_payload(), None);
        deframer.push(&stream[2..]);
        assert_eq!(
            deframer.next_payload().map(|p| Request::decode(&p)),
            Some(Ok(Request::Ping { id: 3 }))
        );
    }
}
