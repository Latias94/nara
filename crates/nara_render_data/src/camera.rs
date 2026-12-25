use crate::{CameraProjection, RenderLayers};
use nara_core::{Color, Mat3, Mat4, Ray3d, Vec2, Vec3, ViewMapping3d, ViewportRect};
use nara_ecs::{Component, Entity, Resource, bevy_ecs::entity::EntityHashMap};
use nara_render_frame::{
    CameraViewIdentity, ViewMapping2d, viewport_clip_to_physical, viewport_physical_to_clip,
    world_to_viewport_3d,
};
pub use nara_render_frame::{NormalizedViewport, PixelArtPreset2d, RenderTarget};
use nara_scene::{
    components::{CameraKind, CameraShadingSource, CameraSource},
    spatial::{GlobalTransform, Transform},
};
type CameraIdentity = CameraViewIdentity<Camera>;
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

#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(Transform, CameraIdentity)]
#[component(on_remove = CameraIdentity::retire)]
#[cfg_attr(feature = "runtime", component(on_discard = hydration::release))]
pub struct Camera {
    pub enabled: bool,
    pub target: RenderTarget,
    pub viewport: Option<ViewportRect>,
    pub normalized_viewport: Option<NormalizedViewport>,
    pub clear_color: Option<Color>,
    pub viewport_clear: bool,
    pub order: i32,
    pub render_layers: RenderLayers,
    pub projection: CameraProjection,
    pub pipeline: CameraPipeline,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CameraPipeline {
    Flat2d(Flat2dCameraConfig), // tag 0
    Pbr3d(Pbr3dCameraConfig),   // tag 1
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Flat2dCameraConfig {
    pub pixel_art: Option<PixelArtPreset2d>,
    pub parallax: bool,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pbr3dCameraConfig {
    pub aspect_ratio: Option<f32>,
    pub msaa: MsaaSamples,
    pub shading: CameraShading3d,
    pub exposure: f32,
    pub history_cut: Option<CameraCut3d>,
}
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("unsupported camera pipeline {0:?}")]
pub struct UnsupportedCameraPipeline(pub CameraKind);
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum CameraError {
    #[error("camera {entity:?}: invalid {field}")]
    Invalid { entity: Entity, field: &'static str },
    #[error(transparent)]
    Unsupported(#[from] UnsupportedCameraPipeline),
    #[error("camera {0:?}: source conflicts with runtime edits")]
    Conflict(Entity),
}
impl Default for Flat2dCameraConfig {
    fn default() -> Self {
        Self {
            pixel_art: None,
            parallax: true,
        }
    }
}
impl Default for Pbr3dCameraConfig {
    fn default() -> Self {
        Self {
            aspect_ratio: None,
            msaa: MsaaSamples::Off,
            shading: CameraShading3d::Lit,
            exposure: 0.,
            history_cut: None,
        }
    }
}
impl Default for Camera {
    fn default() -> Self {
        Self::flat_2d()
    }
}
impl Camera {
    pub fn flat_2d() -> Self {
        Self {
            enabled: true,
            target: RenderTarget::PrimaryWindow,
            viewport: None,
            normalized_viewport: None,
            clear_color: None,
            viewport_clear: false,
            order: 0,
            render_layers: RenderLayers::DEFAULT,
            projection: CameraProjection::Orthographic {
                height: 720.,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            },
            pipeline: CameraPipeline::Flat2d(Default::default()),
        }
    }
    pub fn pbr_3d() -> Self {
        Self {
            projection: CameraProjection::default(),
            pipeline: CameraPipeline::Pbr3d(Default::default()),
            ..Self::flat_2d()
        }
    }
    pub fn pixel_art(preset: PixelArtPreset2d) -> Result<Self, CameraError> {
        let mut camera = Self::flat_2d();
        camera.flat_mut().unwrap().pixel_art = Some(preset);
        if let CameraProjection::Orthographic { height, .. } = &mut camera.projection {
            *height = preset.virtual_resolution.y as f32;
        }
        camera.validate(Entity::PLACEHOLDER)?;
        Ok(camera)
    }
    pub fn kind(&self) -> CameraKind {
        match self.pipeline {
            CameraPipeline::Flat2d(_) => CameraKind::Flat2d,
            CameraPipeline::Pbr3d(_) => CameraKind::Pbr3d,
        }
    }
    pub fn flat(&self) -> Option<&Flat2dCameraConfig> {
        if let CameraPipeline::Flat2d(v) = &self.pipeline {
            Some(v)
        } else {
            None
        }
    }
    pub fn flat_mut(&mut self) -> Option<&mut Flat2dCameraConfig> {
        if let CameraPipeline::Flat2d(v) = &mut self.pipeline {
            Some(v)
        } else {
            None
        }
    }
    pub fn pbr(&self) -> Option<&Pbr3dCameraConfig> {
        if let CameraPipeline::Pbr3d(v) = &self.pipeline {
            Some(v)
        } else {
            None
        }
    }
    pub fn pbr_mut(&mut self) -> Option<&mut Pbr3dCameraConfig> {
        if let CameraPipeline::Pbr3d(v) = &mut self.pipeline {
            Some(v)
        } else {
            None
        }
    }
    render_setters!(
        with_enabled(enabled: bool),
        with_render_layers(render_layers: RenderLayers)
    );
    pub fn reset_history(&mut self) {
        if let Some(p) = self.pbr_mut() {
            p.history_cut = Some(CameraCut3d::default());
        }
    }
    pub fn try_with_projection(
        mut self,
        projection: CameraProjection,
    ) -> Result<Self, CameraError> {
        self.projection = projection;
        self.validate(Entity::PLACEHOLDER)?;
        Ok(self)
    }
    pub fn validate(&self, entity: Entity) -> Result<(), CameraError> {
        let invalid = |field| CameraError::Invalid { entity, field };
        if self.viewport.is_some_and(|v| {
            self.normalized_viewport.is_some()
                || v.extent().is_empty()
                || v.physical_x.checked_add(v.physical_width).is_none()
                || v.physical_y.checked_add(v.physical_height).is_none()
        }) {
            return Err(invalid("viewport"));
        }
        if self
            .clear_color
            .is_some_and(|c| ![c.r, c.g, c.b, c.a].into_iter().all(f32::is_finite))
        {
            return Err(invalid("clear_color"));
        }
        if let Some(f) = self.flat() {
            if f.pixel_art
                .is_some_and(|p| p.virtual_resolution.min_element() == 0)
            {
                return Err(invalid("pixel_art"));
            }
            if matches!(self.projection, CameraProjection::Perspective { .. }) {
                return Err(invalid("projection"));
            }
        }
        if self.pbr().is_some_and(|p| !p.exposure.is_finite()) {
            return Err(invalid("exposure"));
        }
        self.projection
            .projection_matrix_for_aspect(
                ViewportRect::new(0, 0, 1, 1).unwrap(),
                self.pbr().and_then(|p| p.aspect_ratio),
            )
            .ok_or(invalid("projection"))?;
        Ok(())
    }
    pub fn try_mapping_2d(
        &self,
        entity: Entity,
        pose: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Result<ViewMapping2d, CameraError> {
        self.validate(entity)?;
        self.mapping_2d(pose, viewport).ok_or(CameraError::Invalid {
            entity,
            field: "flat_xy_basis",
        })
    }
    pub fn try_mapping_3d(
        &self,
        entity: Entity,
        pose: Mat4,
        viewport: ViewportRect,
    ) -> Result<ViewMapping3d, CameraError> {
        self.validate(entity)?;
        self.mapping_3d(pose, viewport).ok_or(CameraError::Invalid {
            entity,
            field: "world_from_camera",
        })
    }
    pub fn mapping_2d(
        &self,
        pose: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Option<ViewMapping2d> {
        self.flat()?;
        self.validate(Entity::PLACEHOLDER).ok()?;
        let CameraProjection::Orthographic { height, zoom, .. } = self.projection else {
            return None;
        };
        let (origin, x, y, _) = pose.affine_2d_axes();
        ViewMapping2d::orthographic_lens(
            Mat3::from_cols(x.extend(0.), y.extend(0.), origin.extend(1.)),
            height,
            zoom,
            viewport,
        )
    }
    pub fn mapping_3d(&self, pose: Mat4, viewport: ViewportRect) -> Option<ViewMapping3d> {
        self.validate(Entity::PLACEHOLDER).ok()?;
        self.projection
            .view_mapping_for_aspect(pose, viewport, self.pbr()?.aspect_ratio)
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

    pub fn screen_to_world(
        &self,
        screen_pos: Vec2,
        transform: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Option<Vec2> {
        let clip = viewport_physical_to_clip(viewport, screen_pos)?;
        let world = self.mapping_2d(transform, viewport)?.clip_to_world(clip);
        world.is_finite().then_some(world)
    }

    /// Projects a point to target raster pixels with the supplied pose and resolved viewport.
    #[must_use]
    pub fn world_to_screen(
        &self,
        world_pos: Vec2,
        transform: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Option<Vec2> {
        let screen = viewport_clip_to_physical(
            viewport,
            self.mapping_2d(transform, viewport)?
                .world_to_clip(world_pos),
        );
        screen.is_finite().then_some(screen)
    }

    pub fn world_to_viewport(
        &self,
        world_point: Vec3,
        camera_transform: Mat4,
        viewport: ViewportRect,
    ) -> Option<Vec3> {
        let mapping = self.mapping_3d(camera_transform, viewport)?;
        world_to_viewport_3d(mapping, viewport, world_point)
    }

    pub fn viewport_to_ray(
        &self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
        point: Vec2,
    ) -> Option<Ray3d> {
        self.mapping_3d(world_from_camera, viewport)?
            .ray(viewport_physical_to_clip(viewport, point)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShotOverride {
    Flat(ViewMapping2d),
    Pbr {
        world_from_camera: Mat4,
        projection: CameraProjection,
        local_offset: Option<Mat4>,
    },
}
#[derive(Default, Resource)]
pub struct CameraShotOverrides(EntityHashMap<ShotOverride>);
impl CameraShotOverrides {
    pub fn insert(&mut self, e: Entity, v: ShotOverride) {
        self.0.insert(e, v);
    }
    pub fn get(&self, e: Entity) -> Option<&ShotOverride> {
        self.0.get(&e)
    }
    pub fn clear(&mut self) {
        self.0.clear()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Camera {
    pub fn from_source(
        source: &CameraSource,
        layers: Option<RenderLayers>,
    ) -> Result<Self, nara_reflect::ComponentCodecError> {
        source.validate()?;
        let projection = match source.height() {
            Some(height) => CameraProjection::Orthographic {
                height,
                zoom: source.zoom,
                near: source.near,
                far: source.far.unwrap_or(1000.),
            },
            None => CameraProjection::Perspective {
                fov_y: source.fov_y,
                near: source.near,
                far: source.far,
            },
        };
        let pipeline = match source.pipeline {
            CameraKind::Flat2d => CameraPipeline::Flat2d(Flat2dCameraConfig {
                pixel_art: source.pixel_art.map(|v| PixelArtPreset2d {
                    virtual_resolution: nara_core::UVec2::new(v.width, v.height),
                    integer_scaling: v.integer_scaling,
                    pixel_snap: v.pixel_snap,
                    nearest_sampling: v.nearest_sampling,
                }),
                parallax: source.parallax,
            }),
            CameraKind::Pbr3d => CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                aspect_ratio: source.aspect_ratio,
                msaa: if source.msaa_4x {
                    MsaaSamples::X4
                } else {
                    MsaaSamples::Off
                },
                shading: match source.shading {
                    CameraShadingSource::Lit => CameraShading3d::Lit,
                    CameraShadingSource::Unlit => CameraShading3d::Unlit,
                    CameraShadingSource::Normals => CameraShading3d::Normals,
                    CameraShadingSource::AmbientOcclusion => CameraShading3d::AmbientOcclusion,
                    CameraShadingSource::Wireframe => CameraShading3d::Wireframe,
                },
                exposure: source.exposure,
                history_cut: None,
            }),
        };
        Ok(Self {
            enabled: source.enabled,
            viewport: source
                .viewport
                .and_then(|v| ViewportRect::new(v.x, v.y, v.width, v.height)),
            normalized_viewport: source
                .normalized_viewport
                .and_then(|v| NormalizedViewport::from_edges(v.left, v.top, v.right, v.bottom)),
            clear_color: source.clear_color,
            viewport_clear: source.viewport_clear,
            order: source.order,
            render_layers: RenderLayers::from_bits(
                source.effective_layers(layers.map(|v| v.bits())),
            ),
            projection,
            pipeline,
            target: RenderTarget::PrimaryWindow,
        })
    }
    /// Only accepted hydration state may gate a physical camera.
    #[cfg(feature = "runtime")]
    pub fn is_active(
        &self,
        binding: Option<&CameraBinding>,
        visibility: Option<&nara_scene::spatial::InheritedVisibility>,
        disabled: bool,
    ) -> bool {
        self.enabled
            && !disabled
            && binding.is_none_or(CameraBinding::accepted_enabled)
            && visibility.is_none_or(|v| v.get())
    }
}
#[derive(Resource, Default)]
pub struct CameraPipelines(u8);
impl CameraPipelines {
    pub fn register(&mut self, kind: CameraKind) {
        self.0 |= 1 << kind as u8;
    }
    pub fn require(&self, kind: CameraKind) -> Result<(), UnsupportedCameraPipeline> {
        if self.0 & (1 << kind as u8) != 0 {
            Ok(())
        } else {
            Err(UnsupportedCameraPipeline(kind))
        }
    }
}
#[cfg(feature = "runtime")]
mod hydration;
#[cfg(feature = "runtime")]
pub use hydration::*;
#[cfg(feature = "runtime")]
mod pbr_views;
#[cfg(feature = "runtime")]
pub use pbr_views::*;
