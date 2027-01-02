//! Headless PBR camera dispatch, per-view visibility filters, and presentation-only shot resolution.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use nara_app::{App, CoreStage, PluginError};
use nara_core::{BoundingSphere, Mat4, ViewMapping3d, ViewportRect};
use nara_ecs::{
    Component, Disabled, Entity, Has, IntoScheduleConfigs, Query, Res, ResMut, Resource,
    SystemParam, World, bevy_ecs::error::BevyError,
};
use nara_render_frame::{
    AdditionalViews, ExtractedView, PbrViewSet, RenderExtractSet, RenderViewId, RenderWorldOrigin,
    ResolvedViewExtents, ViewDimension, ViewLoadOp,
};
use nara_scene::{
    WorldOriginOffset3d,
    components::CameraKind,
    spatial::{Frustum, GlobalTransform, InheritedVisibility, SpatialExtractSet},
};

use nara_render_data::{
    Camera, CameraBinding, CameraError, CameraIdentity, CameraPipeline, CameraPipelines,
    CameraPresentationPoses, CameraProjection, CameraShotOverrides, RenderLayers, ShotOverride,
    install_camera_preparation,
};

use crate::{DepthOfFieldSettings, TemporalUpscaler};

use nara_render_frame::view_values::{OverrideSnapshot, ViewOverrides};
use nara_render_settings::{TemporalCameraRequest, UpscalerRequest, ViewTemporalCuts};

#[derive(Default, Resource)]
struct PendingUpscalers(
    HashMap<RenderViewId, UpscalerRequest>,
    HashMap<RenderViewId, TemporalCameraRequest>,
    HashMap<RenderViewId, ViewTemporalCuts>,
    HashMap<RenderViewId, Entity>,
);

fn freeze_requests(world: &mut World) -> Result<(), BevyError> {
    let mut pending = std::mem::take(&mut *world.resource_mut::<PendingUpscalers>());
    // Auxiliary producers join after the regular camera query. Freeze their requests
    // with the same generation as their image dependencies.
    if let Some(merged) = world.get_resource::<nara_render_frame::view_values::MergedCameraViews>()
    {
        for &(id, entity) in &merged.cameras {
            if !pending.3.contains_key(&id)
                && let Some(policy) = world.get::<TemporalUpscaler>(entity)
            {
                pending
                    .0
                    .insert(id, policy.freeze(id).map_err(BevyError::error)?);
            }
        }
    }
    let mut exemptions = ViewOverrides::default();
    exemptions.begin(world.resource::<OverrideSnapshot>().generation());
    for (id, entity) in pending.3.drain() {
        exemptions.insert(
            id,
            nara_render_settings::CameraOriginExempt(nara_scene::spatial::is_origin_exempt(
                world, entity,
            )),
        );
    }
    let mut snapshot = world.resource_mut::<OverrideSnapshot>();
    snapshot.capture(&exemptions);
    let mut requests = ViewOverrides::default();
    requests.begin(snapshot.generation());
    for (view, request) in pending.0.drain() {
        requests.insert(view, request);
    }
    snapshot.capture(&requests);
    let mut cameras = ViewOverrides::default();
    cameras.begin(snapshot.generation());
    for (view, camera) in pending.1.drain() {
        cameras.insert(view, camera);
    }
    snapshot.capture(&cameras);
    let mut cuts = ViewOverrides::default();
    cuts.begin(snapshot.generation());
    for (view, revisions) in pending.2.drain() {
        cuts.insert(view, revisions);
    }
    snapshot.capture(&cuts);
    *world.resource_mut::<PendingUpscalers>() = pending;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("invalid upscaler request for view {view:?}: {source}")]
pub struct InvalidUpscalerRequest {
    pub view: RenderViewId,
    pub source: nara_reflect::ComponentCodecError,
}
impl TemporalUpscaler {
    pub fn freeze(self, view: RenderViewId) -> Result<UpscalerRequest, InvalidUpscalerRequest> {
        UpscalerRequest::new(self.scale, self.backend, self.admission)
            .map_err(|source| InvalidUpscalerRequest { view, source })
    }
}

/// Extra exclusions for an individual camera, independent of the layer mask.
#[derive(Debug, Default, Clone, PartialEq, Eq, Component)]
pub struct CameraEntityExclusions3d(pub HashSet<Entity>);

