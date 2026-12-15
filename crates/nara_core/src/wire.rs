//! Bounded binary reading and writing primitives for cooked assets and wire formats.
//!
//! All length-prefixed reads validate remaining byte bounds and use fallible
//! `Vec::try_reserve_exact` before allocating. All writes enforce an explicit maximum
//! byte budget up front and reject integer truncation instead of casting with `as`.

use std::{fmt, str};

/// Error produced while reading or writing a bounded binary buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Input ended before the requested bytes could be read.
    Truncated,
    InvalidMagic,
    UnsupportedVersion(u16),
    /// Input still had unread bytes when [`ByteReader::finish`] was called.
    TrailingBytes(usize),
    /// A UTF-8 string payload was not valid UTF-8.
    InvalidUtf8(str::Utf8Error),
    /// A floating-point value was `NaN` or infinite where a finite value was required.
    NonFiniteFloat,
    /// A count or byte length exceeded the caller's declared limit.
    LimitExceeded {
        limit: usize,
        actual: usize,
    },
    /// An integer length or count did not fit in the wire width.
    IntegerOverflow,
    /// A fallible allocation (`try_reserve_exact`) failed.
    AllocationFailed,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => write!(f, "invalid binary magic"),
            Self::UnsupportedVersion(version) => write!(f, "unsupported binary version {version}"),
            Self::Truncated => write!(f, "truncated binary payload"),
            Self::TrailingBytes(count) => write!(f, "unexpected {count} trailing payload bytes"),
            Self::InvalidUtf8(err) => write!(f, "invalid UTF-8 in binary payload: {err}"),
            Self::NonFiniteFloat => write!(f, "non-finite floating-point value in binary payload"),
            Self::LimitExceeded { limit, actual } => {
                write!(f, "binary payload limit exceeded ({actual} > {limit})")
            }
            Self::IntegerOverflow => write!(f, "integer value overflows wire representation"),
            Self::AllocationFailed => write!(f, "could not allocate binary decode buffer"),
        }
    }
}

impl std::error::Error for WireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidUtf8(err) => Some(err),
            _ => None,
        }
    }
}

impl From<str::Utf8Error> for WireError {
    fn from(value: str::Utf8Error) -> Self {
        Self::InvalidUtf8(value)
    }
}

/// Cursor over a little-endian binary buffer with bounds and allocation guards.
#[derive(Debug, Clone, Copy)]
pub struct ByteReader<'a> {
    bytes: &'a [u8],
}

impl<'a> ByteReader<'a> {
    /// Wraps `bytes` without an upfront size limit.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// Wraps `bytes` after checking `bytes.len() <= max_bytes`.
    pub fn bounded(bytes: &'a [u8], max_bytes: usize) -> Result<Self, WireError> {
        if bytes.len() > max_bytes {
            return Err(WireError::LimitExceeded {
                limit: max_bytes,
                actual: bytes.len(),
            });
        }
        Ok(Self { bytes })
    }

