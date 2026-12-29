//! Window- and asset-free view types shared by headless camera producers and the frame host.

use nara_core::{Color, Ray3d, Vec2, Vec3};
use nara_ecs::{Component, Entity, Resource, SystemSet, World};

use crate::{
    RenderTarget, RenderViewId, ViewMapping2d, ViewMapping3d, ViewportRect,
    viewport_clip_to_physical, viewport_physical_to_clip, world_to_viewport_3d,
};

/// Schedule order for renderers that contribute views and systems that consume completed views.
/// Write shared view inputs before [`Self::AdditionalViews`] so producers and the frame host
/// read the same target configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum RenderExtractSet {
    /// Camera and other view producers run here after their spatial inputs are ready.
    AdditionalViews,
    /// The 3D producer writes its contribution before the 2D producer.
    PbrViews,
    /// The frame host combines contributions for view consumers.
    Views,
    /// Publish scene-wide resources for the completed views before camera overrides freeze.
    PublishSceneResources,
}

/// Independent camera contributions for the shared frame extractor.
/// Each producer owns one dimension and publishes its complete list during extraction.
#[derive(Debug, Default, Resource)]
pub struct AdditionalViews {
    two_d: ViewContribution,
    three_d: ViewContribution,
    world_origin_offset: Option<[f64; 3]>,
}

#[derive(Debug, Default)]
struct ViewContribution {
    views: Vec<ExtractedView>,
    failed: bool,
}

impl AdditionalViews {
    /// Records the origin shared by the views from this extraction.
    pub fn set_world_origin_offset(&mut self, offset: [f64; 3]) {
        self.world_origin_offset = Some(offset);
    }

    #[cfg(feature = "runtime")]
    pub(crate) const fn world_origin_offset(&self) -> Option<[f64; 3]> {
        self.world_origin_offset
    }

    /// Replaces one dimension's contribution, including when it has no views this frame.
    /// A failed capture marks that contribution unavailable until the next successful capture.
    pub fn capture<E>(
        &mut self,
        dimension: ViewDimension,
        extract: impl FnOnce(&mut Vec<ExtractedView>) -> Result<(), E>,
    ) -> Result<(), E> {
        let contribution = match dimension {
            ViewDimension::TwoD => &mut self.two_d,
            ViewDimension::ThreeD => &mut self.three_d,
        };
        contribution.failed = true;
        contribution.views.clear();
        extract(&mut contribution.views)?;
        contribution.failed = false;
        Ok(())
    }

    /// Appends auxiliary views to a dimension whose primary capture succeeded this frame.
    pub fn extend(
        &mut self,
        dimension: ViewDimension,
        extra: impl IntoIterator<Item = ExtractedView>,
    ) {
        let contribution = match dimension {
            ViewDimension::TwoD => &mut self.two_d,
            ViewDimension::ThreeD => &mut self.three_d,
        };
        if !contribution.failed {
            contribution.views.extend(extra);
        }
    }

    /// Returns a contribution, or `None` when its most recent capture failed.
    #[must_use]
    pub fn views(&self, dimension: ViewDimension) -> Option<&[ExtractedView]> {
        let contribution = match dimension {
            ViewDimension::TwoD => &self.two_d,
            ViewDimension::ThreeD => &self.three_d,
        };
        (!contribution.failed).then_some(contribution.views.as_slice())
    }
}

/// Samples the world origin for frames assembled without a captured view collection.
#[derive(Resource)]
pub struct RenderWorldOrigin(pub fn(&World) -> [f64; 3]);

/// A view's spatial mapping, independent of its destination and pass order.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::large_enum_variant)] // ViewMapping is Copy; boxing ViewMapping3d would break Copy.
pub enum ViewMapping {
    TwoD(ViewMapping2d),
    ThreeD(ViewMapping3d),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewDimension {
    TwoD,
    ThreeD,
}

impl From<ViewMapping2d> for ViewMapping {
    fn from(mapping: ViewMapping2d) -> Self {
        Self::TwoD(mapping)
    }
}

impl From<ViewMapping3d> for ViewMapping {
    fn from(mapping: ViewMapping3d) -> Self {
        Self::ThreeD(mapping)
    }
}

/// Color attachment operation.
///
/// [`Self::Clear`] affects the entire target, including outside the viewport.
/// [`Self::ClearViewport`] preserves pixels outside the view's viewport and clears only inside it,
/// enabling split-screen and picture-in-picture cameras with independent clear colors and MSAA.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewLoadOp {
    Clear(Color),
    ClearViewport(Color),
    Load,
}

