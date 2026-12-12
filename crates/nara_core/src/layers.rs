//! Render and collision layer masks independent from ECS and reflection.

/// Value-level 64-bit bitmask controlling which cameras, lights, and passes match an entity.
///
/// Up to 64 independent layers (`0..64`) are supported. Layer `0` is [`Self::DEFAULT`].
/// This type carries no ECS or reflection dependencies so low-level rendering and physics
/// crates can pass masks without depending on higher-level scene or component crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct RenderLayerMask(u64);

impl Default for RenderLayerMask {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl RenderLayerMask {
    /// Total number of supported render layers (`0..64`).
    pub const MAX_LAYERS: u8 = 64;
    /// Layer `0`, used by default when an entity omits an explicit layer mask.
    pub const DEFAULT: Self = Self(1);
    /// Matches every render layer.
    pub const ALL: Self = Self(u64::MAX);
    /// Matches no render layer.
    pub const NONE: Self = Self(0);

    /// Constructs a mask containing only `layer`. Out-of-range layer indices yield [`Self::NONE`].
    #[must_use]
    pub const fn layer(layer: u8) -> Self {
        if layer < Self::MAX_LAYERS {
            Self(1u64 << layer)
        } else {
            Self::NONE
        }
    }

    /// Constructs a mask from raw layer bits.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Constructs a mask containing all valid layer indices in `layers`.
    #[must_use]
    pub fn from_layers(layers: &[u8]) -> Self {
        let mut mask = Self::NONE;
        for &layer in layers {
            mask = mask.with(layer);
        }
        mask
    }

    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Returns a copy with `layer` enabled. Out-of-range indices are ignored.
    #[must_use]
    pub const fn with(self, layer: u8) -> Self {
        if layer < Self::MAX_LAYERS {
            Self(self.0 | (1u64 << layer))
        } else {
            self
        }
    }

    /// Returns a copy with `layer` cleared. Out-of-range indices are ignored.
    #[must_use]
    pub const fn without(self, layer: u8) -> Self {
        if layer < Self::MAX_LAYERS {
            Self(self.0 & !(1u64 << layer))
        } else {
            self
        }
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns `true` when both masks share at least one layer.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns `true` when `layer` is enabled in this mask.
    #[must_use]
    pub const fn contains(self, layer: u8) -> bool {
        layer < Self::MAX_LAYERS && (self.0 & (1u64 << layer)) != 0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Iterates enabled layer indices in ascending order.
    pub fn iter(self) -> impl Iterator<Item = u8> {
        let mut remaining = self.0;
        std::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            let index = remaining.trailing_zeros() as u8;
            remaining &= remaining - 1;
            Some(index)
        })
    }
}

/// The 32 collision layers supported by both physics backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollisionLayerMask(pub u32);

impl CollisionLayerMask {
    pub const MAX_LAYERS: u8 = 32;
    pub const NONE: Self = Self(0);
    pub const DEFAULT: Self = Self(1);
    pub const ALL: Self = Self(u32::MAX);

    /// Out-of-range layer indices yield an empty mask.
    #[must_use]
    pub const fn layer(layer: u8) -> Self {
        if layer < Self::MAX_LAYERS {
            Self(1u32 << layer)
        } else {
            Self::NONE
        }
    }

    /// Builds a mask from the valid indices in `layers`.
    #[must_use]
    pub fn from_layers(layers: impl IntoIterator<Item = u8>) -> Self {
        layers.into_iter().fold(Self::NONE, Self::with)
    }

    #[must_use]
    pub const fn with(self, layer: u8) -> Self {
        self.union(Self::layer(layer))
    }

    #[must_use]
    pub const fn without(self, layer: u8) -> Self {
        Self(self.0 & !Self::layer(layer).0)
    }

    #[must_use]
    pub const fn contains(self, layer: u8) -> bool {
        self.intersects(Self::layer(layer))
    }

    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl Default for CollisionLayerMask {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::{CollisionLayerMask, RenderLayerMask};

    #[test]
    fn layer_mask_operations_and_iteration() {
        let mask = RenderLayerMask::layer(0).with(3).with(63).with(64);
        assert!(mask.contains(0));
        assert!(mask.contains(3));
        assert!(mask.contains(63));
        assert!(!mask.contains(64));
        assert_eq!(mask.iter().collect::<Vec<_>>(), vec![0, 3, 63]);

        let other = RenderLayerMask::from_layers(&[2, 3]);
        assert!(mask.intersects(other));
        assert_eq!(mask.intersection(other), RenderLayerMask::layer(3));
        assert!(!mask.without(3).intersects(other));
        assert!(RenderLayerMask::NONE.is_empty());
        assert!(RenderLayerMask::ALL.intersects(RenderLayerMask::DEFAULT));
    }

    #[test]
    fn collision_masks_combine_layers_without_out_of_range_shifts() {
        let default = CollisionLayerMask::default();
        let other = CollisionLayerMask::from_layers([3, 31, 31, 32, 255]);
        let mask = default.union(other);
        assert_eq!(default, CollisionLayerMask::layer(0));
        assert_eq!(mask, default.with(3).with(31));
        assert!(mask.contains(31));
        assert!(!mask.contains(32));
        assert_eq!(mask.with(32).without(255), mask);
        assert_eq!(mask.without(0), other);
        assert!(!other.intersects(default));
        assert!(CollisionLayerMask::ALL.intersects(other));
        assert!(CollisionLayerMask::layer(32).is_empty());
    }
}