    /// Remaining unread bytes.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.bytes.len()
    }

    /// Whether all bytes have been consumed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Borrows the remaining unread bytes.
    #[must_use]
    pub const fn as_slice(&self) -> &'a [u8] {
        self.bytes
    }

    /// Verifies that at least `min_bytes` remain unread.
    pub fn expect_remaining(&self, min_bytes: usize) -> Result<(), WireError> {
        if self.bytes.len() < min_bytes {
            return Err(WireError::Truncated);
        }
        Ok(())
    }

    /// Advances by `len` bytes and returns the consumed slice.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let (head, tail) = self
            .bytes
            .split_at_checked(len)
            .ok_or(WireError::Truncated)?;
        self.bytes = tail;
        Ok(head)
    }

    /// Reads a fixed-size byte array.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let (head, tail) = self
            .bytes
            .split_first_chunk::<N>()
            .ok_or(WireError::Truncated)?;
        self.bytes = tail;
        Ok(*head)
    }

    /// Reads `N` bytes and checks whether they match `magic`.
    pub fn matches_magic<const N: usize>(&mut self, magic: &[u8; N]) -> Result<bool, WireError> {
        Ok(&self.array::<N>()? == magic)
    }

    /// Consumes a four-byte magic and a little-endian format version.
    pub fn expect_header(&mut self, magic: &[u8; 4], version: u16) -> Result<(), WireError> {
        if !self.matches_magic(magic)? {
            return Err(WireError::InvalidMagic);
        }
        let actual = self.u16()?;
        if actual != version {
            return Err(WireError::UnsupportedVersion(actual));
        }
        Ok(())
    }

    /// Reads a u32 count and validates the minimum space required for its records.
    pub fn checked_count(&mut self, max: usize, min_bytes: usize) -> Result<usize, WireError> {
        let count = self.u32()? as usize;
        self.validate_count(count, max, min_bytes)?;
        Ok(count)
    }

    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.array::<1>()?[0])
    }

    pub fn bool(&mut self) -> Result<bool, WireError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(WireError::IntegerOverflow),
        }
    }

    pub fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub fn i16(&mut self) -> Result<i16, WireError> {
        Ok(i16::from_le_bytes(self.array()?))
    }

    pub fn i32(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub fn i64(&mut self) -> Result<i64, WireError> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    pub fn f32(&mut self) -> Result<f32, WireError> {
        Ok(f32::from_le_bytes(self.array()?))
    }

    pub fn f32_finite(&mut self) -> Result<f32, WireError> {
        let value = self.f32()?;
        if !value.is_finite() {
            return Err(WireError::NonFiniteFloat);
        }
        Ok(value)
    }

    pub fn f64(&mut self) -> Result<f64, WireError> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    pub fn f64_finite(&mut self) -> Result<f64, WireError> {
        let value = self.f64()?;
        if !value.is_finite() {
            return Err(WireError::NonFiniteFloat);
        }
        Ok(value)
    }

    pub fn floats<const N: usize>(&mut self) -> Result<[f32; N], WireError> {
        let mut values = [0.0; N];
        for slot in &mut values {
            *slot = self.f32()?;
        }
        Ok(values)
    }

    pub fn floats_finite<const N: usize>(&mut self) -> Result<[f32; N], WireError> {
        let mut values = [0.0; N];
        for slot in &mut values {
            *slot = self.f32_finite()?;
        }
        Ok(values)
    }

    /// Reads a `u16`-length-prefixed UTF-8 string bounded by `max_len`.
    pub fn str_u16(&mut self, max_len: usize) -> Result<&'a str, WireError> {
        let len = usize::from(self.u16()?);
        if len > max_len {
            return Err(WireError::LimitExceeded {
                limit: max_len,
                actual: len,
            });
        }
        Ok(str::from_utf8(self.take(len)?)?)
    }

    /// Reads a `u32`-length-prefixed UTF-8 string bounded by `max_len`.
    pub fn str_u32(&mut self, max_len: usize) -> Result<&'a str, WireError> {
        let len = usize::try_from(self.u32()?).map_err(|_| WireError::IntegerOverflow)?;
        if len > max_len {
            return Err(WireError::LimitExceeded {
                limit: max_len,
                actual: len,
            });
        }
        Ok(str::from_utf8(self.take(len)?)?)
    }

    /// Reads a `u32`-length-prefixed byte slice bounded by `max_len`.
    pub fn bytes_u32(&mut self, max_len: usize) -> Result<&'a [u8], WireError> {
        let len = usize::try_from(self.u32()?).map_err(|_| WireError::IntegerOverflow)?;
        if len > max_len {
            return Err(WireError::LimitExceeded {
                limit: max_len,
                actual: len,
            });
        }
        self.take(len)
    }

    /// Validates `count <= max_count` and `count * min_bytes_per_item <= remaining()`,
    /// then fallibly reserves an exact-capacity `Vec<T>` to prevent OOM amplification.
    pub fn reserve_vec<T>(
        &self,
        count: usize,
        max_count: usize,
        min_bytes_per_item: usize,
    ) -> Result<Vec<T>, WireError> {
        self.validate_count(count, max_count, min_bytes_per_item)?;
        let mut out = Vec::new();
        out.try_reserve_exact(count)
            .map_err(|_| WireError::AllocationFailed)?;
        Ok(out)
    }

    fn validate_count(
        &self,
        count: usize,
        max_count: usize,
        min_bytes_per_item: usize,
    ) -> Result<(), WireError> {
        if count > max_count {
            return Err(WireError::LimitExceeded {
                limit: max_count,
                actual: count,
            });
        }
        let min_bytes = count
            .checked_mul(min_bytes_per_item)
            .ok_or(WireError::Truncated)?;
        self.expect_remaining(min_bytes)
    }

    /// Verifies that no unread trailing bytes remain.
    pub fn finish(self) -> Result<(), WireError> {
        if !self.bytes.is_empty() {
            return Err(WireError::TrailingBytes(self.bytes.len()));
        }
        Ok(())
    }
}

