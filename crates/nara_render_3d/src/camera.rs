use std::f32::consts::{FRAC_PI_3, PI};

use nara_app::{App, CoreStage, PluginError};
use nara_core::{Color, Mat4, Ray3d, Vec2, camera::rh::proj::directx};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, SystemParam,
    bevy_ecs::{error::BevyError, lifecycle::HookContext, world::DeferredWorld},
};
use nara_render_core::{
    ExtractedView, RenderImageTargets, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp,
    ViewMapping3d, ViewportRect, WorldCanvas,
    runtime_integration::RenderExtractSet,
    view::{AdditionalViews, orthographic_half_extents, resolve_viewport},
    viewport_physical_to_clip,
};
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Transform3d, propagate_spatial, propagate_spatial_3d,
};
use nara_window::{PrimaryWindowId, Window};

/// A right-handed projection looking down local `-Z` with local `+Y` up.
/// The near plane maps to depth one and the far plane to depth zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Projection3d {
    Perspective {
        /// Vertical field of view in radians, between zero and π.
        fov_y: f32,
        /// Positive distance to the near plane.
        near: f32,
        /// Distance to the far plane. `None` places it at infinity.
        far: Option<f32>,
    },
    Orthographic {
        /// Full vertical span in world units.
        viewport_height: f32,
        /// Nonnegative distance to the near plane.
        near: f32,
        /// Finite distance to the far plane, greater than `near`.
        far: f32,
    },
}

impl Default for Projection3d {
    fn default() -> Self {
        Self::Perspective {
            fov_y: FRAC_PI_3,
            near: 0.1,
            far: None,
        }
    }
}

impl Projection3d {
    #[must_use]
    pub const fn near(self) -> f32 {
        match self {
            Self::Perspective { near, .. } | Self::Orthographic { near, .. } => near,
        }
    }

    #[must_use]
    pub const fn far(self) -> Option<f32> {
        match self {
            Self::Perspective { far, .. } => far,
            Self::Orthographic { far, .. } => Some(far),
        }
    }

    /// Builds a reverse-Z projection for the viewport's aspect ratio.
    /// Returns `None` for invalid parameters or an empty viewport.
    #[must_use]
    pub fn projection_matrix(self, viewport: ViewportRect) -> Option<Mat4> {
        self.projection_matrix_for_aspect(viewport, None)
    }

    fn projection_matrix_for_aspect(
        self,
        viewport: ViewportRect,
        fixed_aspect: Option<f32>,
    ) -> Option<Mat4> {
        if viewport.extent().is_empty() {
            return None;
        }
        if fixed_aspect.is_some_and(|aspect| !aspect.is_finite() || aspect <= 0.0) {
            return None;
        }
        let matrix = match self {
            Self::Perspective { fov_y, near, far } => {
                if !(0.0 < fov_y && fov_y < PI && near.is_finite() && near > 0.0) {
                    return None;
                }
                let aspect = fixed_aspect
                    .unwrap_or(viewport.physical_width as f32 / viewport.physical_height as f32);
                let mut matrix = directx::perspective_infinite_reverse(fov_y, aspect, near);
                if let Some(far) = far {
                    if !far.is_finite() || far <= near {
                        return None;
                    }
                    // A finite far plane changes only the depth coefficients.
                    let scale = f64::from(near) / (f64::from(far) - f64::from(near));
                    matrix.z_axis.z = scale as f32;
                    matrix.w_axis.z = (f64::from(far) * scale) as f32;
                }
                matrix
            }
            Self::Orthographic {
                viewport_height,
                near,
                far,
            } => {
                if !near.is_finite() || near < 0.0 || !far.is_finite() || far <= near {
                    return None;
                }
                let mut half = orthographic_half_extents(viewport_height, viewport)?;
                if let Some(aspect) = fixed_aspect {
                    half.x = half.y * aspect;
                    if half.x <= 0.0 || !half.x.is_finite() {
                        return None;
                    }
                }
                // Swapping the clip distances reverses the depth range.
                directx::orthographic(-half.x, half.x, -half.y, half.y, far, near)
            }
        };
        matrix.is_finite().then_some(matrix)
    }

