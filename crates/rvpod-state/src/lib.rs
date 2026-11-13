//! The binary encoding rvpod's components save their state with.
//!
//! A snapshot has to stay readable as the emulator's internals change, so
//! each component writes its own state by hand, field by field, in a fixed
//! order, instead of deriving an encoding from its Rust layout. Renaming a
//! field or reordering a struct then cannot change the format by accident;
//! changing what is written is a deliberate edit that bumps the snapshot's
//! format version.
//!
//! Everything is little-endian. A [`Writer`] appends; a [`Reader`] consumes
//! and fails with a [`StateError`] on short or nonsensical input instead of
//! panicking, so a damaged or hostile snapshot is an error, never a crash.
//! Counts that size an allocation are checked against the bytes that are
//! left ([`Reader::count`]) before anything is allocated.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// Why a state could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateError {
    /// The input ended before the field did.
    Truncated,
    /// A field held a value the component cannot have.
    Invalid(&'static str),
    /// Bytes were left over after the last field.
    Trailing,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::Truncated => f.write_str("the state ends too soon"),
            StateError::Invalid(what) => write!(f, "invalid state: {what}"),
            StateError::Trailing => f.write_str("unexpected bytes after the state"),
        }
    }
}

impl core::error::Error for StateError {}

/// Appends fields to a buffer.
#[derive(Clone, Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The bytes written so far.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// An optional `u64`: a flag, then the value if there is one.
    pub fn opt_u64(&mut self, v: Option<u64>) {
        self.bool(v.is_some());
        if let Some(v) = v {
            self.u64(v);
        }
    }

    /// Bytes with no length: the reader must know how many to take.
    pub fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// A length (`u32`) and then the bytes.
    ///
    /// # Panics
    /// If `bytes` is 4 GiB or longer, which no state is.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.u32(u32::try_from(bytes.len()).expect("a field under 4 GiB"));
        self.raw(bytes);
    }

    /// A string, as [`Writer::bytes`].
    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    /// A length (`u32`) and then a nested state, so a reader can skip or
    /// check it without understanding it.
    pub fn nested(&mut self, inner: &Writer) {
        self.bytes(&inner.buf);
    }
}

/// Reads fields from a buffer.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    /// How many bytes are left.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.data.len()
    }

    /// Succeeds only if every byte has been read.
    ///
    /// # Errors
    /// [`StateError::Trailing`] if some are left.
    pub fn finish(&self) -> Result<(), StateError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(StateError::Trailing)
        }
    }

    /// Takes the next `n` bytes.
    ///
    /// # Errors
    /// [`StateError::Truncated`] if fewer are left.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], StateError> {
        if n > self.data.len() {
            return Err(StateError::Truncated);
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], StateError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    /// # Errors
    /// [`StateError::Truncated`] at the end of the input.
    pub fn u8(&mut self) -> Result<u8, StateError> {
        Ok(self.array::<1>()?[0])
    }

    /// A flag that must be 0 or 1.
    ///
    /// # Errors
    /// [`StateError::Invalid`] for any other byte.
    pub fn bool(&mut self) -> Result<bool, StateError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(StateError::Invalid("a flag that is neither 0 nor 1")),
        }
    }

    /// # Errors
    /// [`StateError::Truncated`] at the end of the input.
    pub fn u16(&mut self) -> Result<u16, StateError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    /// # Errors
    /// [`StateError::Truncated`] at the end of the input.
    pub fn u32(&mut self) -> Result<u32, StateError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// # Errors
    /// [`StateError::Truncated`] at the end of the input.
    pub fn u64(&mut self) -> Result<u64, StateError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// # Errors
    /// As [`Reader::bool`] and [`Reader::u64`].
    pub fn opt_u64(&mut self) -> Result<Option<u64>, StateError> {
        if self.bool()? {
            Ok(Some(self.u64()?))
        } else {
            Ok(None)
        }
    }

    /// A length-prefixed byte string, borrowed from the input.
    ///
    /// # Errors
    /// [`StateError::Truncated`] if the input is too short for it.
    pub fn bytes(&mut self) -> Result<&'a [u8], StateError> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    /// A length-prefixed UTF-8 string.
    ///
    /// # Errors
    /// [`StateError::Truncated`], or [`StateError::Invalid`] if it is not
    /// UTF-8.
    pub fn str(&mut self) -> Result<String, StateError> {
        let bytes = self.bytes()?;
        core::str::from_utf8(bytes)
            .map(String::from)
            .map_err(|_| StateError::Invalid("a string that is not UTF-8"))
    }

    /// A nested state, as a reader of its own.
    ///
    /// # Errors
    /// [`StateError::Truncated`] if the input is too short for it.
    pub fn nested(&mut self) -> Result<Reader<'a>, StateError> {
        Ok(Reader::new(self.bytes()?))
    }

    /// A count of items that each take at least `min_item` bytes, checked
    /// against what is left, so a lying count cannot ask for an enormous
    /// allocation.
    ///
    /// # Errors
    /// [`StateError::Truncated`] if the input cannot hold that many.
    pub fn count(&mut self, min_item: usize) -> Result<usize, StateError> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_item.max(1)) > self.data.len() {
            return Err(StateError::Truncated);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn fields_round_trip() {
        let mut w = Writer::new();
        w.u8(7);
        w.bool(true);
        w.u16(0xbeef);
        w.u32(0xdead_beef);
        w.u64(u64::MAX - 1);
        w.opt_u64(None);
        w.opt_u64(Some(5));
        w.bytes(b"abc");
        w.str("héllo");
        let mut inner = Writer::new();
        inner.u32(9);
        w.nested(&inner);

        let bytes = w.into_vec();
        let mut r = Reader::new(&bytes);
        assert_eq!(r.u8(), Ok(7));
        assert_eq!(r.bool(), Ok(true));
        assert_eq!(r.u16(), Ok(0xbeef));
        assert_eq!(r.u32(), Ok(0xdead_beef));
        assert_eq!(r.u64(), Ok(u64::MAX - 1));
        assert_eq!(r.opt_u64(), Ok(None));
        assert_eq!(r.opt_u64(), Ok(Some(5)));
        assert_eq!(r.bytes(), Ok(&b"abc"[..]));
        assert_eq!(r.str().as_deref(), Ok("héllo"));
        let mut n = r.nested().unwrap();
        assert_eq!(n.u32(), Ok(9));
        assert_eq!(n.finish(), Ok(()));
        assert_eq!(r.finish(), Ok(()));
    }

    #[test]
    fn short_and_odd_input_is_an_error_not_a_panic() {
        assert_eq!(Reader::new(&[1, 2]).u32(), Err(StateError::Truncated));
        assert!(matches!(
            Reader::new(&[2]).bool(),
            Err(StateError::Invalid(_))
        ));
        // A length that runs past the end.
        assert_eq!(
            Reader::new(&[9, 0, 0, 0, 1]).bytes(),
            Err(StateError::Truncated)
        );
        assert!(matches!(
            Reader::new(&[1, 0, 0, 0, 0xff]).str(),
            Err(StateError::Invalid(_))
        ));
        assert_eq!(Reader::new(&[0]).finish(), Err(StateError::Trailing));
    }

    #[test]
    fn a_lying_count_cannot_demand_an_allocation() {
        let bytes = vec![0xff, 0xff, 0xff, 0xff, 1, 2, 3];
        assert_eq!(Reader::new(&bytes).count(8), Err(StateError::Truncated));
        let ok = [2, 0, 0, 0, 1, 2, 3, 4];
        assert_eq!(Reader::new(&ok).count(4), Ok(2));
    }
}
