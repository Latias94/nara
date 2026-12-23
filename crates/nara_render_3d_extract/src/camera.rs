//! PBR camera dispatch and presentation-only shot resolution.
use nara_app::{App, CoreStage, PluginError};
use nara_core::{Mat4, ViewMapping3d, ViewportRect};
use nara_ecs::{
    Component, Disabled, Entity, Has, IntoScheduleConfigs, Query, Res, ResMut, Resource,
    SystemParam, SystemSet, bevy_ecs::error::BevyError,
};
use nara_render_core::{
    CanvasCandidate, ExtractedView, RenderImageTargets, RenderViewId, ViewDimension, ViewLoadOp,
    runtime_integration::RenderExtractSet,
    view::{AdditionalViews, CameraViewIdentity, RenderWorldOrigin, resolve_camera_viewport},
};
pub use nara_render_data::{
    Camera, CameraCut3d, CameraLightingCut3d, CameraPipeline, CameraProjection, CameraShading3d,
    CameraShotOverrides, MsaaSamples, Pbr3dCameraConfig, ShotOverride,
};
use nara_render_data::{CameraBinding, CameraPipelines, CameraPresentationPoses};
use nara_scene::{
    WorldOriginOffset3d,
    components::CameraKind,
    spatial::{GlobalTransform, InheritedVisibility, SpatialExtractSet},
};
use nara_window::{PrimaryWindowId, Window};
use std::collections::{HashMap, HashSet};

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
pub struct ActiveCameraLenses(pub HashMap<Entity, nara_render_data::DepthOfFieldSettings>);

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

/// Ordering seam for presentation-only camera producers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum PbrViewSet {
    PrepareOverrides,
    ExtractViews,
}

#[derive(Default, Resource)]
struct CameraExtractionInstalled;

type CameraIdentity = CameraViewIdentity<Camera>;

pub fn install_pbr_view_extraction(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<CameraExtractionInstalled>() {
        return Ok(());
    }
    nara_render_data::install_camera_preparation(app)?;
    CanvasCandidate::install(app)?;
    app.init_resource::<CameraPipelines>()?
        .init_resource::<PbrViewPoses>()?
        .init_resource::<crate::visibility::FrozenVisibility>()?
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
    ),
>;

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, AdditionalViews>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    canvas: Res<'w, CanvasCandidate>,
    windows: Query<'w, 's, &'static Window>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    world_origin: Option<Res<'w, WorldOriginOffset3d>>,
    overrides: Res<'w, CameraShotOverrides>,
    poses: ResMut<'w, PbrViewPoses>,
    filters: ResMut<'w, crate::visibility::FrozenVisibility>,
    filter_scratch: nara_ecs::Local<'s, crate::visibility::FrozenVisibility>,
    scratch: nara_ecs::Local<'s, HashMap<RenderViewId, PbrViewPose>>,
    presentation: Option<Res<'w, CameraPresentationPoses>>,
    cameras: PbrCameras<'w, 's>,
}

#[derive(Debug, thiserror::Error)]
enum CameraExtractionError {
    #[error("camera entity {entity:?} has no GlobalTransform")]
    MissingGlobalTransform { entity: Entity },
    #[error(transparent)]
    InvalidCamera(#[from] nara_render_data::CameraError),
    #[error("3D camera entity {entity:?} has an invalid transform or projection")]
    InvalidMapping { entity: Entity },
    #[error("3D camera entity {entity:?} has no available view identity")]
    IdentityUnavailable { entity: Entity },
}

fn extract_views(mut scene: CameraExtraction) -> Result<(), BevyError> {
    let primary_window = scene.primary_window.as_deref().map(|resource| resource.0);
    if scene.canvas.failed() {
        return Ok(());
    }
    let canvas = scene.canvas.canvas();
    scene.scratch.clear();
    scene.filter_scratch.0.clear();
    let captured = scene.views.capture(ViewDimension::ThreeD, |views| {
        for (entity, camera, global, visibility, binding, disabled, identity, exclusions) in
            &mut scene.cameras
        {
            if !matches!(camera.pipeline, CameraPipeline::Pbr3d(_))
                || !camera.is_active(binding, visibility, disabled)
            {
                continue;
            }
            camera.validate(entity)?;
            let Some(viewport) = resolve_camera_viewport(
                camera.target,
                camera.viewport,
                camera.normalized_viewport,
                primary_window,
                scene.windows.iter(),
                canvas,
                scene.image_targets.as_deref(),
            ) else {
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
            scene.filter_scratch.0.insert(
                id,
                crate::visibility::ViewVisibility::freeze(camera.render_layers, exclusions),
            );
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
