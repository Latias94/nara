use std::fmt;

/// The bit that distinguishes extension tags from built-in and reserved tags.
pub const CUSTOM_TAG_BIT: u64 = 1u64 << 63;

/// A custom kind name was not a portable identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "expected a custom kind name with nonempty dot-separated ASCII alphanumeric, hyphen, or underscore segments"
)]
pub struct CustomEntryKindError;

/// Stable type tags stored in the NPAK table of contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NpakEntryKind {
    Scene,
    Image,
    Shader,
    Material,
    Raw,
    Audio,
    Font,
    TileSet,
    SpriteAnimation,
    PropertyAnimation,
    Mesh,
    Skeleton,
    Material3d,
    Model,
    /// A complete, validated WGSL module for post-processing.
    PostProcessShader,
    /// An entry Fret document and its transitive authored dependencies.
    FretBundle,
    /// Named sprite regions and references to cooked atlas images.
    FretAtlas,
    /// A complete cooked WGSL module with Fret's `QUAD_SHADER_PRELUDE` prepended.
    FretShader,
    /// An indexed walkable 3D surface encoded as NNAV.
    NavMesh,
    /// A pre-flattened runtime-instantiable prefab encoded as NPRF.
    Prefab,
    /// A baked 3D animation state/blend graph encoded as NAGR.
    AnimationGraph,
    /// A validated multi-pass 3D material WGSL bundle compiled from `.3d.wesl`.
    Material3dShader,
    /// A cooked NLOC localization catalog.
    LocalizationCatalog,
    /// A cooked NTBL typed data table.
    DataTable,
    /// A cooked NTML sequencer timeline.
    Timeline,
    /// A cooked NMS2 custom 2D mesh.
    Mesh2d,
    /// A cooked NAMX audio mix graph and its snapshots.
    AudioMix,
    /// A cooked NTER terrain heightfield.
    Heightfield,
    /// An extension-defined wire tag with [`CUSTOM_TAG_BIT`] set.
    Custom(u64),
}

