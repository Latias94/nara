use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, Schema, SchemaValue, TypeSchema,
};
use std::{fmt, str::FromStr};

/// Opt-in camera quality presets. Scale factors are relative to High.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Component, SchemaValue,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RenderQualityTier {
    #[schema(discriminant = 0)]
    Low,
    #[schema(discriminant = 1)]
    Medium,
    #[default]
    #[schema(discriminant = 2)]
    High,
    #[schema(discriminant = 3)]
    Ultra,
}

// Component schemas use named fields. Keep the public component an enum while
// delegating its single authored field to the same codec used by camera settings.
#[derive(Default, Schema)]
#[schema(
    id = "nara.RenderQualityTier",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
struct QualityComponent {
    tier: RenderQualityTier,
}

impl Schema for RenderQualityTier {
    const COMPONENT_ID: &'static str = QualityComponent::COMPONENT_ID;
    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        QualityComponent::type_schema()
    }
    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        Ok(QualityComponent::decode_component(value)?.tier)
    }
    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        QualityComponent { tier: *self }.encode_component()
    }
    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
            QualityComponent { tier: *self }.encode_postcard()
        }
        fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
            Ok(QualityComponent::decode_postcard(bytes)?.tier)
        }
        fn visit_postcard_references(
            &self,
            _: &mut dyn FnMut(nara_reflect::PostcardReference),
        ) -> Result<(), ComponentCodecError> {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected low, medium, high or ultra")]
pub struct ParseRenderQualityError;
impl fmt::Display for RenderQualityTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}
impl FromStr for RenderQualityTier {
    type Err = ParseRenderQualityError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or(ParseRenderQualityError)
    }
}
impl RenderQualityTier {
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Low, Self::Medium, Self::High, Self::Ultra]
            .into_iter()
            .find(|tier| tier.label().eq_ignore_ascii_case(s.trim()))
    }
    const fn label(self) -> &'static str {
        ["low", "medium", "high", "ultra"][self as usize]
    }
    #[must_use]
    pub const fn shadow_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 2.][self as usize]
    }
    #[must_use]
    pub const fn shadow_distance_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn cloud_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn cloud_step_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn foliage_distance_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.25][self as usize]
    }
    #[must_use]
    pub const fn foliage_density_scale(self) -> f32 {
        [0.35, 0.65, 1., 1.25][self as usize]
    }
    #[must_use]
    pub const fn reflection_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn fog_grid_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.25][self as usize]
    }
    #[must_use]
    pub const fn gtao_half_resolution(self) -> bool {
        matches!(self, Self::Low | Self::Medium)
    }
    #[must_use]
    pub const fn gi_enabled(self) -> bool {
        matches!(self, Self::High | Self::Ultra)
    }
    #[must_use]
    pub const fn sscs_enabled(self) -> bool {
        !matches!(self, Self::Low)
    }
}
#[test]
fn tier_round_trip() {
    use RenderQualityTier::*;
    assert_eq!(RenderQualityTier::default(), High);
    for tier in [Low, Medium, High, Ultra] {
        assert_eq!(tier.to_string().parse(), Ok(tier));
        assert_eq!(
            RenderQualityTier::decode_component((&tier.encode_component().unwrap()).into())
                .unwrap(),
            tier
        );
    }
    assert_eq!(RenderQualityTier::parse(" MEDIUM "), Some(Medium));
    assert!(Low.gtao_half_resolution() && !High.gtao_half_resolution());
}
