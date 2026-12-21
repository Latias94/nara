//! 3D camera and view extraction contracts.

use std::collections::{HashMap, HashSet};

use nara_app::{App, CoreStage, PluginError};
use nara_core::{Color, Mat4, Ray3d, Vec2, Vec3, ViewMapping3d, ViewportRect};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam, SystemSet,
    bevy_ecs::error::BevyError,
};
pub use nara_render_data::Projection3d;
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, InheritedVisibility, SpatialExtractSet, Transform},
};
use nara_window::{PrimaryWindowId, Window};

use nara_render_core::{
    ExtractedView, NormalizedViewport, RenderImageTargets, RenderTarget, ViewDimension, ViewLoadOp,
    WorldCanvas,
    runtime_integration::RenderExtractSet,
    view::{AdditionalViews, CameraViewIdentity, RenderWorldOrigin, resolve_viewport},
    viewport_physical_to_clip,
};

/// Multisample coverage for a 3D camera's color and depth attachments.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MsaaSamples {
    #[default]
    Off,
    X4,
}

impl MsaaSamples {
    #[must_use]
    pub const fn count(self) -> u32 {
        match self {
            Self::Off => 1,
            Self::X4 => 4,
        }
    }
}

/// Selects how a camera displays 3D mesh surfaces.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum CameraShading3d {
    /// Use the authored material, lights, shadows, and fog.
    #[default]
    Lit = 0,
    /// Show base color with the material's alpha coverage.
    Unlit = 1,
    /// Draw mesh edges against the opaque depth prepass.
    Wireframe = 4,
    /// Encode the mapped world-space normal from -1..=1 into RGB.
    Normals = 2,
    /// Show material occlusion and the opaque surface's GTAO visibility, when enabled.
    AmbientOcclusion = 3,
}

impl CameraShading3d {
    pub fn uses_gtao(self) -> bool {
        matches!(self, Self::Lit | Self::AmbientOcclusion)
    }
}

/// Requests a temporal reset on the next submitted frame for the camera entity.
/// Insert a fresh value on an entity to request another cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Component)]
pub struct CameraCut3d(u64);

impl Default for CameraCut3d {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_CUT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_CUT.fetch_add(1, Ordering::Relaxed))
    }
}

impl CameraCut3d {
    pub const fn revision(self) -> u64 {
        self.0
    }
}

/// Requests a lighting history reset on the next submitted frame for this camera.
/// Insert a fresh component when lighting changes discontinuously.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Component)]
pub struct CameraLightingCut3d(u64);

impl Default for CameraLightingCut3d {
    fn default() -> Self {
        Self(CameraCut3d::default().revision())
    }
}

impl CameraLightingCut3d {
    pub const fn revision(self) -> u64 {
        self.0
    }
}

/// Entities excluded from a camera's rendering in addition to its render-layer filter.
#[derive(Debug, Default, Clone, PartialEq, Eq, Component)]
pub struct CameraEntityExclusions3d(pub HashSet<Entity>);

/// A 3D scene camera using the entity's completed [`GlobalTransform`].
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform, CameraIdentity)]
#[component(on_remove = CameraIdentity::retire)]
pub struct Camera3d {
    /// Disabled cameras remain queryable and do not submit views.
    pub enabled: bool,
    pub target: RenderTarget,
    /// Explicit rectangles are clipped to the target raster or fixed [`WorldCanvas`].
    pub viewport: Option<ViewportRect>,
    /// Resolves against the current raster when `viewport` is `None`.
    /// With neither viewport set, the camera fills the available raster.
    pub normalized_viewport: Option<NormalizedViewport>,
    /// Explicit target clear. `None` defers to the shared view ordering and default clear color.
    pub clear_color: Option<Color>,
    /// Restricts the explicit `clear_color` to the camera's viewport.
    pub viewport_clear: bool,
    pub projection: Projection3d,
    /// Fixed projection aspect ratio, when authored independently of the destination.
    pub aspect_ratio: Option<f32>,
    pub msaa: MsaaSamples,
    pub shading: CameraShading3d,
    pub order: i32,
    /// Exposure compensation in EV stops. A value of `1.0` doubles scene-linear brightness.
    pub exposure: f32,
    /// Most recent explicit cut requested through [`Self::reset_history`].
    pub history_cut: Option<CameraCut3d>,
}

impl Default for Camera3d {
    fn default() -> Self {
        Self {
            enabled: true,
            target: RenderTarget::default(),
            viewport: None,
            normalized_viewport: None,
            clear_color: None,
            viewport_clear: false,
            projection: Projection3d::default(),
            aspect_ratio: None,
            msaa: MsaaSamples::default(),
            shading: CameraShading3d::default(),
            order: 0,
            exposure: 0.0,
            history_cut: None,
        }
    }
}

