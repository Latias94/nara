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
    Shader2d,
    Material2d,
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
    /// An indexed walkable 3D surface encoded as HODXBN v1.
    NavMesh3d,
    /// A pre-flattened runtime-instantiable prefab encoded as NPRF.
    Prefab,
    /// A baked 3D animation state/blend graph encoded as NAGR.
    AnimationGraph,
    /// A validated multi-pass 3D material WGSL bundle compiled from `.3d.wesl`.
    Shader3d,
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
    /// An indexed walkable XY surface encoded as HODXBN v1.
    NavMesh2d,
    /// A compressed skeletal and morph animation clip encoded as PCLIP.
    SkeletalClip,
    /// A streaming pose database encoded as PDB0.
    PoseDatabase,
    /// A unified character rig encoded as NCHR.
    CharacterRig,
    /// A cooked NDLG dialogue graph.
    Dialogue,
    /// A cooked NQST quest catalog.
    Quest,
    /// A bounded NVFX effect definition.
    VfxEffect3d,
    /// A cooked KRISIXBN decision bundle.
    AiBundle,
    /// A cooked video manifest with streaming payloads.
    Video,
    /// A deterministic NGLY gameplay catalog.
    Gameplay,
    /// A validated, cooked compute shader WGSL bundle compiled from `.compute.wesl` or `.compute.wgsl`.
    ComputeShader,
    /// A binary skeleton, atlas and page bindings encoded as NSPN.
    Spine2d,
    /// An extension-defined wire tag with [`CUSTOM_TAG_BIT`] set.
    Custom(u64),
}

impl NpakEntryKind {
    /// Returns whether this entry stores a compiled shader asset.
    #[must_use]
    pub const fn is_shader(self) -> bool {
        matches!(
            self,
            Self::Shader2d
                | Self::Shader3d
                | Self::PostProcessShader
                | Self::FretShader
                | Self::ComputeShader
        )
    }