/// Geometry that actually produced a view, including any accepted local offset.
#[derive(Clone, Copy, Debug)]
pub struct PbrViewPose {
    pub projection: CameraProjection,
    pub world_from_camera: Mat4,
    pub unshaken: Mat4,
}

#[derive(Resource, Default)]
pub struct PbrViewPoses(pub HashMap<RenderViewId, PbrViewPose>);

/// Optics published in [`PbrViewSet::PrepareOverrides`] after focus tracking and shot blending.
/// Only the three optical fields are read. Enabling DoF and its blur budget remain independent.
#[derive(Resource, Default)]
pub struct ActiveCameraLenses(pub HashMap<Entity, DepthOfFieldSettings>);

/// Frozen per-view visibility filters captured during 3D camera extraction.
#[derive(Default, Resource)]
pub struct FrozenVisibility(pub(crate) HashMap<RenderViewId, ViewVisibility>);

/// Per-view render-layer and entity-exclusion filter for 3D draws.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ViewVisibility {
    pub layers: RenderLayers,
    excluded_entities: Option<Arc<HashSet<Entity>>>,
}

impl ViewVisibility {
    pub fn capture(world: &World, view: &ExtractedView) -> Self {
        if let Some(visibility) = world
            .get_resource::<FrozenVisibility>()
            .and_then(|views| views.0.get(&view.id))
        {
            return visibility.clone();
        }
        Self::with_layers(
            world,
            view.camera_entity,
            RenderLayers::from_mask(view.view_layers),
        )
    }

    pub fn with_layers(world: &World, camera: Entity, layers: RenderLayers) -> Self {
        Self::freeze(layers, world.get::<CameraEntityExclusions3d>(camera))
    }

    pub(crate) fn freeze(
        layers: RenderLayers,
        exclusions: Option<&CameraEntityExclusions3d>,
    ) -> Self {
        Self {
            layers,
            excluded_entities: exclusions
                .filter(|set| !set.0.is_empty())
                .map(|set| Arc::new(set.0.clone())),
        }
    }

    pub fn layers(&self) -> RenderLayers {
        self.layers
    }

    pub fn sees(&self, entity: Entity, layers: RenderLayers) -> bool {
        self.layers.intersects(layers)
            && self
                .excluded_entities
                .as_ref()
                .is_none_or(|set| !set.contains(&entity))
    }

    pub fn sees_sphere(
        &self,
        entity: Entity,
        layers: RenderLayers,
        bounds: Option<(&Frustum, BoundingSphere)>,
    ) -> bool {
        self.sees(entity, layers)
            && bounds.is_none_or(|(frustum, sphere)| frustum.intersects_sphere(sphere))
    }
}

impl From<RenderLayers> for ViewVisibility {
    fn from(layers: RenderLayers) -> Self {
        Self {
            layers,
            excluded_entities: None,
        }
    }
}

fn resolve_shot(
    camera: &Camera,
    fallback: Mat4,
    viewport: ViewportRect,
    shot: Option<&ShotOverride>,
) -> Option<(ViewMapping3d, PbrViewPose)> {
    let (directed, offset) = match shot.copied() {
        Some(ShotOverride::Pbr {
            world_from_camera,
            projection,
            local_offset,
        }) => (Some((world_from_camera, projection)), local_offset),
        _ => (None, None),
    };
    for (unshaken, projection) in directed.into_iter().chain([(fallback, camera.projection)]) {
        let candidate = Camera {
            projection,
            ..*camera
        };
        for world_from_camera in offset.map(|m| unshaken * m).into_iter().chain([unshaken]) {
            if let Some(mapping) = candidate.mapping_3d(world_from_camera, viewport) {
                return Some((
                    mapping,
                    PbrViewPose {
                        projection,
                        world_from_camera,
                        unshaken,
                    },
                ));
            }
        }
    }
    None
}

#[derive(Default, Resource)]
struct CameraExtractionInstalled;

