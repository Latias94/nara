use nara_core::{AssetId, Vec4};
use uuid::Uuid;

const HEADER: [u8; 8] = *b"NSMT\x01\0\0\0";
const ENCODED_LEN: usize = 40;
#[cfg(feature = "authoring")]
const MAX_SOURCE_LEN: usize = 64 * 1024;

/// An authored sprite material using the stock quad interface and one linear RGBA uniform.
/// The shader is a separate asset so multiple materials can share the same source.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[cfg_attr(
    feature = "authoring",
    serde(rename = "SpriteMaterial", deny_unknown_fields)
)]
pub struct SpriteMaterialData {
    #[cfg_attr(feature = "authoring", serde(deserialize_with = "asset_uuid"))]
    shader: AssetId,
    #[cfg_attr(feature = "authoring", serde(default = "white"))]
    color: [f32; 4],
}

impl SpriteMaterialData {
    pub const ENCODED_LEN: usize = ENCODED_LEN;

    pub fn new(shader: AssetId, color: Vec4) -> Result<Self, SpriteMaterialCodecError> {
        if !color.is_finite() {
            return Err(SpriteMaterialCodecError::NonFiniteColor);
        }
        Ok(Self {
            shader,
            color: color.to_array(),
        })
    }

    #[must_use]
    pub const fn shader(self) -> AssetId {
        self.shader
    }

    #[must_use]
    pub const fn color(self) -> [f32; 4] {
        self.color
    }

    #[cfg(feature = "authoring")]
    /// Parses an authored `.mat2d.ron` descriptor referencing a `.2d.wesl` or `.2d.wgsl` shader.
    pub fn from_ron(source: &str) -> Result<Self, SpriteMaterialCodecError> {
        if source.len() > MAX_SOURCE_LEN {
            return Err(SpriteMaterialCodecError::SourceTooLarge);
        }
        let asset: Self = ron::from_str(source)?;
        Self::new(asset.shader, Vec4::from_array(asset.color))
    }

    #[must_use]
    pub fn to_cooked(self) -> [u8; ENCODED_LEN] {
        let mut output = [0; ENCODED_LEN];
        output[..8].copy_from_slice(&HEADER);
        output[8..24].copy_from_slice(self.shader.as_uuid().as_bytes());
        for (channel, bytes) in self
            .color
            .iter()
            .zip(output[24..].as_chunks_mut::<4>().0.iter_mut())
        {
            bytes.copy_from_slice(&channel.to_le_bytes());
        }
        output
    }

    pub fn from_cooked(bytes: &[u8]) -> Result<Self, SpriteMaterialCodecError> {
        let bytes: &[u8; ENCODED_LEN] = bytes
            .try_into()
            .map_err(|_| SpriteMaterialCodecError::InvalidCookedMaterial)?;
        if bytes[..8] != HEADER {
            return Err(SpriteMaterialCodecError::InvalidCookedMaterial);
        }
        let shader = AssetId::try_from_uuid(Uuid::from_bytes(bytes[8..24].try_into().unwrap()))
            .map_err(|_| SpriteMaterialCodecError::InvalidCookedMaterial)?;
        let color = std::array::from_fn(|index| {
            let start = 24 + index * 4;
            f32::from_le_bytes(bytes[start..start + 4].try_into().unwrap())
        });
        Self::new(shader, Vec4::from_array(color))
    }
}

#[cfg(feature = "authoring")]
fn white() -> [f32; 4] {
    [1.0; 4]
}

#[cfg(feature = "authoring")]
fn asset_uuid<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<AssetId, D::Error> {
    <String as serde::Deserialize>::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, thiserror::Error)]
pub enum SpriteMaterialCodecError {
    #[error("sprite material color must be finite")]
    NonFiniteColor,
    #[error("invalid cooked sprite material header, length, or shader ID")]
    InvalidCookedMaterial,
    #[cfg(feature = "authoring")]
    #[error("sprite material source exceeds 64 KiB")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("invalid sprite material source: {0}")]
    Ron(#[from] ron::error::SpannedError),
}

#[cfg(all(test, feature = "authoring"))]
mod tests {
    use super::*;

    #[test]
    fn sprite_material_uses_fixed_binary_values() {
        let source = r#"SpriteMaterial(shader: "0193a100-1111-7000-8000-000000000001", color: (0.5, 1.0, 2.0, 0.75))"#;
        let material = SpriteMaterialData::from_ron(source).unwrap();
        let bytes = material.to_cooked();
        assert_eq!(&bytes[..8], b"NSMT\x01\0\0\0");
        assert_eq!(SpriteMaterialData::from_cooked(&bytes).unwrap(), material);
        assert!(SpriteMaterialData::from_cooked(&bytes[..39]).is_err());
        let mut nil = bytes;
        nil[8..24].fill(0);
        assert!(SpriteMaterialData::from_cooked(&nil).is_err());
    }
}