impl NpakEntryKind {
    /// Derives a stable tag from a portable name such as `vendor.dialogue.v1`.
    /// The first eight bytes of BLAKE3 are interpreted as little-endian with the high bit set.
    pub fn custom(id: &str) -> Result<Self, CustomEntryKindError> {
        if !id.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        }) {
            return Err(CustomEntryKindError);
        }
        let mut prefix = [0; 8];
        blake3::Hasher::new()
            .update(id.as_bytes())
            .finalize_xof()
            .fill(&mut prefix);
        Ok(Self::Custom(u64::from_le_bytes(prefix) | CUSTOM_TAG_BIT))
    }

    /// Constructs a custom kind from a wire tag in the extension range.
    #[must_use]
    pub const fn custom_raw(tag: u64) -> Option<Self> {
        if tag & CUSTOM_TAG_BIT != 0 {
            Some(Self::Custom(tag))
        } else {
            None
        }
    }

    /// Returns the stable type tag, setting the high bit for custom kinds.
    /// Writers use [`Self::checked_to_wire`] to reject invalid custom kinds.
    #[must_use]
    pub const fn to_wire(self) -> u64 {
        match self {
            Self::Scene => 1,
            Self::Image => 2,
            Self::Shader => 3,
            Self::Material => 4,
            Self::Raw => 5,
            Self::Audio => 6,
            Self::Font => 7,
            Self::TileSet => 8,
            Self::SpriteAnimation => 9,
            Self::PropertyAnimation => 10,
            Self::Mesh => 11,
            Self::Skeleton => 12,
            Self::Material3d => 13,
            Self::Model => 14,
            Self::PostProcessShader => 15,
            Self::FretBundle => 16,
            Self::FretAtlas => 17,
            Self::FretShader => 18,
            Self::NavMesh => 19,
            Self::Prefab => 20,
            Self::AnimationGraph => 21,
            Self::Material3dShader => 22,
            Self::LocalizationCatalog => 23,
            Self::DataTable => 24,
            Self::Timeline => 25,
            Self::Mesh2d => 26,
            Self::AudioMix => 27,
            Self::Heightfield => 28,
            Self::Custom(tag) => tag | CUSTOM_TAG_BIT,
        }
    }

    /// Returns the exact wire tag for a valid kind. Custom tags must already have bit 63 set.
    #[must_use]
    pub const fn checked_to_wire(self) -> Option<u64> {
        match self {
            Self::Custom(tag) if tag & CUSTOM_TAG_BIT == 0 => None,
            _ => Some(self.to_wire()),
        }
    }

    /// Decodes a known built-in or extension tag. Unallocated built-in tags are reserved.
    #[must_use]
    pub const fn from_wire(tag: u64) -> Option<Self> {
        match tag {
            1 => Some(Self::Scene),
            2 => Some(Self::Image),
            3 => Some(Self::Shader),
            4 => Some(Self::Material),
            5 => Some(Self::Raw),
            6 => Some(Self::Audio),
            7 => Some(Self::Font),
            8 => Some(Self::TileSet),
            9 => Some(Self::SpriteAnimation),
            10 => Some(Self::PropertyAnimation),
            11 => Some(Self::Mesh),
            12 => Some(Self::Skeleton),
            13 => Some(Self::Material3d),
            14 => Some(Self::Model),
            15 => Some(Self::PostProcessShader),
            16 => Some(Self::FretBundle),
            17 => Some(Self::FretAtlas),
            18 => Some(Self::FretShader),
            19 => Some(Self::NavMesh),
            20 => Some(Self::Prefab),
            21 => Some(Self::AnimationGraph),
            22 => Some(Self::Material3dShader),
            23 => Some(Self::LocalizationCatalog),
            24 => Some(Self::DataTable),
            25 => Some(Self::Timeline),
            26 => Some(Self::Mesh2d),
            27 => Some(Self::AudioMix),
            28 => Some(Self::Heightfield),
            _ => Self::custom_raw(tag),
        }
    }

    fn builtin_name(self) -> Option<&'static str> {
        Some(match self {
            Self::Scene => "scene",
            Self::Image => "image",
            Self::Shader => "shader",
            Self::Material => "material",
            Self::Raw => "raw",
            Self::Audio => "audio",
            Self::Font => "font",
            Self::TileSet => "tile_set",
            Self::SpriteAnimation => "sprite_animation",
            Self::PropertyAnimation => "property_animation",
            Self::Mesh => "mesh",
            Self::Skeleton => "skeleton",
            Self::Material3d => "material3d",
            Self::Model => "model",
            Self::PostProcessShader => "post_process_shader",
            Self::FretBundle => "fret_bundle",
            Self::FretAtlas => "fret_atlas",
            Self::FretShader => "fret_shader",
            Self::NavMesh => "nav_mesh",
            Self::Prefab => "prefab",
            Self::AnimationGraph => "animation_graph",
            Self::Material3dShader => "material3d_shader",
            Self::LocalizationCatalog => "localization_catalog",
            Self::DataTable => "data_table",
            Self::Timeline => "timeline",
            Self::Mesh2d => "mesh2d",
            Self::AudioMix => "audio_mix",
            Self::Heightfield => "heightfield",
            Self::Custom(_) => return None,
        })
    }
}

impl fmt::Display for NpakEntryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.builtin_name() {
            Some(name) => f.write_str(name),
            None => write!(f, "custom:0x{:016x}", self.to_wire()),
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for NpakEntryKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.builtin_name() {
            Some(name) => {
                serializer.serialize_unit_variant("NpakEntryKind", self.to_wire() as u32 - 1, name)
            }
            None => serializer.collect_str(self),
        }
    }
}

