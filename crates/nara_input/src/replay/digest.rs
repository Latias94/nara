use nara_core::{Quat, Vec2, Vec3};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CanonicalDigestError {
    #[error("a canonical digest cannot encode a non-finite float")]
    NonFinite,
}

/// BLAKE3 over fixed-width little-endian fields. Strings and byte slices carry a u64 byte
/// count. Floats use their exact IEEE-754 bits with either zero encoded as positive zero.
/// Use a versioned domain and a fixed field order, and encode collection counts and optional
/// fields explicitly. To quantize, map a finite input onto a documented integer grid before
/// pushing the resulting fixed-width integer.
///
/// Platform-sized integers have no encoding.
///
/// ```compile_fail
/// use nara_input::replay::CanonicalDigest;
/// let mut digest = CanonicalDigest::new("example.v1");
/// digest.push_usize(1);
/// ```
///
/// ```compile_fail
/// use nara_input::replay::CanonicalDigest;
/// let mut digest = CanonicalDigest::new("example.v1");
/// digest.push_isize(1);
/// ```
pub struct CanonicalDigest(blake3::Hasher);

macro_rules! push_integer {
    ($method:ident, $width:ty) => {
        pub fn $method(&mut self, value: $width) {
            self.0.update(&value.to_le_bytes());
        }
    };
}

impl CanonicalDigest {
    #[must_use]
    pub fn new(domain: &str) -> Self {
        let mut digest = Self(blake3::Hasher::new());
        digest.push_str(domain);
        digest
    }

    push_integer!(push_u8, u8);
    push_integer!(push_u16, u16);
    push_integer!(push_u32, u32);
    push_integer!(push_u64, u64);
    push_integer!(push_i32, i32);
    push_integer!(push_i64, i64);

    pub fn push_bool(&mut self, value: bool) {
        self.push_u8(u8::from(value));
    }

    pub fn push_str(&mut self, value: &str) {
        self.push_bytes(value.as_bytes());
    }

    pub fn push_bytes(&mut self, value: &[u8]) {
        self.push_u64(value.len() as u64);
        self.0.update(value);
    }

    /// Encodes a byte field from a reader, with the same framing as [`Self::push_bytes`].
    /// Reads exactly `len` bytes. An I/O error leaves the digest unchanged.
    pub fn push_bytes_from_reader(
        &mut self,
        len: u64,
        reader: impl std::io::Read,
    ) -> std::io::Result<()> {
        let mut digest = self.0.clone();
        digest.update(&len.to_le_bytes());
        let mut limited = reader.take(len);
        digest.update_reader(&mut limited)?;
        if limited.limit() != 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.0 = digest;
        Ok(())
    }

    pub fn push_f32(&mut self, value: f32) -> Result<(), CanonicalDigestError> {
        self.push_f32s([value])
    }

    pub fn push_f64(&mut self, value: f64) -> Result<(), CanonicalDigestError> {
        if !value.is_finite() {
            return Err(CanonicalDigestError::NonFinite);
        }
        self.push_u64(if value == 0.0 { 0 } else { value.to_bits() });
        Ok(())
    }

    pub fn push_vec2(&mut self, value: Vec2) -> Result<(), CanonicalDigestError> {
        self.push_f32s(value.to_array())
    }

    pub fn push_vec3(&mut self, value: Vec3) -> Result<(), CanonicalDigestError> {
        self.push_f32s(value.to_array())
    }

    /// Encodes components in x, y, z, w order.
    pub fn push_quat(&mut self, value: Quat) -> Result<(), CanonicalDigestError> {
        self.push_f32s(value.to_array())
    }

    fn push_f32s<const N: usize>(&mut self, values: [f32; N]) -> Result<(), CanonicalDigestError> {
        if !values.iter().all(|value| value.is_finite()) {
            return Err(CanonicalDigestError::NonFinite);
        }
        for value in values {
            self.push_u32(if value == 0.0 { 0 } else { value.to_bits() });
        }
        Ok(())
    }

    #[must_use]
    pub fn finish(self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }

    #[must_use]
    pub fn finish_hex(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_the_fixed_width_encoding() {
        let mut digest = CanonicalDigest::new("x");
        digest.push_u16(0x1234);
        digest.push_i32(-2);
        digest.push_bool(true);
        digest.push_bytes(b"yz");
        digest.push_f32(1.0).unwrap();
        digest.push_f64(-1.0).unwrap();
        let encoded = b"\x01\0\0\0\0\0\0\0x\x34\x12\xfe\xff\xff\xff\x01\x02\0\0\0\0\0\0\0yz\0\0\x80\x3f\0\0\0\0\0\0\xf0\xbf";
        assert_eq!(digest.finish(), *blake3::hash(encoded).as_bytes());
    }

    #[test]
    fn signed_zero_is_canonical_and_non_finite_pushes_leave_no_bytes() {
        let mut actual = CanonicalDigest::new("float");
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(actual.push_f64(value), Err(CanonicalDigestError::NonFinite));
            assert_eq!(
                actual.push_vec3(Vec3::new(1.0, 2.0, value as f32)),
                Err(CanonicalDigestError::NonFinite)
            );
        }
        actual.push_vec2(Vec2::new(-0.0, 1.0)).unwrap();
        actual.push_f64(-0.0).unwrap();
        let mut expected = CanonicalDigest::new("float");
        expected.push_f32(0.0).unwrap();
        expected.push_f32(1.0).unwrap();
        expected.push_f64(0.0).unwrap();
        assert_eq!(actual.finish(), expected.finish());
    }

    #[test]
    fn streamed_bytes_share_the_slice_encoding_and_short_reads_leave_no_bytes() {
        let mut streamed = CanonicalDigest::new("stream");
        assert_eq!(
            streamed
                .push_bytes_from_reader(5, b"data".as_slice())
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::UnexpectedEof,
        );
        streamed
            .push_bytes_from_reader(4, b"data trailing bytes".as_slice())
            .unwrap();
        let mut bytes = CanonicalDigest::new("stream");
        bytes.push_bytes(b"data");
        assert_eq!(streamed.finish(), bytes.finish());
    }
}
