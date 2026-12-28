use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// Compositing of translucent fragments into the destination.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "reflect", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BlendMode {
    #[default]
    #[cfg_attr(feature = "reflect", schema(discriminant = 0))]
    Straight,
    #[cfg_attr(feature = "reflect", schema(discriminant = 1))]
    Premultiplied,
    /// Adds alpha-weighted RGB, while accumulating coverage with source-over alpha.
    #[cfg_attr(feature = "reflect", schema(discriminant = 2))]
    Additive,
}

/// Coverage and compositing for either a 2D or a 3D material.
#[derive(Debug, Default, Clone, Copy)]
#[cfg_attr(feature = "reflect", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlphaMode {
    #[default]
    #[cfg_attr(feature = "reflect", schema(discriminant = 0))]
    Opaque,
    #[cfg_attr(feature = "reflect", schema(discriminant = 1))]
    Mask { cutoff: f32 },
    #[cfg_attr(feature = "reflect", schema(discriminant = 2))]
    Blend(BlendMode),
}

impl AlphaMode {
    pub const fn is_blended(self) -> bool {
        matches!(self, Self::Blend(_))
    }

    /// Includes the exact mask threshold for deterministic pipeline keys.
    pub const fn key(self) -> (u8, u32) {
        match self {
            Self::Opaque => (0, 0),
            Self::Mask { cutoff } => (1, cutoff.to_bits()),
            Self::Blend(blend) => (2, blend as u32),
        }
    }
}

impl PartialEq for AlphaMode {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for AlphaMode {}

impl PartialOrd for AlphaMode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AlphaMode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

impl Hash for AlphaMode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}