/// Preferred archive compression for an imported product.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ProductCompression {
    /// Let the cooker choose compression based on the product kind and size.
    #[default]
    Auto = 0,
    None = 1,
    Lz4 = 2,
    Zstd = 3,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_wire_tags_remain_stable() {
        use NpakEntryKind::*;
        let builtin = [
            Scene,
            Image,
            Shader,
            Material,
            Raw,
            Audio,
            Font,
            TileSet,
            SpriteAnimation,
            PropertyAnimation,
            Mesh,
            Skeleton,
            Material3d,
            Model,
            PostProcessShader,
            FretBundle,
            FretAtlas,
            FretShader,
            NavMesh,
            Prefab,
            AnimationGraph,
            Material3dShader,
            LocalizationCatalog,
            DataTable,
            Timeline,
            Mesh2d,
            AudioMix,
            Heightfield,
        ];
        for (tag, kind) in (1..=28).zip(builtin) {
            assert_eq!(kind.to_wire(), tag);
            assert_eq!(kind.checked_to_wire(), Some(tag));
            assert_eq!(NpakEntryKind::from_wire(tag), Some(kind));
            assert_eq!(NpakEntryKind::custom_raw(tag), None);
        }
        for tag in [0, 29, 100, CUSTOM_TAG_BIT - 1] {
            assert_eq!(NpakEntryKind::from_wire(tag), None);
            assert_eq!(NpakEntryKind::custom_raw(tag), None);
        }
        for (kind, name) in [
            (LocalizationCatalog, "localization_catalog"),
            (DataTable, "data_table"),
            (Timeline, "timeline"),
            (Mesh2d, "mesh2d"),
            (AudioMix, "audio_mix"),
            (Heightfield, "heightfield"),
        ] {
            assert_eq!(kind.builtin_name(), Some(name));
        }
    }

    #[test]
    fn custom_names_map_to_stable_high_bit_tags() {
        let id = "vendor.dialogue.v1";
        let kind = NpakEntryKind::custom(id).unwrap();
        let digest = blake3::hash(id.as_bytes());
        let tag = u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap()) | CUSTOM_TAG_BIT;
        assert_eq!(kind.to_wire(), tag);
        assert_eq!(kind.checked_to_wire(), Some(tag));
        assert_eq!(NpakEntryKind::custom_raw(tag), Some(kind));
        assert_eq!(NpakEntryKind::from_wire(tag), Some(kind));
        assert_eq!(
            NpakEntryKind::from_wire(u64::MAX),
            Some(NpakEntryKind::Custom(u64::MAX))
        );
        assert_ne!(NpakEntryKind::custom("vendor.dialogue.v2").unwrap(), kind);
        assert_eq!(kind.to_string(), format!("custom:0x{tag:016x}"));
        #[cfg(feature = "serde")]
        {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                format!("custom:0x{tag:016x}")
            );
            assert_eq!(
                serde_json::to_value(NpakEntryKind::TileSet).unwrap(),
                "tile_set"
            );
        }
        for invalid in [
            "",
            ".vendor",
            "vendor.",
            "vendor..dialogue",
            "vendor dialogue",
            "vendor.\n",
            "vendor.台詞",
            "vendor/dialogue",
        ] {
            assert_eq!(NpakEntryKind::custom(invalid), Err(CustomEntryKindError));
        }
    }

    #[test]
    fn checked_wire_encoding_requires_the_custom_bit() {
        assert_eq!(NpakEntryKind::Custom(1).checked_to_wire(), None);
        let tag = CUSTOM_TAG_BIT | 1;
        assert_eq!(NpakEntryKind::Custom(tag).checked_to_wire(), Some(tag));
    }

    #[test]
    fn product_compression_has_feature_independent_cache_tags() {
        use crate::ProductCompression;

        assert_eq!(ProductCompression::default(), ProductCompression::Auto);
        assert_eq!(ProductCompression::Auto as u32, 0);
        assert_eq!(ProductCompression::None as u32, 1);
        assert_eq!(ProductCompression::Lz4 as u32, 2);
        assert_eq!(ProductCompression::Zstd as u32, 3);
    }
}