/// Installs headless PBR view extraction into `CoreStage::Extract`.
///
/// Reads [`ResolvedViewExtents`] when the runtime canvas resolver is installed and falls back to
/// explicit camera viewports in pure-headless worlds without `nara_window`.
pub fn install_pbr_view_extraction(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<CameraExtractionInstalled>() {
        return Ok(());
    }
    install_camera_preparation(app)?;
    crate::install_atmosphere_3d(app)?;
    app.init_resource::<CameraPipelines>()?
        .init_resource::<PbrViewPoses>()?
        .init_resource::<PendingUpscalers>()?
        .init_resource::<FrozenVisibility>()?
        .init_resource::<ActiveCameraLenses>()?
        .init_resource::<CameraExtractionInstalled>()?
        .init_resource::<AdditionalViews>()?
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
            (PbrViewSet::PrepareOverrides, PbrViewSet::ExtractViews)
                .chain()
                .in_set(SpatialExtractSet::PbrViews)
                .in_set(RenderExtractSet::PbrViews)
                .in_set(RenderExtractSet::AdditionalViews),
        )?
        .add_systems(
            CoreStage::Extract,
            (
                (|mut lenses: ResMut<ActiveCameraLenses>| lenses.0.clear())
                    .in_set(SpatialExtractSet::PrepareCamera),
                extract_views.in_set(PbrViewSet::ExtractViews),
                freeze_requests
                    .in_set(nara_render_frame::view_values::CameraCanvasSet::Freeze)
                    .after(nara_render_data::AtmosphereFreezeSet::Reset)
                    .before(nara_render_data::AtmosphereFreezeSet::Capture),
            ),
        )?;
    app.world_mut()?
        .resource_mut::<CameraPipelines>()
        .register(CameraKind::Pbr3d);
    Ok(())
}

type PbrCameras<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Camera,
        Option<&'static GlobalTransform>,
        Option<&'static InheritedVisibility>,
        Option<&'static CameraBinding>,
        Has<Disabled>,
        &'static mut CameraIdentity,
        Option<&'static CameraEntityExclusions3d>,
        Option<&'static TemporalUpscaler>,
        Option<&'static crate::TaaSettings>,
        Option<&'static crate::MotionVectors3d>,
        Option<&'static crate::TemporalJitter3d>,
        Option<&'static crate::CameraLightingCut3d>,
    ),
>;

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, AdditionalViews>,
    extents: Option<Res<'w, ResolvedViewExtents>>,
    world_origin: Option<Res<'w, WorldOriginOffset3d>>,
    overrides: Res<'w, CameraShotOverrides>,
    upscalers: ResMut<'w, PendingUpscalers>,
    upscaler_scratch: nara_ecs::Local<'s, PendingUpscalers>,
    poses: ResMut<'w, PbrViewPoses>,
    filters: ResMut<'w, FrozenVisibility>,
    filter_scratch: nara_ecs::Local<'s, FrozenVisibility>,
    scratch: nara_ecs::Local<'s, HashMap<RenderViewId, PbrViewPose>>,
    presentation: Option<Res<'w, CameraPresentationPoses>>,
    cameras: PbrCameras<'w, 's>,
}

