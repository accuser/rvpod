//! The protocol between rvpod's network stack and a relay, and the list of
//! places a guest may reach.
//!
//! The guest's TCP ends in the host, in a network stack (`rvpod-net`). A
//! *relay* turns each guest connection into a real one: in the browser the
//! relay is a Cloudflare Worker reached over a WebSocket, natively it is a
//! thread that opens sockets. They speak this protocol, which moves bytes and
//! nothing else: TLS runs from the guest to the far end, so a relay sees
//! ciphertext and the name it was asked to connect to.
//!
//! # Messages
//!
//! One WebSocket carries all of a guest's connections, called *streams*.
//! Every WebSocket message is one protocol message (so there is no framing
//! here; a transport without message boundaries adds its own). A message is a
//! one-byte type, then fields, all integers little-endian:
//!
//! | Type | Message | Direction | Fields |
//! | --- | --- | --- | --- |
//! | `0x01` | [`Message::Hello`] | relay to host | `version: u32`, `max_streams: u32` |
//! | `0x10` | [`Message::Open`] | host to relay | `stream: u32`, `port: u16`, `name: u8 length + bytes` |
//! | `0x11` | [`Message::Opened`] | relay to host | `stream: u32` |
//! | `0x12` | [`Message::Refused`] | relay to host | `stream: u32`, `reason: u8` |
//! | `0x20` | [`Message::Data`] | both | `stream: u32`, then the bytes (1 to [`MAX_DATA`]) |
//! | `0x21` | [`Message::Credit`] | both | `stream: u32`, `bytes: u32` |
//! | `0x30` | [`Message::Shutdown`] | both | `stream: u32` |
//! | `0x31` | [`Message::Reset`] | both | `stream: u32` |
//!
//! The relay speaks first, with `Hello`: the protocol [`VERSION`] it speaks and
//! how many streams it allows at once. A host that does not speak that version
//! closes the connection.
//!
//! # Streams
//!
//! The host chooses stream numbers, from 1 upwards, and never reuses one on a
//! connection. `Open` names the destination by *hostname* and port; the relay
//! checks the name against its own [`Policy`], resolves it itself and
//! answers `Opened` or `Refused`. The host sends no data before `Opened`.
//! A stream ends when both sides have sent `Shutdown` (a half-close: no
//! more data from me) or when either sends `Reset` (abort, in both directions,
//! at once). Messages for a stream that is not open are ignored, apart from
//! `Reset`, which is never answered, so there is no loop.
//!
//! # Flow control
//!
//! Each direction of each stream has a credit, in bytes, which starts at
//! [`INITIAL_CREDIT`] when the stream opens. A sender spends credit with
//! `Data`, and may not send more than it has; the receiver grants more with
//! `Credit` once it has passed the bytes on (to the guest's socket, or to the
//! far end). So a slow guest slows the far end through TCP, and a slow far
//! end slows the guest, and neither side buffers more than a window per
//! stream. A relay that receives data beyond a stream's credit resets the
//! stream. Credits are limits, not acknowledgements: they only grow.
//!
//! # Names and policy
//!
//! [`Policy`] is the allow-list: exact names and explicit suffix rules, with
//! the ports each allows, parsed from `allowlist.txt` next to this crate (the
//! same text is the Worker's reference: see `deploy/worker`). [`Policy::allows`]
//! is strict. A name must already be in canonical form (lower case ASCII
//! letters, digits, hyphens and dots, labels of 1 to 63 characters, at most 253
//! characters, no trailing dot) and is never an address, so there is one
//! spelling for each host and no way to smuggle an IP literal past a rule.

#![no_std]

extern crate alloc;

mod policy;

use alloc::string::String;
use alloc::vec::Vec;

pub use policy::{ALLOWLIST, ParseError, Policy, Rule, canonical_name};

/// The version of this protocol. A relay says which it speaks in `Hello`.
pub const VERSION: u32 = 1;

/// The most bytes in one [`Message::Data`].
pub const MAX_DATA: usize = 16 << 10;

/// The credit, in bytes, each direction of a stream starts with.
pub const INITIAL_CREDIT: u32 = 64 << 10;

/// The most streams a stack opens at once, and the most it will take from a
/// relay's `Hello`.
pub const MAX_STREAMS: u32 = 16;

/// The longest message a relay need accept: a `Data` message at its largest
/// (the type, the stream and the bytes).
pub const MAX_MESSAGE: usize = 1 + 4 + MAX_DATA;

/// Why a relay refused to open a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Refusal {
    /// The name or port is not on the relay's allow-list.
    NotAllowed = 1,
    /// The name did not resolve, or the connection failed or timed out.
    Unreachable = 2,
    /// The relay has as many streams open as it allows, or this connection
    /// has used its allowance for the session.
    Limit = 3,
    /// The request itself was wrong (a stream number in use, say).
    Invalid = 4,
}

impl Refusal {
    #[must_use]
    pub const fn from_u8(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::NotAllowed,
            2 => Self::Unreachable,
            3 => Self::Limit,
            4 => Self::Invalid,
            _ => return None,
        })
    }
}

/// One protocol message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Hello {
        version: u32,
        max_streams: u32,
    },
    Open {
        stream: u32,
        port: u16,
        name: String,
    },
    Opened {
        stream: u32,
    },
    Refused {
        stream: u32,
        reason: Refusal,
    },
    Data {
        stream: u32,
        bytes: Vec<u8>,
    },
    Credit {
        stream: u32,
        bytes: u32,
    },
    Shutdown {
        stream: u32,
    },
    Reset {
        stream: u32,
    },
}