    /// Per-product admission limit from ADR-015 and ADR-019. Caller limits may be stricter.
    #[must_use]
    pub const fn default_max_product_bytes(self) -> Option<usize> {
        match self {
            Self::AiBundle | Self::Gameplay => Some(16 * 1024 * 1024),
            _ => None,
        }
    }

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
            Self::Shader2d => 3,
            Self::Material2d => 4,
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
            Self::NavMesh3d => 19,
            Self::Prefab => 20,
            Self::AnimationGraph => 21,
            Self::Shader3d => 22,
            Self::LocalizationCatalog => 23,
            Self::DataTable => 24,
            Self::Timeline => 25,
            Self::Mesh2d => 26,
            Self::AudioMix => 27,
            Self::Heightfield => 28,
            Self::NavMesh2d => 29,
            Self::SkeletalClip => 30,
            Self::PoseDatabase => 31,
            Self::CharacterRig => 32,
            Self::Dialogue => 33,
            Self::Quest => 34,
            Self::VfxEffect3d => 35,
            Self::AiBundle => 36,
            Self::Video => 37,
            Self::Gameplay => 38,
            // Tag 39 is intentionally reserved by the G6 wire-tag contract.
            Self::ComputeShader => 40,
            Self::Spine2d => 41,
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
            3 => Some(Self::Shader2d),
            4 => Some(Self::Material2d),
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
            19 => Some(Self::NavMesh3d),
            20 => Some(Self::Prefab),
            21 => Some(Self::AnimationGraph),
            22 => Some(Self::Shader3d),
            23 => Some(Self::LocalizationCatalog),
            24 => Some(Self::DataTable),
            25 => Some(Self::Timeline),
            26 => Some(Self::Mesh2d),
            27 => Some(Self::AudioMix),
            28 => Some(Self::Heightfield),
            29 => Some(Self::NavMesh2d),
            30 => Some(Self::SkeletalClip),
            31 => Some(Self::PoseDatabase),
            32 => Some(Self::CharacterRig),
            33 => Some(Self::Dialogue),
            34 => Some(Self::Quest),
            35 => Some(Self::VfxEffect3d),
            36 => Some(Self::AiBundle),
            37 => Some(Self::Video),
            38 => Some(Self::Gameplay),
            // Tag 39 is intentionally reserved by the G6 wire-tag contract.
            40 => Some(Self::ComputeShader),
            41 => Some(Self::Spine2d),
            _ => Self::custom_raw(tag),
        }
    }

    fn builtin_name(self) -> Option<&'static str> {
        Some(match self {
            Self::Scene => "scene",
            Self::Image => "image",
            Self::Shader2d => "shader2d",
            Self::Material2d => "material2d",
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
            Self::NavMesh3d => "nav_mesh3d",
            Self::Prefab => "prefab",
            Self::AnimationGraph => "animation_graph",
            Self::Shader3d => "shader3d",
            Self::LocalizationCatalog => "localization_catalog",
            Self::DataTable => "data_table",
            Self::Timeline => "timeline",
            Self::Mesh2d => "mesh2d",
            Self::AudioMix => "audio_mix",
            Self::Heightfield => "heightfield",
            Self::NavMesh2d => "nav_mesh2d",
            Self::SkeletalClip => "skeletal_clip",
            Self::PoseDatabase => "pose_database",
            Self::CharacterRig => "character_rig",
            Self::Dialogue => "dialogue",
            Self::Quest => "quest",
            Self::VfxEffect3d => "vfx_effect3d",
            Self::AiBundle => "ai_bundle",
            Self::Video => "video",
            Self::Gameplay => "gameplay",
            Self::ComputeShader => "compute_shader",
            Self::Spine2d => "spine2d",
            Self::Custom(_) => return None,
        })
    }

    /// Parses a canonical built-in kind name (matching [`fmt::Display`]).
    #[must_use]
    pub fn from_builtin_name(name: &str) -> Option<Self> {
        Some(match name {
            "scene" => Self::Scene,
            "image" => Self::Image,
            "shader2d" => Self::Shader2d,
            "material2d" => Self::Material2d,
            "raw" => Self::Raw,
            "audio" => Self::Audio,
            "font" => Self::Font,
            "tile_set" => Self::TileSet,
            "sprite_animation" => Self::SpriteAnimation,
            "property_animation" => Self::PropertyAnimation,
            "mesh" => Self::Mesh,
            "skeleton" => Self::Skeleton,
            "material3d" => Self::Material3d,
            "model" => Self::Model,
            "post_process_shader" => Self::PostProcessShader,
            "fret_bundle" => Self::FretBundle,
            "fret_atlas" => Self::FretAtlas,
            "fret_shader" => Self::FretShader,
            "nav_mesh3d" => Self::NavMesh3d,
            "prefab" => Self::Prefab,
            "animation_graph" => Self::AnimationGraph,
            "shader3d" => Self::Shader3d,
            "localization_catalog" => Self::LocalizationCatalog,
            "data_table" => Self::DataTable,
            "timeline" => Self::Timeline,
            "mesh2d" => Self::Mesh2d,
            "audio_mix" => Self::AudioMix,
            "heightfield" => Self::Heightfield,
            "nav_mesh2d" => Self::NavMesh2d,
            "skeletal_clip" => Self::SkeletalClip,
            "pose_database" => Self::PoseDatabase,
            "character_rig" => Self::CharacterRig,
            "dialogue" => Self::Dialogue,
            "quest" => Self::Quest,
            "vfx_effect3d" => Self::VfxEffect3d,
            "ai_bundle" => Self::AiBundle,
            "video" => Self::Video,
            "gameplay" => Self::Gameplay,
            "compute_shader" => Self::ComputeShader,
            "spine2d" => Self::Spine2d,
            _ => return None,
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
#[path = "../tests/unit/entry_kind.rs"]
mod tests;