impl ViewLoadOp {
    /// Returns whether pixels outside the view's viewport must be preserved across this view.
    #[must_use]
    pub const fn preserves_outside(self) -> bool {
        matches!(self, Self::Load | Self::ClearViewport(_))
    }

    /// Returns the explicit clear color for full-target or viewport-scoped clears.
    #[must_use]
    pub const fn clear_color(self) -> Option<Color> {
        match self {
            Self::Clear(color) | Self::ClearViewport(color) => Some(color),
            Self::Load => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedView {
    pub id: RenderViewId,
    pub camera_entity: Entity,
    pub view_layers: crate::RenderLayerMask,
    pub target: RenderTarget,
    pub viewport: ViewportRect,
    pub mapping: ViewMapping,
    pub order: i32,
    pub load: ViewLoadOp,
}

/// Selects a renderer for a camera. Attach this component to select a custom pipeline.
/// Cameras without a selection use the stock pipeline for their projection dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Component)]
pub struct ViewPipelineId(&'static str);

impl ViewPipelineId {
    pub const RENDER_2D: Self = Self::new("nara.render.2d");
    pub const RENDER_3D: Self = Self::new("nara.render.3d");

    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    pub const fn for_dimension(dimension: ViewDimension) -> Self {
        match dimension {
            ViewDimension::TwoD => Self::RENDER_2D,
            ViewDimension::ThreeD => Self::RENDER_3D,
        }
    }
}

impl ExtractedView {
    /// Resolves the pipeline selected by the camera in the submission's world.
    pub fn pipeline(&self, world: &World) -> ViewPipelineId {
        world
            .get::<ViewPipelineId>(self.camera_entity)
            .copied()
            .unwrap_or_else(|| ViewPipelineId::for_dimension(self.dimension()))
    }

    /// Assembles a view once its camera identity, viewport, and projection are resolved.
    #[allow(clippy::too_many_arguments)]
    pub fn from_camera(
        id: RenderViewId,
        camera_entity: Entity,
        view_layers: crate::RenderLayerMask,
        target: RenderTarget,
        viewport: ViewportRect,
        mapping: impl Into<ViewMapping>,
        order: i32,
        clear_color: Option<Color>,
    ) -> Self {
        Self {
            id,
            camera_entity,
            view_layers,
            target,
            viewport,
            mapping: mapping.into(),
            order,
            load: clear_color.map_or(ViewLoadOp::Load, ViewLoadOp::Clear),
        }
    }

    #[must_use]
    pub const fn dimension(&self) -> ViewDimension {
        match self.mapping {
            ViewMapping::TwoD(_) => ViewDimension::TwoD,
            ViewMapping::ThreeD(_) => ViewDimension::ThreeD,
        }
    }

    #[must_use]
    pub const fn mapping_2d(&self) -> Option<ViewMapping2d> {
        match self.mapping {
            ViewMapping::TwoD(mapping) => Some(mapping),
            ViewMapping::ThreeD(_) => None,
        }
    }

    #[must_use]
    pub const fn mapping_3d(&self) -> Option<ViewMapping3d> {
        match self.mapping {
            ViewMapping::TwoD(_) => None,
            ViewMapping::ThreeD(mapping) => Some(mapping),
        }
    }

    #[must_use]
    pub fn world_to_viewport(&self, point: Vec2) -> Option<Vec2> {
        Some(viewport_clip_to_physical(
            self.viewport,
            self.mapping_2d()?.world_to_clip(point),
        ))
    }

    #[must_use]
    pub fn viewport_to_world(&self, point: Vec2) -> Option<Vec2> {
        let clip = viewport_physical_to_clip(self.viewport, point)?;
        Some(self.mapping_2d()?.clip_to_world(clip))
    }

    /// Projects a 3D point to physical pixels and reverse-Z depth.
    #[must_use]
    pub fn world_to_viewport_3d(&self, point: Vec3) -> Option<Vec3> {
        world_to_viewport_3d(self.mapping_3d()?, self.viewport, point)
    }

    #[must_use]
    pub fn viewport_to_ray(&self, point: Vec2) -> Option<Ray3d> {
        self.mapping_3d()?
            .ray(viewport_physical_to_clip(self.viewport, point)?)
    }
}
