use nara_asset::AssetProductRef;
use nara_core::Vec2;
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_scene::spatial::Transform;

use nara_render_data::RenderLayers;

/// A panel's durable source. Code-first panels attach a live mount separately.
#[derive(Debug, Default, Clone, PartialEq, Eq, SchemaValue)]
pub enum WorldUiSource {
    #[default]
    #[schema(discriminant = 0)]
    External,
    #[schema(discriminant = 1)]
    Document {
        asset: AssetProductRef,
        #[schema(default)]
        template: Option<String>,
    },
}

/// Controls how the panel's local +Z face aligns with the primary 3D camera.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum WorldUiBillboard {
    #[default]
    #[schema(discriminant = 0)]
    None,
    #[schema(discriminant = 1)]
    Spherical,
    #[schema(discriminant = 2)]
    CylindricalY,
}

/// The panel raster size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub struct WorldUiResolution {
    #[schema(range(min_inclusive = 1, max_inclusive = 8192))]
    pub width: u32,
    #[schema(range(min_inclusive = 1, max_inclusive = 8192))]
    pub height: u32,
}

/// A retained UI panel attached to an entity in 3D space.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.WorldUi3d",
    version = 1,
    group = "UI",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform)]
pub struct WorldUi3d {
    pub source: WorldUiSource,
    pub size_meters: Vec2,
    pub resolution: WorldUiResolution,
    pub billboard: WorldUiBillboard,
    pub double_sided: bool,
    pub depth_test: bool,
    pub interactive: bool,
    pub render_layers: RenderLayers,
    pub visible: bool,
}

impl WorldUi3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        // WebGPU's baseline maximum 2D texture dimension.
        crate::validation::require(
            "resolution",
            [self.resolution.width, self.resolution.height]
                .into_iter()
                .all(|v| (1..=8192).contains(&v)),
            "dimensions in 1..=8192",
        )?;
        if !self.size_meters.is_finite() || self.size_meters.x <= 0.0 || self.size_meters.y <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "size_meters",
                "positive finite width and height in meters",
            ));
        }
        Ok(())
    }
}

impl Default for WorldUi3d {
    fn default() -> Self {
        Self::new(
            WorldUiSource::External,
            Vec2::ONE,
            WorldUiResolution {
                width: 256,
                height: 256,
            },
        )
    }
}

impl WorldUi3d {
    #[must_use]
    pub const fn new(
        source: WorldUiSource,
        size_meters: Vec2,
        resolution: WorldUiResolution,
    ) -> Self {
        Self {
            source,
            size_meters,
            resolution,
            billboard: WorldUiBillboard::None,
            double_sided: false,
            depth_test: true,
            interactive: true,
            render_layers: RenderLayers::DEFAULT,
            visible: true,
        }
    }

    #[must_use]
    pub const fn from_document(
        asset: AssetProductRef,
        size_meters: Vec2,
        resolution: WorldUiResolution,
    ) -> Self {
        Self::new(
            WorldUiSource::Document {
                asset,
                template: None,
            },
            size_meters,
            resolution,
        )
    }

    #[must_use]
    pub fn with_template(mut self, name: impl Into<String>) -> Self {
        if let WorldUiSource::Document { template, .. } = &mut self.source {
            *template = Some(name.into());
        }
        self
    }
}