#[derive(Debug, thiserror::Error)]
enum CameraExtractionError {
    #[error(transparent)]
    Upscaler(#[from] InvalidUpscalerRequest),
    #[error("camera entity {entity:?} has no GlobalTransform")]
    MissingGlobalTransform { entity: Entity },
    #[error(transparent)]
    InvalidCamera(#[from] CameraError),
    #[error("3D camera entity {entity:?} has an invalid transform or projection")]
    InvalidMapping { entity: Entity },
    #[error("3D camera entity {entity:?} has no available view identity")]
    IdentityUnavailable { entity: Entity },
}

fn extract_views(mut scene: CameraExtraction) -> Result<(), BevyError> {
    if scene
        .extents
        .as_deref()
        .is_some_and(ResolvedViewExtents::canvas_failed)
    {
        scene.poses.0.clear();
        scene.upscalers.0.clear();
        scene.upscalers.1.clear();
        scene.upscalers.2.clear();
        scene.upscalers.3.clear();
        scene.filters.0.clear();
        return Ok(());
    }
    scene.scratch.clear();
    scene.upscaler_scratch.0.clear();
    scene.upscaler_scratch.1.clear();
    scene.upscaler_scratch.2.clear();
    scene.upscaler_scratch.3.clear();
    scene.filter_scratch.0.clear();
    let captured = scene.views.capture(ViewDimension::ThreeD, |views| {
        for (
            entity,
            camera,
            global,
            visibility,
            binding,
            disabled,
            identity,
            exclusions,
            upscaler,
            taa,
            motion,
            jitter,
            lighting_cut,
        ) in &mut scene.cameras
        {
            if !matches!(camera.pipeline, CameraPipeline::Pbr3d(_))
                || !camera.is_active(binding, visibility, disabled)
            {
                continue;
            }
            camera.validate(entity)?;
            let Some(viewport) = (match scene.extents.as_deref() {
                Some(extents) => extents.resolve_camera_viewport(
                    camera.target,
                    camera.viewport,
                    camera.normalized_viewport,
                ),
                None => {
                    if camera.normalized_viewport.is_some() {
                        None
                    } else {
                        camera.viewport.filter(|rect| !rect.extent().is_empty())
                    }
                }
            }) else {
                continue;
            };
            let global = global.ok_or(CameraExtractionError::MissingGlobalTransform { entity })?;
            let pose = scene
                .presentation
                .as_deref()
                .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global));
            let (mapping, resolved) =
                resolve_shot(camera, pose.into(), viewport, scene.overrides.get(entity))
                    .ok_or(CameraExtractionError::InvalidMapping { entity })?;
            let id = CameraIdentity::acquire(identity)
                .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
            scene.scratch.insert(id, resolved);
            scene.upscaler_scratch.3.insert(id, entity);
            scene.upscaler_scratch.2.insert(
                id,
                ViewTemporalCuts {
                    geometry: camera
                        .pbr()
                        .and_then(|p| p.history_cut)
                        .map(|cut| cut.revision()),
                    lighting: lighting_cut.map(|cut| cut.revision()),
                    upscaler: None,
                },
            );
            scene.upscaler_scratch.1.insert(
                id,
                TemporalCameraRequest {
                    samples: camera.pbr().map_or(1, |config| config.msaa.count()),
                    taa: taa.and_then(|t| t.temporal_request()),
                    motion: motion.is_none_or(|m| m.enabled),
                    jitter: jitter.is_none_or(|j| j.enabled && j.scale.is_finite() && j.scale > 0.),
                    sharpen_strength: taa.copied().unwrap_or_default().sharpen_strength,
                },
            );
            if let Some(request) = upscaler {
                scene.upscaler_scratch.0.insert(id, request.freeze(id)?);
            }
            scene
                .filter_scratch
                .0
                .insert(id, ViewVisibility::freeze(camera.render_layers, exclusions));
            let mut view = ExtractedView::from_camera(
                id,
                entity,
                camera.render_layers.mask(),
                camera.target,
                viewport,
                mapping,
                camera.order,
                camera.clear_color,
            );
            if camera.viewport_clear
                && let Some(color) = camera.clear_color
            {
                view.load = ViewLoadOp::ClearViewport(color);
            }
            views.push(view);
        }
        Ok::<_, CameraExtractionError>(())
    });
    if captured.is_ok() {
        std::mem::swap(&mut scene.filters.0, &mut scene.filter_scratch.0);
        std::mem::swap(&mut scene.poses.0, &mut scene.scratch);
        std::mem::swap(&mut *scene.upscalers, &mut *scene.upscaler_scratch);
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
mod tests {
    use nara_app::App;
    use nara_core::{Mat4, Vec3, ViewportRect};
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_scene::spatial::{GlobalTransform, SpatialPlugin};

    use super::*;

    #[test]
    fn pose_and_projection_follow_the_first_valid_mapping() {
        let camera = Camera::pbr_3d();
        let fallback = Mat4::from_translation(Vec3::Z);
        let directed = Mat4::from_translation(Vec3::Y);
        let shift = Mat4::from_translation(Vec3::X);
        let ortho = CameraProjection::Orthographic {
            height: 10.,
            zoom: 2.,
            near: 0.,
            far: 50.,
        };
        let viewport = ViewportRect::new(0, 0, 64, 48).unwrap();
        for (pose, offset, expected, projection, eye) in [
            (directed, shift, directed * shift, ortho, directed),
            (directed, Mat4::ZERO, directed, ortho, directed),
            (
                Mat4::ZERO,
                shift,
                fallback * shift,
                camera.projection,
                fallback,
            ),
            (
                Mat4::ZERO,
                Mat4::ZERO,
                fallback,
                camera.projection,
                fallback,
            ),
        ] {
            let shot = ShotOverride::Pbr {
                world_from_camera: pose,
                projection: ortho,
                local_offset: Some(offset),
            };
            let (mapping, actual) = resolve_shot(&camera, fallback, viewport, Some(&shot)).unwrap();
            assert_eq!(actual.projection, projection);
            assert_eq!(actual.world_from_camera, expected);
            assert_eq!(actual.unshaken, eye);
            assert_eq!(
                mapping,
                projection.view_mapping(expected, viewport).unwrap()
            );
        }
    }

    #[test]
    fn upscaler_request_is_frozen_without_resizing_the_viewport() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        install_pbr_view_extraction(&mut app).unwrap();
        let viewport = ViewportRect::new(16, 0, 64, 32).unwrap();
        let request = TemporalUpscaler {
            scale: crate::RenderScalePolicy::Fixed(0.5),
            ..Default::default()
        };
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((Camera::pbr_3d().with_viewport(viewport), request))
            .id();
        app.update().unwrap();
        let world = app.world_mut().unwrap();
        let view = &world
            .resource::<AdditionalViews>()
            .views(ViewDimension::ThreeD)
            .unwrap()[0];
        assert_eq!(view.viewport, viewport);
        let id = view.id;
        let first = world.resource::<OverrideSnapshot>().clone();
        world.get_mut::<Camera>(entity).unwrap().reset_history();
        let cut = crate::CameraLightingCut3d::default();
        world
            .entity_mut(entity)
            .insert(cut)
            .remove::<TemporalUpscaler>();
        app.update().unwrap();
        assert_eq!(
            first.get::<ViewTemporalCuts>(id),
            Some(&ViewTemporalCuts::default())
        );
        let second = app
            .world()
            .resource::<OverrideSnapshot>()
            .get::<ViewTemporalCuts>(id)
            .unwrap();
        assert_eq!(second.lighting, Some(cut.revision()));
        assert!(second.geometry.is_some());
        assert_eq!(
            first.get::<UpscalerRequest>(id).unwrap().scale(),
            request.scale
        );
        assert!(
            app.world()
                .resource::<OverrideSnapshot>()
                .get::<UpscalerRequest>(id)
                .is_none()
        );
    }
    #[test]
    fn invalid_requests_fail_before_publication() {
        use crate::RenderScalePolicy::{Dynamic, Fixed};
        use nara_reflect::Schema;
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        install_pbr_view_extraction(&mut app).unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn(Camera::pbr_3d().with_viewport(ViewportRect::new(0, 0, 64, 32).unwrap()))
            .id();
        app.update().unwrap();
        let world = app.world_mut().unwrap();
        let view = world
            .resource::<AdditionalViews>()
            .views(ViewDimension::ThreeD)
            .unwrap()[0]
            .id;
        for scale in [
            Fixed(f32::NAN),
            Fixed(0.),
            Fixed(1.5),
            Dynamic { min: 0.8, max: 0.4 },
        ] {
            let request = TemporalUpscaler {
                scale,
                ..Default::default()
            };
            world.entity_mut(entity).insert(request);
            let error = world
                .run_system_once::<_, (), _>(extract_views)
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("invalid upscaler request for view {view:?}")),
                "{error}"
            );
            assert!(
                world
                    .resource::<AdditionalViews>()
                    .views(ViewDimension::ThreeD)
                    .is_none()
            );
            assert_eq!(request.freeze(view).unwrap_err().view, view);
            assert!(
                request
                    .encode_component()
                    .and_then(|v| TemporalUpscaler::decode_component((&v).into()))
                    .is_err()
            );
            #[cfg(all(feature = "serde", feature = "authoring"))]
            {
                let decoded: TemporalUpscaler =
                    ron::from_str(&ron::to_string(&request).unwrap()).unwrap();
                assert_eq!(decoded.freeze(view).unwrap_err().view, view);
            }
        }
    }

    #[test]
    fn missing_global_transform_fails_camera_capture() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        install_pbr_view_extraction(&mut app).unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn(Camera::pbr_3d().with_viewport(ViewportRect::new(0, 0, 64, 32).unwrap()))
            .id();
        app.update().unwrap();
        let world = app.world_mut().unwrap();
        let dimension = ViewDimension::ThreeD;
        assert_eq!(
            world
                .resource::<AdditionalViews>()
                .views(dimension)
                .unwrap()
                .len(),
            1
        );
        world.entity_mut(entity).remove::<GlobalTransform>();
        let error = world
            .run_system_once::<_, (), _>(extract_views)
            .unwrap_err();
        assert!(
            error.to_string().contains("has no GlobalTransform"),
            "{error}"
        );
        assert!(
            world
                .resource::<AdditionalViews>()
                .views(dimension)
                .is_none()
        );
    }
}
