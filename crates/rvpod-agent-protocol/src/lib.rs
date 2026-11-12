//! The wire protocol between the host and the rvpod guest agent.
//!
//! The agent listens on a virtio-console port. Each message, in either
//! direction, is a frame: a little-endian `u32` payload length, then the
//! payload. A payload starts with a one-byte message type and a `u32`
//! request ID, which a response echoes so the host can match it to its
//! request. Strings and byte strings are a `u32` length then the bytes.
//!
//! Version 0 serves one request at a time:
//!
//! | Request | Response |
//! | --- | --- |
//! | [`Request::Ping`] | [`Response::Pong`] with the agent's version |
//! | [`Request::Run`] a command | [`Response::Exited`] with its status and output |
//! | [`Request::Shutdown`] | [`Response::ShuttingDown`], then the guest powers off |
//!
//! Any request the agent cannot carry out gets [`Response::Error`].

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// The protocol version this crate speaks.
pub const VERSION: u32 = 0;

/// The largest payload either side accepts, so a corrupt length cannot make
/// the other side allocate without bound.
pub const MAX_PAYLOAD: u32 = 16 << 20;

/// A request from the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Is the agent there? Answered with [`Response::Pong`].
    Ping { id: u32 },
    /// Runs `argv[0]` with the remaining arguments, without a shell, and
    /// waits for it. Standard input is empty.
    Run { id: u32, argv: Vec<String> },
    /// Syncs the disks and powers the guest off.
    Shutdown { id: u32 },
}

/// A response from the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    Pong {
        id: u32,
        version: u32,
    },
    /// The command ran: its exit status (or 128 + signal number if a signal
    /// ended it), and everything it wrote to standard output and error.
    Exited {
        id: u32,
        status: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    ShuttingDown {
        id: u32,
    },
    /// The request could not be carried out (for example, the command does
    /// not exist).
    Error {
        id: u32,
        message: String,
    },
}

const PING: u8 = 1;
const RUN: u8 = 2;
const SHUTDOWN: u8 = 3;
const PONG: u8 = 0x81;
const EXITED: u8 = 0x82;
const SHUTTING_DOWN: u8 = 0x83;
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

impl Request {
    /// The request's ID.
    #[must_use]
    pub const fn id(&self) -> u32 {
        match self {
            Self::Ping { id } | Self::Run { id, .. } | Self::Shutdown { id } => *id,
        }
    }

    /// The request as a payload (without the frame length).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Ping { id } => Writer::new(PING, *id).0,
            Self::Run { id, argv } => {
                let mut w = Writer::new(RUN, *id);
                w.u32(argv.len() as u32);
                for arg in argv {
                    w.bytes(arg.as_bytes());
                }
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
                let count = r.u32()?;
                let mut argv = Vec::new();
                for _ in 0..count {
                    argv.push(r.string()?);
                }
                Self::Run { id, argv }
            }
            SHUTDOWN => Self::Shutdown { id },
            other => return Err(DecodeError::UnknownType(other)),
        };
        r.finish()?;
        Ok(request)
    }
}

impl Response {
    /// The ID of the request this answers.
    #[must_use]
    pub const fn id(&self) -> u32 {
        match self {
            Self::Pong { id, .. }
            | Self::Exited { id, .. }
            | Self::ShuttingDown { id }
            | Self::Error { id, .. } => *id,
        }
    }

    /// The response as a payload (without the frame length).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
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
            } => {
                let mut w = Writer::new(EXITED, *id);
                w.u32(*status as u32);
                w.bytes(stdout);
                w.bytes(stderr);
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
            PONG => Self::Pong {
                id,
                version: r.u32()?,
            },
            EXITED => Self::Exited {
                id,
                status: r.u32()? as i32,
                stdout: r.bytes()?,
                stderr: r.bytes()?,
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
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Reassembles frames from a byte stream that may arrive in pieces.
#[derive(Debug, Default)]
pub struct Deframer {
    buffer: Vec<u8>,
}

/// The stream announced a payload larger than [`MAX_PAYLOAD`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge(pub u32);

impl Deframer {
    /// Adds bytes from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// The next complete payload, if one has arrived.
    ///
    /// # Errors
    /// [`TooLarge`] if the next frame's length exceeds [`MAX_PAYLOAD`]; the
    /// stream cannot be resynchronised after that.
    pub fn next_payload(&mut self) -> Result<Option<Vec<u8>>, TooLarge> {
        let Some(header) = self.buffer.get(..4) else {
            return Ok(None);
        };
        let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        if len > MAX_PAYLOAD {
            return Err(TooLarge(len));
        }
        let end = 4 + len as usize;
        if self.buffer.len() < end {
            return Ok(None);
        }
        let payload = self.buffer[4..end].to_vec();
        self.buffer.drain(..end);
        Ok(Some(payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn requests_round_trip() {
        for request in [
            Request::Ping { id: 1 },
            Request::Run {
                id: 2,
                argv: vec!["uname".to_string(), "-m".to_string()],
            },
            Request::Shutdown { id: 3 },
        ] {
            assert_eq!(Request::decode(&request.encode()), Ok(request));
        }
    }

    #[test]
    fn responses_round_trip() {
        for response in [
            Response::Pong { id: 1, version: 0 },
            Response::Exited {
                id: 2,
                status: -1,
                stdout: b"riscv64\n".to_vec(),
                stderr: vec![],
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
    fn malformed_payloads_are_rejected() {
        assert_eq!(Request::decode(&[]), Err(DecodeError::Truncated));
        assert_eq!(
            Request::decode(&[9, 0, 0, 0, 0]),
            Err(DecodeError::UnknownType(9))
        );
        assert_eq!(
            Request::decode(&[1, 0, 0, 0, 0, 7]),
            Err(DecodeError::TrailingBytes)
        );
        // A Run claiming one argument of 100 bytes, with none present.
        assert_eq!(
            Request::decode(&[2, 0, 0, 0, 0, 1, 0, 0, 0, 100, 0, 0, 0]),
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
            while let Some(payload) = deframer.next_payload().unwrap() {
                got.push(Request::decode(&payload).unwrap());
            }
        }
        assert_eq!(got, [Request::Ping { id: 7 }, Request::Shutdown { id: 8 }]);
    }

    #[test]
    fn oversized_frames_are_refused() {
        let mut deframer = Deframer::default();
        deframer.push(&(MAX_PAYLOAD + 1).to_le_bytes());
        assert_eq!(deframer.next_payload(), Err(TooLarge(MAX_PAYLOAD + 1)));
    }
}