    /// Combines the projection with the completed world transform of a camera.
    #[must_use]
    pub fn view_mapping(
        self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
    ) -> Option<ViewMapping3d> {
        self.view_mapping_for_aspect(world_from_camera, viewport, None)
    }

    fn view_mapping_for_aspect(
        self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
        fixed_aspect: Option<f32>,
    ) -> Option<ViewMapping3d> {
        let determinant = world_from_camera.determinant();
        if !world_from_camera.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        ViewMapping3d::new(
            self.projection_matrix_for_aspect(viewport, fixed_aspect)?
                * world_from_camera.inverse(),
        )
    }
}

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
    pub(crate) fn uses_gtao(self) -> bool {
        matches!(self, Self::Lit | Self::AmbientOcclusion)
    }
}

/// A 3D scene camera using the entity's completed [`GlobalTransform3d`].
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform3d, CameraViewIdentity)]
#[component(on_remove = retire_view_identity)]
pub struct Camera3d {
    /// Disabled cameras remain queryable and do not submit views.
    pub enabled: bool,
    pub target: RenderTarget,
    /// `None` fills the target raster. Explicit rectangles are clipped to its known extent.
    /// For windows with a fixed [`WorldCanvas`], the rectangle uses canvas pixels.
    pub viewport: Option<ViewportRect>,
    /// Explicit target clear. `None` defers to the shared view ordering and default clear color.
    pub clear_color: Option<Color>,
    pub projection: Projection3d,
    /// Fixed projection aspect ratio, when authored independently of the destination.
    pub aspect_ratio: Option<f32>,
    pub msaa: MsaaSamples,
    pub shading: CameraShading3d,
    pub order: i32,
}

impl Default for Camera3d {
    fn default() -> Self {
        Self {
            enabled: true,
            target: RenderTarget::default(),
            viewport: None,
            clear_color: None,
            projection: Projection3d::default(),
            aspect_ratio: None,
            msaa: MsaaSamples::default(),
            shading: CameraShading3d::default(),
            order: 0,
        }
    }
}

impl Camera3d {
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

#[derive(Default, Component)]
#[component(clone_behavior = Ignore)]
struct CameraViewIdentity(Option<RenderViewId>);

fn retire_view_identity(mut world: DeferredWorld<'_>, context: HookContext) {
    // Removing a camera can leave its required components on the same entity.
    if let Some(mut identity) = world.get_mut::<CameraViewIdentity>(context.entity) {
        identity.0 = None;
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<AdditionalViews>()?.add_systems(
        CoreStage::Extract,
        (
            propagate_spatial_3d
                .after(propagate_spatial)
                .before(RenderExtractSet::AdditionalViews),
            extract_views
                .in_set(RenderExtractSet::AdditionalViews)
                .in_set(RenderExtractSet::Camera3d),
        ),
    )?;
    Ok(())
}

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, AdditionalViews>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    canvas: Option<Res<'w, WorldCanvas>>,
    windows: Query<'w, 's, &'static Window>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera3d,
            &'static GlobalTransform3d,
            &'static InheritedVisibility,
            &'static mut CameraViewIdentity,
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
    let captured = scene.views.capture(ViewDimension::ThreeD, |views| {
        for (entity, camera, global, visibility, mut identity) in &mut scene.cameras {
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
            ) else {
                continue;
            };
            let mapping = camera
                .view_mapping(global.matrix(), viewport)
                .ok_or(CameraExtractionError::InvalidMapping { entity })?;
            let id = if let Some(id) = identity.0 {
                id
            } else {
                let id = RenderViewId::try_acquire()
                    .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
                identity.0 = Some(id);
                id
            };
            views.push(ExtractedView {
                id,
                camera_entity: entity,
                target: camera.target,
                viewport,
                mapping: mapping.into(),
                order: camera.order,
                load: camera
                    .clear_color
                    .map_or(ViewLoadOp::Load, ViewLoadOp::Clear),
            });
        }
        Ok::<_, CameraExtractionError>(())
    });
    captured.map_err(BevyError::error)
}

#[cfg(test)]
mod tests;
