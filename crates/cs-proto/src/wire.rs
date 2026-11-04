//! Strict, canonical binary encoding shared by every CompuShare wire format.
//!
//! The rules are deliberately simple so that every value has exactly one
//! encoding (which makes signatures over encodings well defined):
//!
//! - integers are fixed width, little-endian;
//! - `bool` is one byte, `0` or `1`; any other value is rejected;
//! - byte strings are `u32 len` followed by `len` bytes; every field has its
//!   own maximum length, checked before anything is allocated;
//! - strings are byte strings that must be valid UTF-8;
//! - optional values are a `bool` presence flag followed by the value;
//! - sequences are `u32 count` followed by the elements, with a per-field
//!   maximum count;
//! - floats are IEEE-754 little-endian and must be finite.
//!
//! Decoding a top-level value must consume the whole input
//! ([`Decode::from_bytes`]); trailing bytes are an error.

use thiserror::Error;

/// Errors produced while decoding untrusted bytes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WireError {
    /// The input ended before a field was complete.
    #[error("truncated input: needed {needed} more bytes, {available} available")]
    Truncated {
        /// Bytes the decoder needed.
        needed: usize,
        /// Bytes that were left.
        available: usize,
    },
    /// Bytes remained after the top-level value was decoded.
    #[error("{0} trailing bytes after message")]
    TrailingBytes(usize),
    /// A length or count field exceeded its maximum.
    #[error("{field}: length {len} exceeds maximum {max}")]
    TooLong {
        /// Field name.
        field: &'static str,
        /// Declared length.
        len: u64,
        /// Allowed maximum.
        max: u64,
    },
    /// A string field was not valid UTF-8.
    #[error("{0}: invalid UTF-8")]
    InvalidUtf8(&'static str),
    /// A boolean byte was neither 0 nor 1.
    #[error("{field}: invalid boolean byte {value}")]
    InvalidBool {
        /// Field name.
        field: &'static str,
        /// Byte found.
        value: u8,
    },
    /// An enum discriminant was not recognised.
    #[error("{field}: unknown value {value}")]
    UnknownVariant {
        /// Field name.
        field: &'static str,
        /// Discriminant found.
        value: u64,
    },
    /// A float was NaN or infinite.
    #[error("{0}: non-finite float")]
    NonFinite(&'static str),
    /// A semantic constraint was violated.
    #[error("{field}: {reason}")]
    Invalid {
        /// Field name.
        field: &'static str,
        /// What was wrong.
        reason: &'static str,
    },
}

/// Result alias for decoding.
pub type WireResult<T> = Result<T, WireError>;

/// Append-only encoder. Encoding never fails; callers enforce invariants on
/// construction of the values they encode.
#[derive(Debug, Default, Clone)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// New empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// New writer with reserved capacity.
    pub fn with_capacity(n: usize) -> Self {
        Self {
            buf: Vec::with_capacity(n),
        }
    }

    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing was written yet.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Consume the writer and return the encoding.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Write a `u8`.
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }

    /// Write a `u16`.
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Write a `u32`.
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Write a `u64`.
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Write an `i32`.
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Write an `f32`. The caller must ensure it is finite.
    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Write a `bool` as one byte.
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(u8::from(v))
    }

    /// Write raw bytes with no length prefix (fixed-size fields).
    pub fn raw(&mut self, b: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(b);
        self
    }

    /// Write a length-prefixed byte string.
    ///
    /// Lengths above `u32::MAX` cannot occur for values that passed their
    /// constructors (all maxima are far below it); they are clamped to make
    /// the failure visible on decode rather than panicking here.
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        let len = u32::try_from(b.len()).unwrap_or(u32::MAX);
        self.u32(len);
        self.raw(b)
    }

    /// Write a length-prefixed UTF-8 string.
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }

    /// Write a sequence count.
    pub fn count(&mut self, n: usize) -> &mut Self {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX))
    }
}

