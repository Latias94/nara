use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam, SystemSet,
    bevy_ecs::error::BevyError,
};
use nara_render_core::{
    DisplaySampling, DisplayScale, ExtractedView, RenderImageTargets, RenderTarget, RenderViewId,
    ViewDimension, ViewLoadOp, WorldCanvas,
    runtime_integration::{RenderExtractSet, ViewEntityTransform2d},
    view::{AdditionalViews, CameraViewIdentity, resolve_camera_viewport},
};
use nara_render_data::{
    CameraBinding, CameraPipelines, CameraPresentationPoses, CameraShotOverrides, ShotOverride,
};
use nara_scene::components::CameraKind;
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, SPATIAL_PLUGIN_ID, SpatialExtractSet,
};
use nara_window::{PrimaryWindowId, Window};

use super::{Camera, CameraPipeline, CameraProjection, PixelArtPreset2d};
type CameraIdentity = CameraViewIdentity<Camera>;

pub const FLAT_VIEW_PLUGIN_ID: PluginId = PluginId::new("nara.flat-views");

/// Extracts orthographic views from the completed 2D scene state.
#[derive(Debug, Default, Clone, Copy)]
pub struct FlatViewPlugin;

impl Plugin for FlatViewPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(FLAT_VIEW_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: FLAT_VIEW_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        #[cfg(feature = "camera-scene")]
        nara_render_data::install_camera_sources(app)?;
        #[cfg(not(feature = "camera-scene"))]
        nara_render_data::install_camera_preparation(app)?;
        app.init_resource::<CameraPipelines>()?
            .world_mut()?
            .resource_mut::<CameraPipelines>()
            .register(CameraKind::Flat2d);
        app.insert_resource(ViewEntityTransform2d(super::parallax::entity_transform))?;
        app.init_resource::<AdditionalViews>()?
            .init_resource::<PreparedFlatViews>()?
            .configure_sets(
                CoreStage::Extract,
                RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
            )?
            .configure_sets(
                CoreStage::Extract,
                SpatialExtractSet::FlatViews
                    .in_set(RenderExtractSet::AdditionalViews)
                    .after(RenderExtractSet::PbrViews),
            )?
            .configure_sets(
                CoreStage::Extract,
                (FlatViewSet::PrepareViews, FlatViewSet::PrepareOverrides)
                    .chain()
                    .in_set(SpatialExtractSet::FlatViews),
            )?
            .add_systems(
                CoreStage::Extract,
                (
                    prepare_views.in_set(FlatViewSet::PrepareViews),
                    extract_views
                        .in_set(SpatialExtractSet::FlatViews)
                        .after(FlatViewSet::PrepareOverrides),
                ),
            )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: FLAT_VIEW_PLUGIN_ID,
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
pub enum FlatViewSet {
    PrepareViews,
    PrepareOverrides,
}

/// The eligible orthographic views for the current extraction, before shot overrides.
#[derive(Default, Resource)]
pub struct PreparedFlatViews {
    views: Vec<ExtractedView>,
    without_parallax: Vec<RenderViewId>,
    ready: bool,
}

impl PreparedFlatViews {
    /// Parallax is enabled by default for manually supplied views.
    pub fn parallax_enabled(&self, id: RenderViewId) -> bool {
        !self.without_parallax.contains(&id)
    }

    /// IDs excluded from parallax in this extraction, for CPU presentation consumers.
    pub fn views_without_parallax(&self) -> &[RenderViewId] {
        &self.without_parallax
    }

    pub fn iter(&self) -> impl Iterator<Item = &ExtractedView> {
        self.views.iter()
    }
}

#[derive(Debug, thiserror::Error)]
enum CameraExtractionError {
    #[error("camera entity {entity:?} has no available view identity")]
    IdentityUnavailable { entity: Entity },
    #[error("camera entity {entity:?} has no GlobalTransform")]
    MissingGlobalTransform { entity: Entity },
    #[error(transparent)]
    Invalid(#[from] nara_render_data::CameraError),
}

type CameraQuery = (
    Entity,
    &'static Camera,
    Option<&'static GlobalTransform>,
    Option<&'static InheritedVisibility>,
    Option<&'static CameraBinding>,
    nara_ecs::Has<nara_ecs::Disabled>,
    &'static mut CameraIdentity,
);

#[derive(SystemParam)]
struct CameraExtraction<'w, 's> {
    views: ResMut<'w, PreparedFlatViews>,
    poses: Res<'w, CameraPresentationPoses>,
    image_targets: Option<Res<'w, RenderImageTargets>>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, &'static Window>,
    canvas: Option<Res<'w, WorldCanvas>>,
    cameras: Query<'w, 's, CameraQuery>,
}

fn prepare_views(
    mut scene: CameraExtraction,
    mut additional: ResMut<AdditionalViews>,
) -> Result<(), BevyError> {
    scene.views.ready = false;
    scene.views.without_parallax.clear();
    scene.views.views.clear();
    if let Err(error) = collect_views(&mut scene) {
        scene.views.views.clear();
        scene.views.without_parallax.clear();
        return additional.capture(ViewDimension::TwoD, |_| Err(BevyError::error(error)));
    }
    scene.views.ready = true;
    Ok(())
}

// A published automatic canvas belongs to the previous submission. Only explicit
// configurations survive the removal of the last window preset.
fn explicit_canvas(canvas: &WorldCanvas) -> bool {
    let size = canvas.extent();
    let preset = PixelArtPreset2d::new(nara_core::UVec2::new(size.width, size.height))
        .with_integer_scaling(canvas.scale() == DisplayScale::IntegerFit)
        .with_nearest_sampling(canvas.sampling() == DisplaySampling::Nearest);
    WorldCanvas::from_pixel_art(preset).and_then(|c| c.with_bar_color(canvas.bar_color()))
        == Some(*canvas)
}

fn collect_views(scene: &mut CameraExtraction) -> Result<(), CameraExtractionError> {
    // Frame preparation validates agreement across all window declarations.
    let canvas = scene
        .canvas
        .as_deref()
        .copied()
        .filter(explicit_canvas)
        .or_else(|| {
            scene
                .cameras
                .iter()
                .find_map(|(_, camera, _, visibility, binding, disabled, _)| {
                    if matches!(camera.target, RenderTarget::Image(_))
                        || !camera.is_active(binding, visibility, disabled)
                    {
                        return None;
                    }
                    WorldCanvas::from_pixel_art(camera.flat()?.pixel_art?)
                })
        });
    let primary_window = scene.primary_window.as_deref().map(|resource| resource.0);
    for (entity, camera, global, visibility, binding, disabled, identity) in &mut scene.cameras {
        let CameraPipeline::Flat2d(config) = camera.pipeline else {
            continue;
        };
        if !camera.is_active(binding, visibility, disabled) {
            continue;
        }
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
        let mut pose = scene.poses.resolve(entity, global);
        // This is the undirected fallback only. A rig publishes its own final,
        // constrained mapping after blending and shake.
        if let Some(preset) = config.pixel_art
            && let CameraProjection::Orthographic { height, zoom, .. } = camera.projection
        {
            let ppu = viewport.physical_height as f32 / (height / zoom);
            let center = preset.snap_camera_center_with_ppu(
                nara_core::Vec2::new(pose.translation.x, pose.translation.y),
                ppu,
            );
            pose.translation.x = center.x;
            pose.translation.y = center.y;
        }
        let mapping =
            camera.try_mapping_2d(entity, &GlobalTransform::from_affine(pose), viewport)?;
        let id = CameraIdentity::acquire(identity)
            .ok_or(CameraExtractionError::IdentityUnavailable { entity })?;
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
        if !config.parallax {
            scene.views.without_parallax.push(id);
        }
        scene.views.views.push(view);
    }
    Ok(())
}

fn extract_views(
    views: Res<PreparedFlatViews>,
    overrides: Res<CameraShotOverrides>,
    mut additional: ResMut<AdditionalViews>,
) {
    if !views.ready {
        return;
    }
    let Ok(()) = additional.capture(ViewDimension::TwoD, |output| {
        output.extend(views.iter().copied().map(|mut view| {
            if let Some(ShotOverride::Flat(mapping)) = overrides.get(view.camera_entity) {
                view.mapping = (*mapping).into();
            }
            view
        }));
        Ok::<(), std::convert::Infallible>(())
    });
}
