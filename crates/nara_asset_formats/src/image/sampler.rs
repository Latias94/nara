//! Sampling, addressing and anisotropy constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum FilterMode {
    Nearest,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MipmapFilterMode {
    Nearest,
    Linear,
    BaseOnly,
}

impl MipmapFilterMode {
    pub(crate) const fn tag(self) -> u8 {
        match self {
            Self::Nearest => 0,
            Self::Linear => 1,
            Self::BaseOnly => 2,
        }
    }

    pub(crate) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Nearest),
            1 => Some(Self::Linear),
            2 => Some(Self::BaseOnly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum AddressMode {
    ClampToEdge,
    Repeat,
    MirrorRepeat,
}

/// A requested anisotropy limit from 1× (off) to 16×.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(into = "u8", try_from = "u8"))]
pub struct AnisotropyClamp(u8);

impl AnisotropyClamp {
    pub const OFF: Self = Self(1);
    pub const MAX: Self = Self(16);

    /// Rejects values outside `1..=16`.
    pub const fn new(value: u8) -> Result<Self, InvalidAnisotropyClamp> {
        if value >= Self::OFF.0 && value <= Self::MAX.0 {
            Ok(Self(value))
        } else {
            Err(InvalidAnisotropyClamp(value))
        }
    }

    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for AnisotropyClamp {
    fn default() -> Self {
        Self::OFF
    }
}

impl TryFrom<u8> for AnisotropyClamp {
    type Error = InvalidAnisotropyClamp;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<AnisotropyClamp> for u8 {
    fn from(clamp: AnisotropyClamp) -> Self {
        clamp.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("sampler anisotropy clamp must be in 1..=16, found {0}")]
pub struct InvalidAnisotropyClamp(u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SamplerDescriptor {
    pub min_filter: FilterMode,
    pub mag_filter: FilterMode,
    pub mipmap_filter: MipmapFilterMode,
    pub address_mode_u: AddressMode,
    pub address_mode_v: AddressMode,
    /// Requested anisotropy. It is used only when all three filters are linear.
    #[cfg_attr(feature = "serde", serde(default))]
    pub anisotropy_clamp: AnisotropyClamp,
}

impl SamplerDescriptor {
    pub const LINEAR_CLAMP: Self = Self {
        min_filter: FilterMode::Linear,
        mag_filter: FilterMode::Linear,
        mipmap_filter: MipmapFilterMode::Linear,
        address_mode_u: AddressMode::ClampToEdge,
        address_mode_v: AddressMode::ClampToEdge,
        anisotropy_clamp: AnisotropyClamp::OFF,
    };

    pub const NEAREST_CLAMP: Self = Self {
        min_filter: FilterMode::Nearest,
        mag_filter: FilterMode::Nearest,
        mipmap_filter: MipmapFilterMode::Nearest,
        address_mode_u: AddressMode::ClampToEdge,
        address_mode_v: AddressMode::ClampToEdge,
        anisotropy_clamp: AnisotropyClamp::OFF,
    };

    /// Returns the limit allowed by these filters without changing the authored descriptor.
    #[must_use]
    pub const fn effective_anisotropy_clamp(self) -> AnisotropyClamp {
        match (self.min_filter, self.mag_filter, self.mipmap_filter) {
            (FilterMode::Linear, FilterMode::Linear, MipmapFilterMode::Linear) => {
                self.anisotropy_clamp
            }
            _ => AnisotropyClamp::OFF,
        }
    }
}

impl Default for SamplerDescriptor {
    fn default() -> Self {
        Self::LINEAR_CLAMP
    }
}