/// Bounds-checked decoder over a byte slice.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Start reading `buf` from the beginning.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Bytes not yet consumed.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Current offset from the start of the input.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Fail unless every byte was consumed.
    pub fn finish(&self) -> WireResult<()> {
        match self.remaining() {
            0 => Ok(()),
            n => Err(WireError::TrailingBytes(n)),
        }
    }

    /// Take exactly `n` bytes.
    pub fn take(&mut self, n: usize) -> WireResult<&'a [u8]> {
        let available = self.remaining();
        if n > available {
            return Err(WireError::Truncated {
                needed: n,
                available,
            });
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    /// Read a fixed-size array.
    pub fn array<const N: usize>(&mut self) -> WireResult<[u8; N]> {
        let s = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(s);
        Ok(out)
    }

    /// Read a `u8`.
    pub fn u8(&mut self) -> WireResult<u8> {
        Ok(self.array::<1>()?[0])
    }

    /// Read a `u16`.
    pub fn u16(&mut self) -> WireResult<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    /// Read a `u32`.
    pub fn u32(&mut self) -> WireResult<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// Read a `u64`.
    pub fn u64(&mut self) -> WireResult<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// Read an `i32`.
    pub fn i32(&mut self) -> WireResult<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    /// Read a finite `f32`.
    pub fn f32(&mut self, field: &'static str) -> WireResult<f32> {
        let v = f32::from_le_bytes(self.array()?);
        if v.is_finite() {
            Ok(v)
        } else {
            Err(WireError::NonFinite(field))
        }
    }

    /// Read a strict boolean.
    pub fn bool(&mut self, field: &'static str) -> WireResult<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            value => Err(WireError::InvalidBool { field, value }),
        }
    }

    /// Read a byte that must be zero (padding).
    pub fn zero_u8(&mut self, field: &'static str) -> WireResult<()> {
        match self.u8()? {
            0 => Ok(()),
            _ => Err(WireError::Invalid {
                field,
                reason: "padding must be zero",
            }),
        }
    }

    /// Read a length prefix and check it against `max` before taking bytes.
    pub fn bytes(&mut self, field: &'static str, max: usize) -> WireResult<&'a [u8]> {
        let len = self.u32()?;
        let len_usize = usize::try_from(len).map_err(|_| WireError::TooLong {
            field,
            len: u64::from(len),
            max: max as u64,
        })?;
        if len_usize > max {
            return Err(WireError::TooLong {
                field,
                len: u64::from(len),
                max: max as u64,
            });
        }
        self.take(len_usize)
    }

    /// Read a length-prefixed UTF-8 string of at most `max` bytes.
    pub fn str(&mut self, field: &'static str, max: usize) -> WireResult<&'a str> {
        let b = self.bytes(field, max)?;
        std::str::from_utf8(b).map_err(|_| WireError::InvalidUtf8(field))
    }

    /// Read a sequence count of at most `max`.
    ///
    /// Also rejects counts that could not possibly fit in the remaining input
    /// given `min_elem_size`, so a hostile count cannot trigger a large
    /// allocation.
    pub fn count(
        &mut self,
        field: &'static str,
        max: usize,
        min_elem_size: usize,
    ) -> WireResult<usize> {
        let n = self.u32()?;
        let n_usize = usize::try_from(n).unwrap_or(usize::MAX);
        if n_usize > max {
            return Err(WireError::TooLong {
                field,
                len: u64::from(n),
                max: max as u64,
            });
        }
        let needed = n_usize.saturating_mul(min_elem_size);
        if needed > self.remaining() {
            return Err(WireError::Truncated {
                needed,
                available: self.remaining(),
            });
        }
        Ok(n_usize)
    }
}

/// A value with a canonical encoding.
pub trait Encode {
    /// Append the encoding of `self`.
    fn encode(&self, w: &mut Writer);

    /// Encode into a fresh buffer.
    fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer::new();
        self.encode(&mut w);
        w.into_bytes()
    }
}

/// A value that can be decoded strictly from untrusted bytes.
pub trait Decode: Sized {
    /// Decode one value, leaving the reader after it.
    fn decode(r: &mut Reader<'_>) -> WireResult<Self>;

    /// Decode a value that must occupy all of `bytes`.
    fn from_bytes(bytes: &[u8]) -> WireResult<Self> {
        let mut r = Reader::new(bytes);
        let v = Self::decode(&mut r)?;
        r.finish()?;
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_round_trip_little_endian() {
        let mut w = Writer::new();
        w.u8(1).u16(0x0203).u32(0x0405_0607).u64(8).i32(-1);
        let b = w.into_bytes();
        assert_eq!(&b[..3], &[1, 3, 2]);
        let mut r = Reader::new(&b);
        assert_eq!(r.u8(), Ok(1));
        assert_eq!(r.u16(), Ok(0x0203));
        assert_eq!(r.u32(), Ok(0x0405_0607));
        assert_eq!(r.u64(), Ok(8));
        assert_eq!(r.i32(), Ok(-1));
        assert_eq!(r.finish(), Ok(()));
    }

    #[test]
    fn truncated_input_is_rejected() {
        let mut r = Reader::new(&[1, 2, 3]);
        assert!(matches!(r.u32(), Err(WireError::Truncated { .. })));
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let r = Reader::new(&[0]);
        assert_eq!(r.finish(), Err(WireError::TrailingBytes(1)));
    }

    #[test]
    fn bool_must_be_zero_or_one() {
        let mut r = Reader::new(&[2]);
        assert!(matches!(
            r.bool("b"),
            Err(WireError::InvalidBool { value: 2, .. })
        ));
    }

    #[test]
    fn length_checked_before_take() {
        let mut w = Writer::new();
        w.u32(1_000_000);
        let b = w.into_bytes();
        let mut r = Reader::new(&b);
        assert!(matches!(r.bytes("f", 10), Err(WireError::TooLong { .. })));
    }

    #[test]
    fn invalid_utf8_rejected() {
        let mut w = Writer::new();
        w.bytes(&[0xff, 0xfe]);
        let b = w.into_bytes();
        assert_eq!(
            Reader::new(&b).str("s", 10),
            Err(WireError::InvalidUtf8("s"))
        );
    }

    #[test]
    fn non_finite_float_rejected() {
        let mut w = Writer::new();
        w.f32(f32::NAN);
        let b = w.into_bytes();
        assert_eq!(Reader::new(&b).f32("x"), Err(WireError::NonFinite("x")));
    }

    #[test]
    fn hostile_count_rejected_without_allocation() {
        let mut w = Writer::new();
        w.u32(1000);
        let b = w.into_bytes();
        assert!(matches!(
            Reader::new(&b).count("c", 10_000, 8),
            Err(WireError::Truncated { .. })
        ));
    }
}
