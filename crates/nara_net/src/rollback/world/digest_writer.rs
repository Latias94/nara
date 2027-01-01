use crate::NetError;
use nara_input::replay as canonical_fields;
use std::io::Read;
type DigestError = nara_input::replay::CanonicalDigestError;
type LeafHasher = Option<Box<blake3::Hasher>>;

/// The rollback digest writer. The root uses the canonical replay framing. A scoped tap
/// can also hash the same fields into a diagnostic leaf during world traversal.
pub struct CanonicalDigest {
    root: canonical_fields::CanonicalDigest,
    leaf: LeafHasher,
}

macro_rules! push_integer {
    ($method:ident, $width:ty) => {
        #[inline]
        pub fn $method(&mut self, value: $width) {
            self.root.$method(value);
            if let Some(leaf) = &mut self.leaf {
                leaf.update(&value.to_le_bytes());
            }
        }
    };
}

impl CanonicalDigest {
    #[must_use]
    pub fn new(domain: &str) -> Self {
        Self {
            root: canonical_fields::CanonicalDigest::new(domain),
            leaf: None,
        }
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

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.root.push_bytes(bytes);
        if let Some(leaf) = &mut self.leaf {
            leaf.update(&(bytes.len() as u64).to_le_bytes());
            leaf.update(bytes);
        }
    }

    /// Streams one length-framed field. A short read or I/O error leaves both hashes intact.
    pub fn push_bytes_from_reader(&mut self, len: u64, reader: impl Read) -> std::io::Result<()> {
        struct Tap<'a, R>(R, &'a mut blake3::Hasher);
        impl<R: Read> Read for Tap<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let written = self.0.read(buf)?;
                self.1.update(&buf[..written]);
                Ok(written)
            }
        }
        if let Some(leaf) = &mut self.leaf {
            let mut next = (**leaf).clone();
            next.update(&len.to_le_bytes());
            self.root
                .push_bytes_from_reader(len, Tap(reader, &mut next))?;
            **leaf = next;
            Ok(())
        } else {
            self.root.push_bytes_from_reader(len, reader)
        }
    }

    pub fn push_f32(&mut self, value: f32) -> Result<(), DigestError> {
        self.push_f32s([value])
    }

    pub fn push_f64(&mut self, value: f64) -> Result<(), DigestError> {
        if !value.is_finite() {
            return Err(DigestError::NonFinite);
        }
        self.push_u64(if value == 0.0 { 0 } else { value.to_bits() });
        Ok(())
    }

    pub fn push_vec2(&mut self, value: nara_core::Vec2) -> Result<(), DigestError> {
        self.push_f32s(value.to_array())
    }

    pub fn push_vec3(&mut self, value: nara_core::Vec3) -> Result<(), DigestError> {
        self.push_f32s(value.to_array())
    }

    pub fn push_quat(&mut self, value: nara_core::Quat) -> Result<(), DigestError> {
        self.push_f32s(value.to_array())
    }

    fn push_f32s<const N: usize>(&mut self, values: [f32; N]) -> Result<(), DigestError> {
        if !values.iter().all(|value| value.is_finite()) {
            return Err(DigestError::NonFinite);
        }
        for value in values {
            self.push_u32(if value == 0.0 { 0 } else { value.to_bits() });
        }
        Ok(())
    }

    #[must_use]
    pub fn finish(self) -> [u8; 32] {
        self.root.finish()
    }

    #[must_use]
    pub fn finish_hex(self) -> String {
        self.root.finish_hex()
    }

    #[inline]
    pub(super) fn write_section<const LEAVES: bool>(
        &mut self,
        leaf: &mut LeafHasher,
        encode: impl FnOnce(&mut Self) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        if LEAVES {
            std::mem::swap(&mut self.leaf, leaf);
        }
        let result = encode(self);
        if LEAVES {
            std::mem::swap(&mut self.leaf, leaf);
        }
        result
    }
}

// Dependency encoders such as navigation write into their own participant/registration
// digest. They use the original writer type, with the resulting digest fed into the root.
impl std::ops::Deref for CanonicalDigest {
    type Target = canonical_fields::CanonicalDigest;

    fn deref(&self) -> &Self::Target {
        &self.root
    }
}

impl std::ops::DerefMut for CanonicalDigest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        assert!(
            self.leaf.is_none(),
            "a tapped section must use the rollback digest writer"
        );
        &mut self.root
    }
}

pub(in crate::rollback) fn push_rotation(
    digest: &mut CanonicalDigest,
    q: nara_core::Quat,
) -> Result<(), NetError> {
    digest.push_f32s(nara_core::canonical_quat_hemisphere(q).ok_or(NetError::NonFinite)?)?;
    Ok(())
}

pub(super) fn start_leaf<const LEAVES: bool>() -> LeafHasher {
    LEAVES.then(|| Box::new(blake3::Hasher::new()))
}

pub(super) fn finish_leaf(leaf: &mut LeafHasher) -> [u8; 32] {
    let leaf = leaf.as_mut().expect("diagnostic section enabled");
    let digest = *leaf.finalize().as_bytes();
    leaf.reset();
    digest
}