impl Camera3d {
    /// Finishes the builder with a render-layer component for spawning the entity.
    #[must_use]
    pub fn into_layered_bundle(self, layers: RenderLayers) -> (Self, RenderLayers) {
        (self, layers)
    }

    #[must_use]
    pub const fn without_clear_color(mut self) -> Self {
        self.clear_color = None;
        self
    }

    #[must_use]
    pub const fn with_viewport(mut self, viewport: ViewportRect) -> Self {
        self.normalized_viewport = None;
        self.viewport = Some(viewport);
        self
    }

    #[must_use]
    pub const fn with_msaa(mut self, msaa: MsaaSamples) -> Self {
        self.msaa = msaa;
        self
    }

    #[must_use]
    pub const fn with_shading(mut self, shading: CameraShading3d) -> Self {
        self.shading = shading;
        self
    }

    /// Projects into the resolved raster viewport, preserving reverse-Z depth and fixed aspect.
    /// Points beyond the far plane extrapolate. Behind-camera points, points before the
    /// orthographic near plane, empty viewports and non-finite results return `None`.
    #[must_use]
    pub fn world_to_viewport(
        &self,
        world_point: Vec3,
        camera_transform: Mat4,
        viewport: ViewportRect,
    ) -> Option<Vec3> {
        let mapping = self.view_mapping(camera_transform, viewport)?;
        nara_render_core::view::world_to_viewport_3d(mapping, viewport, world_point)
    }

    /// Invalidates temporal history when this camera next submits a frame.
    pub fn reset_history(&mut self) {
        self.history_cut = Some(CameraCut3d::default());
    }

    #[must_use]
    pub const fn with_normalized_viewport(mut self, viewport: NormalizedViewport) -> Self {
        self.viewport = None;
        self.normalized_viewport = Some(viewport);
        self
    }

    /// Restores the full available raster, clearing both viewport overrides.
    #[must_use]
    pub const fn without_viewport(mut self) -> Self {
        self.viewport = None;
        self.normalized_viewport = None;
        self
    }

    #[must_use]
    pub const fn with_viewport_clear(mut self, enabled: bool) -> Self {
        self.viewport_clear = enabled;
        self
    }

    #[must_use]
    pub const fn with_projection(mut self, projection: Projection3d) -> Self {
        self.projection = projection;
        self
    }

    /// Sets a clear color. `None` restores the default clear behavior for the target.
    #[must_use]
    pub fn with_clear_color(mut self, color: impl Into<Option<Color>>) -> Self {
        self.clear_color = color.into();
        self
    }

    #[must_use]
    pub const fn with_order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }

    #[must_use]
    pub const fn with_target(mut self, target: RenderTarget) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    #[must_use]
    pub const fn with_exposure(mut self, exposure: f32) -> Self {
        self.exposure = exposure;
        self
    }

    /// Combines the camera projection and its authored aspect ratio with a world transform.
    #[must_use]
    pub fn view_mapping(
        &self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
    ) -> Option<ViewMapping3d> {
        self.projection
            .view_mapping_for_aspect(world_from_camera, viewport, self.aspect_ratio)
    }

    /// Unprojects a raster pixel using the resolved viewport, with the origin on the near plane.
    /// Use [`ExtractedView::viewport_to_ray`] when working with a captured frame.
    #[must_use]
    pub fn viewport_to_ray(
        &self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
        point: Vec2,
    ) -> Option<Ray3d> {
        self.view_mapping(world_from_camera, viewport)?
            .ray(viewport_physical_to_clip(viewport, point)?)
    }
}

/// A presentation-only camera pose, projection and local offset for the next extraction.
#[derive(Clone, Copy, Debug)]
pub struct CameraShotOverride3d {
    pub world_from_camera: Mat4,
    pub projection: Projection3d,
    pub local_offset: Option<Mat4>,
}

impl CameraShotOverride3d {
    fn mapping(
        self,
        camera: &Camera3d,
        fallback: Mat4,
        viewport: ViewportRect,
    ) -> Option<ViewMapping3d> {
        let shot = camera.with_projection(self.projection);
        let pose = self.world_from_camera;
        self.local_offset
            .and_then(|offset| shot.view_mapping(pose * offset, viewport))
            .or_else(|| shot.view_mapping(pose, viewport))
            .or_else(|| {
                self.local_offset
                    .and_then(|offset| camera.view_mapping(fallback * offset, viewport))
            })
            .or_else(|| camera.view_mapping(fallback, viewport))
    }
}

/// Per-camera overrides consumed by the next view extraction.
#[derive(Default, Resource)]
pub struct CameraShotOverrides3d(HashMap<Entity, CameraShotOverride3d>);

impl CameraShotOverrides3d {
    pub fn insert(&mut self, entity: Entity, shot: CameraShotOverride3d) {
        self.0.insert(entity, shot);
    }

