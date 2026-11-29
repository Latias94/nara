use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_core::Mat3;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, SystemParam,
    bevy_ecs::{error::BevyError, lifecycle::HookContext, world::DeferredWorld},
};
use nara_render_core::{
    ExtractedView, RenderImageTargets, RenderViewId, ViewDimension, ViewLoadOp, ViewMapping2d,
    WorldCanvas,
    runtime_integration::RenderExtractSet,
    view::{AdditionalViews, orthographic_half_extents, resolve_viewport},
};
use nara_scene::spatial::{
    GlobalTransform2d, InheritedVisibility, SPATIAL_PLUGIN_ID, propagate_spatial,
};
use nara_window::{PrimaryWindowId, Window};

use super::{Camera2d, CameraRigExtraction};

pub const CAMERA_2D_PLUGIN_ID: PluginId = PluginId::new("nara.camera-2d");

/// Extracts orthographic views from the completed 2D scene state.
#[derive(Debug, Default, Clone, Copy)]
pub struct Camera2dPlugin;

impl Plugin for Camera2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_2D_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<AdditionalViews>()?.add_systems(
            CoreStage::Extract,
            (
                propagate_spatial.before(RenderExtractSet::AdditionalViews),
                extract_views
                    .in_set(RenderExtractSet::AdditionalViews)
                    .after(RenderExtractSet::Camera3d),
            ),
        )?;
        Ok(())
    }
}

#[derive(Default, Component)]
#[component(clone_behavior = Ignore)]
pub(super) struct CameraViewIdentity(Option<RenderViewId>);

pub(super) fn retire_view_identity(mut world: DeferredWorld<'_>, context: HookContext) {
    // The required component can outlive the camera that owns its identity.
    if let Some(mut identity) = world.get_mut::<CameraViewIdentity>(context.entity) {
        identity.0 = None;
    }
}

#[derive(Debug, thiserror::Error)]
enum CameraExtractionError {
    #[error("camera entity {entity:?} has no available view identity")]
    IdentityUnavailable { entity: Entity },
    #[error("camera entity {entity:?} has no GlobalTransform2d")]
    MissingGlobalTransform { entity: Entity },
    #[error("camera entity {entity:?} has a non-finite completed transform")]
    NonFiniteTransform { entity: Entity },
    #[error("camera entity {entity:?} has a singular completed linear transform")]
    SingularTransform { entity: Entity },
    #[error("camera entity {entity:?} has an invalid orthographic projection")]
    InvalidProjection { entity: Entity },
}

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, AdditionalViews>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    virtual_time: Res<'w, VirtualTime>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, &'static Window>,
    canvas: Option<Res<'w, WorldCanvas>>,
    rigs: CameraRigExtraction<'w, 's>,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera2d,
            Option<&'static GlobalTransform2d>,
            Option<&'static InheritedVisibility>,
            &'static mut CameraViewIdentity,
        ),
    >,
}

fn extract_views(mut scene: CameraExtraction) -> Result<(), BevyError> {
    let canvas = scene.canvas.as_deref().copied();
    let primary_window = scene.primary_window.as_deref().map(|resource| resource.0);
    let captured = scene.views.capture(ViewDimension::TwoD, |views| {
        for (entity, camera, global, visibility, mut identity) in &mut scene.cameras {
            let shake = scene.rigs.advance_shake(entity, &scene.virtual_time);
            if !scene.rigs.is_active(entity)
                || visibility.is_some_and(|visibility| !visibility.get())
            {
                continue;
            }
            let global = global.ok_or(CameraExtractionError::MissingGlobalTransform { entity })?;
            let Some(viewport) = resolve_viewport(
                camera.target,
                camera.viewport,
                primary_window,
                &scene.windows,
                canvas,
                scene.image_targets.as_deref(),
            ) else {
                continue;
            };
            let base = global.matrix();
            validate_camera_transform(entity, base)?;
            let invalid_projection = || CameraExtractionError::InvalidProjection { entity };
            let half_view = orthographic_half_extents(camera.viewport_height, viewport)
                .ok_or_else(invalid_projection)?;
            let id = if let Some(id) = identity.0 {
                id
            } else {
                let id = RenderViewId::try_acquire()
                    .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
                identity.0 = Some(id);
                id
            };
            let pose = scene.rigs.pose(
                entity,
                id,
                global.affine(),
                half_view,
                shake,
                scene.virtual_time.delta_seconds(),
            );
            let mapping = ViewMapping2d::from_orthographic_half_extents(pose.into(), half_view)
                .or_else(|| ViewMapping2d::from_orthographic_half_extents(base, half_view))
                .ok_or_else(invalid_projection)?;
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

fn validate_camera_transform(entity: Entity, matrix: Mat3) -> Result<(), CameraExtractionError> {
    if !matrix.is_finite() {
        return Err(CameraExtractionError::NonFiniteTransform { entity });
    }
    let determinant = matrix.determinant();
    if determinant == 0.0 || !determinant.is_finite() {
        return Err(CameraExtractionError::SingularTransform { entity });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
