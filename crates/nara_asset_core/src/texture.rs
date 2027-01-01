//! Target policy and enabled texture features, independent of any graphics API.
use crate::AssetProductRef;
use std::{collections::BTreeSet, fmt, str::FromStr};

/// Image requirements for a single source bundle. Multiple consumers
/// contribute by union, independently of traversal order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TextureConstraints {
    /// Hard constraints from exact-pixel consumers, even if the image is also a mask.
    pub rgba8: BTreeSet<AssetProductRef>,
    /// Material masks default to lossless storage, including masks that can never pass.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "BTreeSet::is_empty")
    )]
    pub masks: BTreeSet<AssetProductRef>,
    /// Passing alpha codes for an external primary raster used as a mask.
    pub alpha_cutoffs: BTreeSet<u8>,
    /// True if at least one primary mask consumer cannot pass at any 8-bit alpha value.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "std::ops::Not::not")
    )]
    pub unpassable_mask: bool,
}

impl TextureConstraints {
    /// Only an explicit, verified cutout encode may relax a material constraint.
    pub fn requires_rgba8(&self, product: AssetProductRef, explicit_cutout: bool) -> bool {
        self.rgba8.contains(&product) || (!explicit_cutout && self.masks.contains(&product))
    }

    /// Distinct thresholds cannot share a single coverage adjustment. In that
    /// case retain the unscaled, lossless RGBA8 mip chain.
    pub fn alpha_cutoff(&self) -> Option<u8> {
        if self.unpassable_mask {
            return None;
        }
        self.alpha_cutoffs
            .first()
            .copied()
            .filter(|_| self.alpha_cutoffs.len() == 1)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "String")
)]
pub enum TextureProfile {
    /// Use the source importer's policy.
    #[default]
    Default,
    Rgba8,
    Bc,
    Bc7,
    Astc,
    Etc2,
}

impl TextureProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Rgba8 => "rgba8",
            Self::Bc => "bc",
            Self::Bc7 => "bc7",
            Self::Astc => "astc",
            Self::Etc2 => "etc2",
        }
    }
}

impl fmt::Display for TextureProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown texture profile {0:?}, expected default, rgba8, bc, bc7, astc or etc2")]
pub struct UnknownTextureProfile(pub String);

#[cfg(feature = "serde")]
impl serde::Serialize for TextureProfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl TryFrom<String> for TextureProfile {
    type Error = UnknownTextureProfile;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl FromStr for TextureProfile {
    type Err = UnknownTextureProfile;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        [
            Self::Default,
            Self::Rgba8,
            Self::Bc,
            Self::Bc7,
            Self::Astc,
            Self::Etc2,
        ]
        .into_iter()
        .find(|p| p.as_str() == value)
        .ok_or_else(|| UnknownTextureProfile(value.into()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureFamily {
    Bc,
    Astc,
    Etc2,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextureCapabilities {
    pub bc: bool,
    pub astc: bool,
    pub etc2: bool,
}

impl TextureCapabilities {
    pub fn insert(&mut self, family: TextureFamily) {
        match family {
            TextureFamily::Bc => self.bc = true,
            TextureFamily::Astc => self.astc = true,
            TextureFamily::Etc2 => self.etc2 = true,
        }
    }
    pub const fn supports(self, required: Self) -> bool {
        (!required.bc || self.bc) && (!required.astc || self.astc) && (!required.etc2 || self.etc2)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TexturePackageKind {
    NpakArchive,
    WebManifest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TexturePackage<T> {
    pub required: TextureCapabilities,
    pub source: T,
    pub kind: TexturePackageKind,
    /// Lowercase BLAKE3 hex of the published entry point.
    pub archive_digest: String,
}

/// Entries are in host preference order. Supply uncompressed alternatives explicitly.
pub fn select_compatible_package<T>(
    candidates: &[TexturePackage<T>],
    enabled: TextureCapabilities,
) -> Option<&TexturePackage<T>> {
    compatible_package_index(candidates, enabled).map(|i| &candidates[i])
}

/// Index zero selects the preferred package. Larger indices identify fallbacks.
pub fn compatible_package_index<T>(
    candidates: &[TexturePackage<T>],
    enabled: TextureCapabilities,
) -> Option<usize> {
    candidates.iter().position(|p| enabled.supports(p.required))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_round_trip_and_selection_requires_every_enabled_family() {
        for name in ["default", "rgba8", "bc", "bc7", "astc", "etc2"] {
            assert_eq!(name.parse::<TextureProfile>().unwrap().to_string(), name);
        }
        assert!("BC".parse::<TextureProfile>().is_err());
        let none = TextureCapabilities::default();
        let bc = TextureCapabilities { bc: true, ..none };
        let both = TextureCapabilities { etc2: true, ..bc };
        let packages = [
            TexturePackage {
                kind: TexturePackageKind::NpakArchive,
                archive_digest: String::new(),
                required: both,
                source: 1,
            },
            TexturePackage {
                kind: TexturePackageKind::NpakArchive,
                archive_digest: String::new(),
                required: bc,
                source: 2,
            },
            TexturePackage {
                kind: TexturePackageKind::NpakArchive,
                archive_digest: String::new(),
                required: none,
                source: 3,
            },
        ];
        for (enabled, index) in [(both, 0), (bc, 1), (none, 2)] {
            assert_eq!(
                select_compatible_package(&packages, enabled),
                Some(&packages[index])
            );
        }
        assert_eq!(select_compatible_package(&packages[..2], none), None);
        assert_eq!(
            select_compatible_package(&packages[2..], both),
            Some(&packages[2])
        );
    }
}