/// Little-endian binary writer that enforces an upfront maximum byte budget and checked lengths.
#[derive(Debug, Clone)]
pub struct BoundedByteWriter {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl BoundedByteWriter {
    /// Creates an empty writer that rejects any write exceeding `max_bytes`.
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max_bytes,
        }
    }

    /// Creates a writer pre-reserving `capacity` bytes after verifying `capacity <= max_bytes`.
    pub fn with_capacity(capacity: usize, max_bytes: usize) -> Result<Self, WireError> {
        if capacity > max_bytes {
            return Err(WireError::LimitExceeded {
                limit: max_bytes,
                actual: capacity,
            });
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| WireError::AllocationFailed)?;
        Ok(Self { bytes, max_bytes })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[must_use]
    pub fn remaining_budget(&self) -> usize {
        self.max_bytes.saturating_sub(self.bytes.len())
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Pre-checks that `extra` additional bytes fit within `max_bytes`.
    pub fn check_additional(&self, extra: usize) -> Result<(), WireError> {
        let next = self
            .bytes
            .len()
            .checked_add(extra)
            .ok_or(WireError::LimitExceeded {
                limit: self.max_bytes,
                actual: usize::MAX,
            })?;
        if next > self.max_bytes {
            return Err(WireError::LimitExceeded {
                limit: self.max_bytes,
                actual: next,
            });
        }
        Ok(())
    }

    /// Pre-checks budget and fallibly reserves space for `extra` bytes.
    pub fn reserve_additional(&mut self, extra: usize) -> Result<(), WireError> {
        self.check_additional(extra)?;
        self.bytes
            .try_reserve(extra)
            .map_err(|_| WireError::AllocationFailed)
    }

    pub fn put_bytes(&mut self, data: &[u8]) -> Result<(), WireError> {
        self.reserve_additional(data.len())?;
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    pub fn put_u8(&mut self, value: u8) -> Result<(), WireError> {
        self.put_bytes(&[value])
    }

    pub fn put_bool(&mut self, value: bool) -> Result<(), WireError> {
        self.put_u8(u8::from(value))
    }

    pub fn put_u16(&mut self, value: u16) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_u32(&mut self, value: u32) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_u64(&mut self, value: u64) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_i32(&mut self, value: i32) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_i64(&mut self, value: i64) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_f32(&mut self, value: f32) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_f32_finite(&mut self, value: f32) -> Result<(), WireError> {
        if !value.is_finite() {
            return Err(WireError::NonFiniteFloat);
        }
        self.put_f32(value)
    }

    pub fn put_f64(&mut self, value: f64) -> Result<(), WireError> {
        self.put_bytes(&value.to_le_bytes())
    }

    pub fn put_floats<const N: usize>(&mut self, values: [f32; N]) -> Result<(), WireError> {
        self.reserve_additional(N * size_of::<f32>())?;
        for value in values {
            self.bytes.extend_from_slice(&value.to_le_bytes());
        }
        Ok(())
    }

    pub fn put_len_u8(&mut self, len: usize) -> Result<(), WireError> {
        let len = u8::try_from(len).map_err(|_| WireError::IntegerOverflow)?;
        self.put_u8(len)
    }

    pub fn put_len_u16(&mut self, len: usize) -> Result<(), WireError> {
        let len = u16::try_from(len).map_err(|_| WireError::IntegerOverflow)?;
        self.put_u16(len)
    }

    pub fn put_len_u32(&mut self, len: usize) -> Result<(), WireError> {
        let len = u32::try_from(len).map_err(|_| WireError::IntegerOverflow)?;
        self.put_u32(len)
    }

    pub fn put_str_u16(&mut self, text: &str, max_len: usize) -> Result<(), WireError> {
        if text.len() > max_len {
            return Err(WireError::LimitExceeded {
                limit: max_len,
                actual: text.len(),
            });
        }
        let len = u16::try_from(text.len()).map_err(|_| WireError::IntegerOverflow)?;
        self.reserve_additional(size_of::<u16>() + text.len())?;
        self.bytes.extend_from_slice(&len.to_le_bytes());
        self.bytes.extend_from_slice(text.as_bytes());
        Ok(())
    }

    pub fn put_str_u32(&mut self, text: &str, max_len: usize) -> Result<(), WireError> {
        if text.len() > max_len {
            return Err(WireError::LimitExceeded {
                limit: max_len,
                actual: text.len(),
            });
        }
        let len = u32::try_from(text.len()).map_err(|_| WireError::IntegerOverflow)?;
        self.reserve_additional(size_of::<u32>() + text.len())?;
        self.bytes.extend_from_slice(&len.to_le_bytes());
        self.bytes.extend_from_slice(text.as_bytes());
        Ok(())
    }

    pub fn put_bytes_u32(&mut self, data: &[u8], max_len: usize) -> Result<(), WireError> {
        if data.len() > max_len {
            return Err(WireError::LimitExceeded {
                limit: max_len,
                actual: data.len(),
            });
        }
        let len = u32::try_from(data.len()).map_err(|_| WireError::IntegerOverflow)?;
        self.reserve_additional(size_of::<u32>() + data.len())?;
        self.bytes.extend_from_slice(&len.to_le_bytes());
        self.bytes.extend_from_slice(data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_primitives_and_strings() {
        let mut writer = BoundedByteWriter::with_capacity(64, 128).unwrap();
        writer.put_bytes(b"NARA").unwrap();
        writer.put_u8(7).unwrap();
        writer.put_bool(true).unwrap();
        writer.put_u16(0x1234).unwrap();
        writer.put_u32(0xDEAD_BEEF).unwrap();
        writer.put_u64(0x0102_0304_0506_0708).unwrap();
        writer.put_i32(-42).unwrap();
        writer.put_i64(-9_000_000_000).unwrap();
        writer.put_f32_finite(1.5).unwrap();
        writer.put_floats([1.0, 2.0, 3.0]).unwrap();
        writer.put_str_u16("hello", 16).unwrap();
        writer.put_str_u32("world", 16).unwrap();
        writer.put_bytes_u32(&[9, 8, 7], 8).unwrap();

        let bytes = writer.into_bytes();
        let mut reader = ByteReader::bounded(&bytes, 128).unwrap();
        assert!(reader.matches_magic(b"NARA").unwrap());
        assert_eq!(reader.u8().unwrap(), 7);
        assert!(reader.bool().unwrap());
        assert_eq!(reader.u16().unwrap(), 0x1234);
        assert_eq!(reader.u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(reader.u64().unwrap(), 0x0102_0304_0506_0708);
        assert_eq!(reader.i32().unwrap(), -42);
        assert_eq!(reader.i64().unwrap(), -9_000_000_000);
        assert_eq!(reader.f32_finite().unwrap(), 1.5);
        assert_eq!(reader.floats_finite::<3>().unwrap(), [1.0, 2.0, 3.0]);
        assert_eq!(reader.str_u16(16).unwrap(), "hello");
        assert_eq!(reader.str_u32(16).unwrap(), "world");
        assert_eq!(reader.bytes_u32(8).unwrap(), &[9, 8, 7]);
        reader.finish().unwrap();
    }

    #[test]
    fn header_and_count_reject_wrong_versions_limits_and_short_rows() {
        let mut reader = ByteReader::new(b"TEST\x01\0\x02\0\0\0ab");
        assert_eq!(reader.expect_header(b"TEST", 1), Ok(()));
        let mut short = reader;
        let mut limited = reader;
        assert_eq!(reader.checked_count(2, 1), Ok(2));
        assert_eq!(short.checked_count(2, 2), Err(WireError::Truncated));
        assert!(matches!(
            limited.checked_count(1, 1),
            Err(WireError::LimitExceeded { .. })
        ));
        assert_eq!(
            ByteReader::new(b"TEST\x02\0").expect_header(b"TEST", 1),
            Err(WireError::UnsupportedVersion(2))
        );
        assert_eq!(
            ByteReader::new(b"FAIL").expect_header(b"TEST", 1),
            Err(WireError::InvalidMagic)
        );
    }

    #[test]
    fn enforces_budget_overflow_and_reserve_guards() {
        let mut writer = BoundedByteWriter::new(4);
        assert_eq!(
            writer.put_bytes(&[0; 5]),
            Err(WireError::LimitExceeded {
                limit: 4,
                actual: 5
            })
        );
        assert_eq!(writer.len(), 0);
        assert_eq!(
            writer.put_len_u16(usize::from(u16::MAX) + 1),
            Err(WireError::IntegerOverflow)
        );
        assert_eq!(
            writer.put_f32_finite(f32::NAN),
            Err(WireError::NonFiniteFloat)
        );

        let reader = ByteReader::new(&[0u8; 4]);
        assert_eq!(
            reader.reserve_vec::<u32>(3, 100, 2),
            Err(WireError::Truncated)
        );
        assert_eq!(
            reader.reserve_vec::<u32>(101, 100, 1),
            Err(WireError::LimitExceeded {
                limit: 100,
                actual: 101
            })
        );
        assert_eq!(reader.finish(), Err(WireError::TrailingBytes(4)));
    }
}
