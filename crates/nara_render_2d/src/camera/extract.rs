use std::collections::HashMap;

use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_core::Mat3;
use nara_ecs::{
    Entity, IntoScheduleConfigs, IntoSystem, Local, Query, Res, ResMut, Resource, SystemParam,
    bevy_ecs::error::BevyError,
};
use nara_render_core::{
    ExtractedView, RenderImageTargets, RenderViewId, ViewDimension, ViewMapping2d, WorldCanvas,
    runtime_integration::RenderExtractSet,
    view::{AdditionalViews, resolve_viewport},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{
    GlobalTransform2d, InheritedVisibility, SPATIAL_PLUGIN_ID, propagate_spatial,
};
use nara_window::{PrimaryWindowId, Window};

use super::{Camera2d, CameraIdentity, CameraRigExtraction, parallax};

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
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: CAMERA_2D_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        super::register_rig_requirements(app)?;
        app.init_resource::<AdditionalViews>()?
            .init_resource::<CameraLayers2d>()?
            .add_systems(
                CoreStage::Extract,
                (
                    propagate_spatial.before(RenderExtractSet::AdditionalViews),
                    (
                        super::ensure_rig_state,
                        extract_views,
                        parallax::apply.pipe(parallax::publish),
                    )
                        .chain()
                        .in_set(RenderExtractSet::AdditionalViews)
                        .after(RenderExtractSet::Camera3d),
                ),
            )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: CAMERA_2D_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

#[derive(Default, Resource)]
pub(crate) struct CameraLayers2d(HashMap<RenderViewId, RenderLayers>);

#[cfg(feature = "sprites")]
impl CameraLayers2d {
    pub(crate) fn for_view(
        captured: Option<&Self>,
        view: &ExtractedView,
        read: impl FnOnce(Entity) -> Option<RenderLayers>,
    ) -> RenderLayers {
        Self::for_view_id(captured, view.id, view.camera_entity, read)
    }

    pub(crate) fn for_view_id(
        captured: Option<&Self>,
        view_id: RenderViewId,
        camera_entity: Entity,
        read: impl FnOnce(Entity) -> Option<RenderLayers>,
    ) -> RenderLayers {
        captured
            .and_then(|captured| captured.0.get(&view_id).copied())
            .or_else(|| read(camera_entity))
            .unwrap_or_default()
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

type CameraQuery = (
    Entity,
    &'static Camera2d,
    Option<&'static GlobalTransform2d>,
    Option<&'static InheritedVisibility>,
    Option<&'static RenderLayers>,
    &'static mut CameraIdentity,
);

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, AdditionalViews>,
    layers: ResMut<'w, CameraLayers2d>,
    layer_scratch: Local<'s, HashMap<RenderViewId, RenderLayers>>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    virtual_time: Res<'w, VirtualTime>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, &'static Window>,
    canvas: Option<Res<'w, WorldCanvas>>,
    rigs: CameraRigExtraction<'w, 's>,
    cameras: Query<'w, 's, CameraQuery>,
}

fn extract_views(mut scene: CameraExtraction) -> Result<(), BevyError> {
    let canvas = scene.canvas.as_deref().copied();
    let primary_window = scene.primary_window.as_deref().map(|resource| resource.0);
    scene.layer_scratch.clear();
    let captured = scene.views.capture(ViewDimension::TwoD, |views| {
        for (entity, camera, global, visibility, layers, identity) in &mut scene.cameras {
            let shake = scene.rigs.advance_shake(entity, &scene.virtual_time);
            if !camera.enabled
                || !scene.rigs.is_active(entity)
                || visibility.is_some_and(|visibility| !visibility.get())
            {
                continue;
            }
            let global = global.ok_or(CameraExtractionError::MissingGlobalTransform { entity })?;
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
            let base = global.matrix();
            validate_camera_transform(entity, base)?;
            let invalid_projection = || CameraExtractionError::InvalidProjection { entity };
            let half_view = camera.half_view(viewport).ok_or_else(invalid_projection)?;
            let id = CameraIdentity::acquire(identity)
                .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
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
            scene
                .layer_scratch
                .insert(id, layers.copied().unwrap_or_default());
            views.push(ExtractedView::from_camera(
                id,
                entity,
                camera.target,
                viewport,
                mapping,
                camera.order,
                camera.clear_color,
            ));
        }
        Ok::<_, CameraExtractionError>(())
    });
    captured.map_err(BevyError::error)?;
    std::mem::swap(&mut scene.layers.0, &mut *scene.layer_scratch);
    Ok(())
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