    /// Reports whether extraction has consumed every pending override.
    #[cfg(feature = "test-support")]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Ordering seam for presentation-only camera producers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Camera3dExtractSet {
    PrepareOverrides,
    ExtractViews,
}

#[derive(Default, Resource)]
struct CameraExtractionInstalled;

type CameraIdentity = CameraViewIdentity<Camera3d>;

pub fn install_camera3d_extraction(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<CameraExtractionInstalled>() {
        return Ok(());
    }
    app.init_resource::<CameraExtractionInstalled>()?
        .init_resource::<AdditionalViews>()?
        .init_resource::<CameraShotOverrides3d>()?
        .insert_resource(RenderWorldOrigin(|world| {
            world
                .get_resource::<WorldOriginOffset3d>()
                .map_or([0.0; 3], |origin| origin.accumulated_offset)
        }))?
        .configure_sets(
            CoreStage::Extract,
            RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
        )?
        .configure_sets(
            CoreStage::Extract,
            (
                Camera3dExtractSet::PrepareOverrides,
                Camera3dExtractSet::ExtractViews,
            )
                .chain()
                .in_set(SpatialExtractSet::Camera3d)
                .in_set(RenderExtractSet::Camera3d)
                .in_set(RenderExtractSet::AdditionalViews),
        )?
        .add_systems(
            CoreStage::Extract,
            (
                clear_shot_overrides
                    .before(Camera3dExtractSet::PrepareOverrides)
                    .in_set(SpatialExtractSet::Camera3d)
                    .in_set(RenderExtractSet::Camera3d)
                    .in_set(RenderExtractSet::AdditionalViews),
                extract_views.in_set(Camera3dExtractSet::ExtractViews),
            ),
        )?;
    Ok(())
}

fn clear_shot_overrides(mut overrides: ResMut<CameraShotOverrides3d>) {
    overrides.0.clear();
}

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, AdditionalViews>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    canvas: Option<Res<'w, WorldCanvas>>,
    windows: Query<'w, 's, &'static Window>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    world_origin: Option<Res<'w, WorldOriginOffset3d>>,
    overrides: ResMut<'w, CameraShotOverrides3d>,
    presentation: Option<Res<'w, nara_render_data::CameraPresentationPoses3d>>,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera3d,
            &'static GlobalTransform,
            &'static InheritedVisibility,
            &'static mut CameraIdentity,
        ),
    >,
}

#[derive(Debug, thiserror::Error)]
enum CameraExtractionError {
    #[error("3D camera entity {entity:?} has an invalid transform or projection")]
    InvalidMapping { entity: Entity },
    #[error("3D camera entity {entity:?} has no available view identity")]
    IdentityUnavailable { entity: Entity },
}

fn extract_views(mut scene: CameraExtraction) -> Result<(), BevyError> {
    let primary_window = scene.primary_window.as_deref().map(|resource| resource.0);
    let canvas = scene.canvas.as_deref().copied();
    let overrides = &mut scene.overrides.0;
    let captured = scene.views.capture(ViewDimension::ThreeD, |views| {
        for (entity, camera, global, visibility, identity) in &mut scene.cameras {
            if !camera.enabled || !visibility.get() {
                continue;
            }
            let Some(viewport) = resolve_viewport(
                camera.target,
                camera.viewport,
                primary_window,
                scene.windows.iter(),
                canvas,
                scene.image_targets.as_deref(),
            )
            .and_then(|rect| match (camera.viewport, camera.normalized_viewport) {
                (None, Some(normalized)) => normalized.resolve(rect.extent()),
                _ => Some(rect),
            }) else {
                continue;
            };
            let pose = scene
                .presentation
                .as_deref()
                .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global));
            let mapping = match overrides.get(&entity) {
                Some(shot) => shot.mapping(camera, pose.into(), viewport),
                None => camera.view_mapping(pose.into(), viewport),
            };
            let mapping = mapping.ok_or(CameraExtractionError::InvalidMapping { entity })?;
            let id = CameraIdentity::acquire(identity)
                .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
            views.push(ExtractedView {
                id,
                camera_entity: entity,
                target: camera.target,
                viewport,
                mapping: mapping.into(),
                order: camera.order,
                load: match camera.clear_color {
                    Some(color) if camera.viewport_clear => ViewLoadOp::ClearViewport(color),
                    Some(color) => ViewLoadOp::Clear(color),
                    None => ViewLoadOp::Load,
                },
            });
        }
        Ok::<_, CameraExtractionError>(())
    });
    overrides.clear();
    if captured.is_ok() {
        scene.views.set_world_origin_offset(
            scene
                .world_origin
                .as_deref()
                .map_or([0.0; 3], |origin| origin.accumulated_offset),
        );
    }
    captured.map_err(BevyError::error)
}

#[cfg(test)]
#[path = "../tests/unit/camera/tests.rs"]
mod tests;
