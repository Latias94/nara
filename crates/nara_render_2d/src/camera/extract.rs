use std::collections::HashMap;

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam, SystemSet,
    bevy_ecs::error::BevyError,
};
use nara_render_core::{
    ExtractedView, RenderImageTargets, RenderViewId, ViewDimension, ViewLoadOp, ViewMapping2d,
    WorldCanvas,
    runtime_integration::{RenderExtractSet, ViewEntityTransform2d},
    view::{AdditionalViews, resolve_viewport},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, SPATIAL_PLUGIN_ID, SpatialExtractSet,
};
use nara_window::{PrimaryWindowId, Window};

use super::{Camera2d, CameraIdentity, CameraShot2d};

pub const CAMERA_2D_PLUGIN_ID: PluginId = PluginId::new("nara.camera-2d");

/// Extracts orthographic views from the completed 2D scene state.
#[derive(Debug, Default, Clone, Copy)]
pub struct Camera2dPlugin;

impl Plugin for Camera2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_2D_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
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
        #[cfg(feature = "camera-scene")]
        super::authored::install(app)?;
        app.insert_resource(ViewEntityTransform2d(super::parallax::entity_transform))?;
        app.init_resource::<AdditionalViews>()?
            .init_resource::<CameraLayers2d>()?
            .init_resource::<CameraViews2d>()?
            .init_resource::<CameraShotOverrides2d>()?
            .configure_sets(
                CoreStage::Extract,
                RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
            )?
            .configure_sets(
                CoreStage::Extract,
                SpatialExtractSet::Camera2d
                    .in_set(RenderExtractSet::AdditionalViews)
                    .after(RenderExtractSet::Camera3d),
            )?
            .configure_sets(
                CoreStage::Extract,
                (
                    Camera2dExtractSet::PrepareViews,
                    Camera2dExtractSet::PrepareOverrides,
                )
                    .chain()
                    .in_set(SpatialExtractSet::Camera2d),
            )?
            .add_systems(
                CoreStage::Extract,
                (
                    prepare_views.in_set(Camera2dExtractSet::PrepareViews),
                    extract_views
                        .in_set(SpatialExtractSet::Camera2d)
                        .after(Camera2dExtractSet::PrepareOverrides),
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

#[cfg(test)]
#[path = "../../tests/unit/camera/extract.rs"]
mod tests;

/// The base camera views are ready before controllers publish lens or pose overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Camera2dExtractSet {
    PrepareViews,
    PrepareOverrides,
}

/// The eligible orthographic views for the current extraction, before shot overrides.
#[derive(Default, Resource)]
pub struct CameraViews2d {
    views: Vec<ExtractedView>,
    layers: HashMap<RenderViewId, RenderLayers>,
    ready: bool,
}

impl CameraViews2d {
    pub fn iter(&self) -> impl Iterator<Item = &ExtractedView> {
        self.views.iter()
    }
}

/// Optional view mappings from camera controllers, cleared at the start of extraction.
#[derive(Default, Resource)]
pub struct CameraShotOverrides2d(HashMap<Entity, ViewMapping2d>);

impl CameraShotOverrides2d {
    pub fn insert(&mut self, entity: Entity, mapping: ViewMapping2d) {
        self.0.insert(entity, mapping);
    }
}

#[derive(Default, Resource)]
pub struct CameraLayers2d(HashMap<RenderViewId, RenderLayers>);

impl CameraLayers2d {
    pub fn for_view(
        captured: Option<&Self>,
        view: &ExtractedView,
        read: impl FnOnce(Entity) -> Option<RenderLayers>,
    ) -> RenderLayers {
        Self::for_view_id(captured, view.id, view.camera_entity, read)
    }

    pub fn for_view_id(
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
    #[error("camera entity {entity:?} has no GlobalTransform")]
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
    Option<&'static GlobalTransform>,
    Option<&'static InheritedVisibility>,
    Option<&'static RenderLayers>,
    &'static mut CameraIdentity,
);

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, CameraViews2d>,
    overrides: ResMut<'w, CameraShotOverrides2d>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, &'static Window>,
    canvas: Option<Res<'w, WorldCanvas>>,
    #[cfg(feature = "camera-scene")]
    authored: Query<'w, 's, &'static super::authored::HydratedCamera2d>,
    cameras: Query<'w, 's, CameraQuery>,
}

fn prepare_views(
    mut scene: CameraExtraction,
    mut additional: ResMut<AdditionalViews>,
) -> Result<(), BevyError> {
    scene.views.ready = false;
    scene.views.views.clear();
    scene.views.layers.clear();
    scene.overrides.0.clear();
    if let Err(error) = collect_views(&mut scene) {
        scene.views.views.clear();
        return additional.capture(ViewDimension::TwoD, |_| Err(BevyError::error(error)));
    }
    scene.views.ready = true;
    Ok(())
}

fn collect_views(scene: &mut CameraExtraction) -> Result<(), CameraExtractionError> {
    let canvas = scene.canvas.as_deref().copied();
    let primary_window = scene.primary_window.as_deref().map(|resource| resource.0);
    for (entity, camera, global, visibility, layers, identity) in &mut scene.cameras {
        if !camera.enabled || visibility.is_some_and(|visibility| !visibility.get()) {
            continue;
        }
        #[cfg(feature = "camera-scene")]
        if scene
            .authored
            .get(entity)
            .is_ok_and(|authored| !authored.is_active())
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
        )
        .and_then(|rect| match (camera.viewport, camera.normalized_viewport) {
            (None, Some(normalized)) => normalized.resolve(rect.extent()),
            _ => Some(rect),
        }) else {
            continue;
        };
        let affine = crate::projected_affine(global).ok_or_else(|| {
            let (origin, x_axis, y_axis, _) = global.affine_2d_axes();
            if origin.is_finite() && x_axis.is_finite() && y_axis.is_finite() {
                CameraExtractionError::SingularTransform { entity }
            } else {
                CameraExtractionError::NonFiniteTransform { entity }
            }
        })?;
        let mapping = CameraShot2d::new(affine, camera)
            .mapping(viewport)
            .ok_or(CameraExtractionError::InvalidProjection { entity })?;
        let id = CameraIdentity::acquire(identity)
            .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
        scene
            .views
            .layers
            .insert(id, layers.copied().unwrap_or_default());
        scene.views.views.push(ExtractedView {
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
    Ok(())
}

fn extract_views(
    mut views: ResMut<CameraViews2d>,
    overrides: Res<CameraShotOverrides2d>,
    mut additional: ResMut<AdditionalViews>,
    mut layers: ResMut<CameraLayers2d>,
) {
    if !views.ready {
        return;
    }
    let captured = additional.capture(ViewDimension::TwoD, |output| {
        output.extend(views.iter().map(|view| {
            let mut view = *view;
            if let Some(mapping) = overrides.0.get(&view.camera_entity) {
                view.mapping = (*mapping).into();
            }
            view
        }));
        Ok::<(), std::convert::Infallible>(())
    });
    match captured {
        Ok(()) => (),
        Err(error) => match error {},
    }
    std::mem::swap(&mut layers.0, &mut views.layers);
}