/// A message that could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The message is empty or ends in the middle of a field.
    Short,
    /// The type byte is not one this version has.
    UnknownType(u8),
    /// A name that is not UTF-8, or a refusal reason that is not known.
    Invalid,
    /// A `Data` message with no bytes or more than [`MAX_DATA`].
    BadLength,
    /// Bytes after the last field of a message that has a fixed length.
    Trailing,
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Short => "a relay message is cut short",
            Self::UnknownType(_) => "a relay message of an unknown type",
            Self::Invalid => "a relay message with an invalid field",
            Self::BadLength => "a relay data message of a wrong length",
            Self::Trailing => "a relay message with bytes after its last field",
        })
    }
}

impl Message {
    /// The message as bytes, appended to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Hello {
                version,
                max_streams,
            } => {
                out.push(0x01);
                out.extend_from_slice(&version.to_le_bytes());
                out.extend_from_slice(&max_streams.to_le_bytes());
            }
            Self::Open { stream, port, name } => {
                out.push(0x10);
                out.extend_from_slice(&stream.to_le_bytes());
                out.extend_from_slice(&port.to_le_bytes());
                // A name over 255 bytes cannot be sent: it is not a hostname
                // either. The length is clamped so encoding never panics, and
                // the relay refuses the truncated name.
                let bytes = &name.as_bytes()[..name.len().min(255)];
                out.push(bytes.len() as u8);
                out.extend_from_slice(bytes);
            }
            Self::Opened { stream } => {
                out.push(0x11);
                out.extend_from_slice(&stream.to_le_bytes());
            }
            Self::Refused { stream, reason } => {
                out.push(0x12);
                out.extend_from_slice(&stream.to_le_bytes());
                out.push(*reason as u8);
            }
            Self::Data { stream, bytes } => {
                out.push(0x20);
                out.extend_from_slice(&stream.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Self::Credit { stream, bytes } => {
                out.push(0x21);
                out.extend_from_slice(&stream.to_le_bytes());
                out.extend_from_slice(&bytes.to_le_bytes());
            }
            Self::Shutdown { stream } => {
                out.push(0x30);
                out.extend_from_slice(&stream.to_le_bytes());
            }
            Self::Reset { stream } => {
                out.push(0x31);
                out.extend_from_slice(&stream.to_le_bytes());
            }
        }
    }

    /// The message as a new vector.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }

    /// Reads one message from the whole of `bytes`.
    ///
    /// # Errors
    /// [`DecodeError`] for anything this version would not send.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let (&kind, rest) = bytes.split_first().ok_or(DecodeError::Short)?;
        let u32_at = |at: usize| -> Result<u32, DecodeError> {
            let field = rest.get(at..at + 4).ok_or(DecodeError::Short)?;
            Ok(u32::from_le_bytes([field[0], field[1], field[2], field[3]]))
        };
        let fixed = |len: usize| match rest.len().cmp(&len) {
            core::cmp::Ordering::Equal => Ok(()),
            core::cmp::Ordering::Less => Err(DecodeError::Short),
            core::cmp::Ordering::Greater => Err(DecodeError::Trailing),
        };
        Ok(match kind {
            0x01 => {
                fixed(8)?;
                Self::Hello {
                    version: u32_at(0)?,
                    max_streams: u32_at(4)?,
                }
            }
            0x10 => {
                let stream = u32_at(0)?;
                let port = rest.get(4..6).ok_or(DecodeError::Short)?;
                let port = u16::from_le_bytes([port[0], port[1]]);
                let len = usize::from(*rest.get(6).ok_or(DecodeError::Short)?);
                let name = rest.get(7..7 + len).ok_or(DecodeError::Short)?;
                if rest.len() > 7 + len {
                    return Err(DecodeError::Trailing);
                }
                let name = core::str::from_utf8(name).map_err(|_| DecodeError::Invalid)?;
                Self::Open {
                    stream,
                    port,
                    name: String::from(name),
                }
            }
            0x11 => {
                fixed(4)?;
                Self::Opened { stream: u32_at(0)? }
            }
            0x12 => {
                fixed(5)?;
                Self::Refused {
                    stream: u32_at(0)?,
                    reason: Refusal::from_u8(rest[4]).ok_or(DecodeError::Invalid)?,
                }
            }
            0x20 => {
                let stream = u32_at(0)?;
                let data = &rest[4..];
                if data.is_empty() || data.len() > MAX_DATA {
                    return Err(DecodeError::BadLength);
                }
                Self::Data {
                    stream,
                    bytes: data.to_vec(),
                }
            }
            0x21 => {
                fixed(8)?;
                Self::Credit {
                    stream: u32_at(0)?,
                    bytes: u32_at(4)?,
                }
            }
            0x30 => {
                fixed(4)?;
                Self::Shutdown { stream: u32_at(0)? }
            }
            0x31 => {
                fixed(4)?;
                Self::Reset { stream: u32_at(0)? }
            }
            other => return Err(DecodeError::UnknownType(other)),
        })
    }

    /// The stream the message is about, if it is about one.
    #[must_use]
    pub const fn stream(&self) -> Option<u32> {
        match self {
            Self::Hello { .. } => None,
            Self::Open { stream, .. }
            | Self::Opened { stream }
            | Self::Refused { stream, .. }
            | Self::Data { stream, .. }
            | Self::Credit { stream, .. }
            | Self::Shutdown { stream }
            | Self::Reset { stream } => Some(*stream),
        }
    }
}

#[cfg(test)]
mod tests;
