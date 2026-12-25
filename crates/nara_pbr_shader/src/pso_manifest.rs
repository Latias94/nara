//! GPU-independent pipeline variants that Cook records for prewarming.

use std::{cmp::Ordering, collections::BTreeMap, ops::BitOr, sync::LazyLock};

use nara_asset_core::{AlphaMode, AssetProductRef, BlendMode};
use nara_asset_formats::model::MeshTopology;

use super::MaterialLayoutTier;
use crate::builtin::{MTOON, PBR, PBR_FALLBACK_UNLIT, PBR_LEAN};

mod cooked;
#[cfg(feature = "authoring")]
mod json;

pub use cooked::MAX_PSO_MANIFEST_COOKED_BYTES;
#[cfg(feature = "authoring")]
pub use json::MAX_PSO_MANIFEST_BYTES;

pub const PSO_MANIFEST: &str = "pso_manifest.json";
pub const PSO_MANIFEST_COOKED: &str = "pso_manifest.npso";
const MAX_ENTRIES: usize = 16_384;
const VERSION: u32 = 1;

/// Material coverage used as a pipeline key. Mask thresholds are per draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(rename_all = "snake_case"))]
pub enum PsoAlphaMode {
    Opaque,
    Mask,
    Blend(BlendMode),
}

impl PsoAlphaMode {
    pub const fn blend(self) -> Option<BlendMode> {
        match self {
            Self::Blend(mode) => Some(mode),
            Self::Opaque | Self::Mask => None,
        }
    }
}

impl From<AlphaMode> for PsoAlphaMode {
    fn from(mode: AlphaMode) -> Self {
        match mode {
            AlphaMode::Opaque => Self::Opaque,
            AlphaMode::Mask { .. } => Self::Mask,
            AlphaMode::Blend(mode) => Self::Blend(mode),
        }
    }
}

/// Render passes that can use a logical pipeline variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize))]
#[cfg_attr(feature = "authoring", serde(transparent))]
pub struct PsoPassMask(u8);

impl PsoPassMask {
    pub const MESH: Self = Self(1 << 0);
    pub const DEPTH: Self = Self(1 << 1);
    pub const SHADOW: Self = Self(1 << 2);
    pub const OUTLINE: Self = Self(1 << 3);
    pub const WIREFRAME: Self = Self(1 << 4);
    pub const MTOON_OUTLINE: Self = Self(1 << 5);

    const KNOWN: u8 = Self::MESH.0
        | Self::DEPTH.0
        | Self::SHADOW.0
        | Self::OUTLINE.0
        | Self::WIREFRAME.0
        | Self::MTOON_OUTLINE.0;

    fn from_bits(bits: u8) -> Option<Self> {
        (bits != 0 && bits & !Self::KNOWN == 0).then_some(Self(bits))
    }

    #[must_use]
    pub const fn contains(self, passes: Self) -> bool {
        self.0 & passes.0 == passes.0
    }
}

impl BitOr for PsoPassMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct PsoManifestEntry {
    #[cfg_attr(feature = "authoring", serde(with = "json::TierWire"))]
    pub tier: MaterialLayoutTier,
    pub alpha: PsoAlphaMode,
    #[cfg_attr(feature = "authoring", serde(with = "json::topology_wire"))]
    pub topology: MeshTopology,
    pub double_sided: bool,
    /// Scene-color usage for a custom shader, or transmission for stock Full PBR.
    pub uses_scene_color: bool,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "serde::Deserialize::deserialize")
    )]
    pub custom_shader: Option<AssetProductRef>,
    #[cfg_attr(feature = "authoring", serde(with = "json::digest_wire"))]
    pub shader_digest: Option<[u8; 32]>,
    pub passes: PsoPassMask,
}

type VariantKey = (
    u8,
    PsoAlphaMode,
    u8,
    bool,
    bool,
    Option<AssetProductRef>,
    Option<[u8; 32]>,
);

impl PsoManifestEntry {
    fn key(self) -> VariantKey {
        (
            self.tier as u8,
            self.alpha,
            self.topology as u8,
            self.double_sided,
            self.uses_scene_color,
            self.custom_shader,
            self.shader_digest,
        )
    }
}

impl Ord for PsoManifestEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key()
            .cmp(&other.key())
            .then_with(|| self.passes.cmp(&other.passes))
    }
}

impl PartialOrd for PsoManifestEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A canonical, versioned list of pipeline variants for a cooked build.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct PsoManifest {
    entries: Vec<PsoManifestEntry>,
}

impl PsoManifest {
    /// Sorts variants by their logical fields and unions the passes of identical variants.
    pub fn new(
        entries: impl IntoIterator<Item = PsoManifestEntry>,
    ) -> Result<Self, PsoManifestError> {
        let mut unique = BTreeMap::<_, PsoManifestEntry>::new();
        for entry in entries {
            unique
                .entry(entry.key())
                .and_modify(|existing| existing.passes = existing.passes | entry.passes)
                .or_insert(entry);
            if unique.len() > MAX_ENTRIES {
                return Err(PsoManifestError::Limit);
            }
        }
        Ok(Self {
            entries: unique.into_values().collect(),
        })
    }

    #[must_use]
    pub fn entries(&self) -> &[PsoManifestEntry] {
        &self.entries
    }

    fn from_ordered(entries: Vec<PsoManifestEntry>) -> Result<Self, PsoManifestError> {
        if entries
            .windows(2)
            .any(|pair| pair[0].key() >= pair[1].key())
        {
            return Err(PsoManifestError::Order);
        }
        Ok(Self { entries })
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PsoManifestError {
    #[error("PSO manifest exceeds its size or entry limit")]
    Limit,
    #[error("unsupported PSO manifest version {0}")]
    Version(u32),
    #[error("PSO manifest entries must be unique and in canonical order")]
    Order,
    #[error("invalid cooked PSO manifest: {0}")]
    Format(&'static str),
    #[error("cooked PSO manifest BLAKE3 digest mismatch")]
    Digest,
}

/// Digest of the built-in WGSL used without a custom material shader for this layout tier.
#[must_use]
pub fn stock_shader_digest(tier: MaterialLayoutTier) -> [u8; 32] {
    static DIGESTS: LazyLock<[[u8; 32]; 4]> = LazyLock::new(|| {
        [PBR(), PBR_LEAN(), PBR_FALLBACK_UNLIT(), MTOON()]
            .map(|source| *blake3::hash(source.as_bytes()).as_bytes())
    });
    DIGESTS[tier as usize]
}
