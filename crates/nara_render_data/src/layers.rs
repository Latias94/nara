use nara_core::RenderLayerMask;
use nara_ecs::Component;
use nara_reflect::Schema;

/// ECS component wrapping [`RenderLayerMask`] to control which cameras, lights, and passes
/// match an entity.
///
/// Up to 64 independent layers (`0..64`) are supported. Entities without an explicit
/// `RenderLayers` component are treated as belonging to [`RenderLayers::DEFAULT`] (layer `0`).
#[derive(Component, Schema, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[schema(
    id = "nara.RenderLayers",
    version = 1,
    group = "Rendering",
    bitmask(bits = 64, registry = "render_layers"),
    default,
    authoring_initial
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct RenderLayers(pub RenderLayerMask);

impl Default for RenderLayers {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl From<RenderLayerMask> for RenderLayers {
    fn from(mask: RenderLayerMask) -> Self {
        Self(mask)
    }
}

impl From<RenderLayers> for RenderLayerMask {
    fn from(layers: RenderLayers) -> Self {
        layers.0
    }
}

impl RenderLayers {
    /// Total number of supported render layers (`0..64`).
    pub const MAX_LAYERS: u8 = RenderLayerMask::MAX_LAYERS;
    /// Layer `0`, used by default when an entity omits [`RenderLayers`].
    pub const DEFAULT: Self = Self(RenderLayerMask::DEFAULT);
    /// Matches every render layer.
    pub const ALL: Self = Self(RenderLayerMask::ALL);
    /// Matches no render layer.
    pub const NONE: Self = Self(RenderLayerMask::NONE);

    /// Constructs a component containing only `layer`. Out-of-range layer indices yield [`Self::NONE`].
    #[must_use]
    pub const fn layer(layer: u8) -> Self {
        Self(RenderLayerMask::layer(layer))
    }

    /// Constructs a component from a pure [`RenderLayerMask`].
    #[must_use]
    pub const fn from_mask(mask: RenderLayerMask) -> Self {
        Self(mask)
    }

    /// Constructs a component from raw layer bits.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(RenderLayerMask::from_bits(bits))
    }

    /// Constructs a component containing all valid layer indices in `layers`.
    #[must_use]
    pub fn from_layers(layers: &[u8]) -> Self {
        Self(RenderLayerMask::from_layers(layers))
    }

    /// Returns the underlying ECS-independent [`RenderLayerMask`].
    #[must_use]
    pub const fn mask(self) -> RenderLayerMask {
        self.0
    }

    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0.bits()
    }

    /// Returns a copy with `layer` enabled. Out-of-range indices are ignored.
    #[must_use]
    pub const fn with(self, layer: u8) -> Self {
        Self(self.0.with(layer))
    }

    /// Returns a copy with `layer` cleared. Out-of-range indices are ignored.
    #[must_use]
    pub const fn without(self, layer: u8) -> Self {
        Self(self.0.without(layer))
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0.union(other.0))
    }

    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0.intersection(other.0))
    }

    /// Returns `true` when both masks share at least one layer.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0.intersects(other.0)
    }

    /// Returns `true` when `layer` is enabled in this mask.
    #[must_use]
    pub const fn contains(self, layer: u8) -> bool {
        self.0.contains(layer)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// Iterates enabled layer indices in ascending order.
    pub fn iter(self) -> impl Iterator<Item = u8> {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::{RenderLayerMask, RenderLayers};

    #[test]
    fn render_layers_matches_mask_semantics() {
        let mask = RenderLayers::layer(0).with(3).with(63).with(64);
        assert!(mask.contains(0));
        assert!(mask.contains(3));
        assert!(mask.contains(63));
        assert!(!mask.contains(64));
        assert_eq!(mask.iter().collect::<Vec<_>>(), vec![0, 3, 63]);

        let other = RenderLayers::from_layers(&[2, 3]);
        assert!(mask.intersects(other));
        assert_eq!(mask.intersection(other), RenderLayers::layer(3));
        assert!(!mask.without(3).intersects(other));
        assert!(RenderLayers::NONE.is_empty());
        assert!(RenderLayers::ALL.intersects(RenderLayers::DEFAULT));
        assert_eq!(RenderLayerMask::from(mask), mask.mask());
    }

    #[test]
    fn render_layers_schema_and_codecs_round_trip() {
        use nara_reflect::{
            BitmaskPatch, ComponentSchemaCatalog, ComponentValue, ComponentValueShape, FieldPath,
            Schema,
        };

        let schemas = crate::builtin_render_data_schemas().unwrap();
        let schema = schemas
            .iter()
            .find(|schema| schema.id().as_str() == RenderLayers::COMPONENT_ID)
            .unwrap()
            .clone();
        assert_eq!(schema.id().as_str(), RenderLayers::COMPONENT_ID);
        assert_eq!(
            schema.fields()[0].shape(),
            &ComponentValueShape::bitmask_with_registry(64, "render_layers")
        );
        ComponentSchemaCatalog::from_components(schemas).unwrap();

        let mut layers = RenderLayers::layer(0).with(5).with(63);
        let encoded = layers.encode_component().unwrap();
        assert_eq!(encoded, ComponentValue::U64(layers.bits()));
        assert_eq!(
            RenderLayers::decode_component((&encoded).into()).unwrap(),
            layers
        );

        let patched_bits = BitmaskPatch {
            set: 1_u64 << 2,
            clear: 1_u64 << 5,
        }
        .apply(layers.bits(), 64)
        .unwrap();
        layers
            .set_field(&FieldPath::empty(), ComponentValue::U64(patched_bits))
            .unwrap();
        assert_eq!(layers, RenderLayers::layer(0).with(2).with(63));

        #[cfg(feature = "cooked")]
        {
            let native = layers.encode_postcard().unwrap();
            let dynamic = schema
                .encode_postcard_value(&layers.encode_component().unwrap())
                .unwrap();
            assert_eq!(native, dynamic);
            assert_eq!(RenderLayers::decode_postcard(&dynamic).unwrap(), layers);
        }
    }
}
