use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginDefinition,
    PluginDefinitionId, PluginError, PluginId, RealTime, RenderTime, RuntimeTimeSettings,
    VirtualTime,
};
use nara_ecs::{
    DetectChanges, Entity, IntoScheduleConfigs, Local, Res, ResMut, Resource, SystemParam,
    bevy_ecs::error::BevyError,
};
use nara_window::{PrimaryWindowId, WindowSet};

use crate::view_values::CameraCanvasSet;
use crate::{
    CapturedRenderTime, Color, ExtractedView, ExtractedViews, RenderImageTargets, ViewDimension,
    ViewLoadOp, WorldCanvas, frame,
    view::{AdditionalViews, RenderExtractSet},
    world_pointer::invalidate_window_presentation,
};

/// Default clear color for the first view of each target.
#[derive(Debug, Clone, Copy, PartialEq, Resource)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ClearColor(pub Color);

impl Default for ClearColor {
    fn default() -> Self {
        Self(Color::BLACK)
    }
}

/// Captures ordered views, target configuration and time for renderer hosts.
#[derive(Debug, Default, Clone, Copy)]
pub struct RenderPlugin {
    pub world_canvas: Option<WorldCanvas>,
}

/// Creates a repeatable Render plugin with an optional fixed world canvas.
#[must_use]
pub fn plugin(world_canvas: Option<WorldCanvas>) -> PluginDefinition {
    let mut bytes = b"nara.render.plugin-config.v1\0".to_vec();
    if let Some(canvas) = world_canvas {
        bytes.push(1);
        bytes.extend_from_slice(&canvas.extent().width.to_le_bytes());
        bytes.extend_from_slice(&canvas.extent().height.to_le_bytes());
        bytes.extend([canvas.scale() as u8, canvas.sampling() as u8]);
        let color = canvas.bar_color();
        for value in [color.r, color.g, color.b, color.a] {
            bytes.extend_from_slice(&value.to_bits().to_le_bytes());
        }
    } else {
        bytes.push(0);
    }
    PluginDefinition::infallible::<RenderPlugin, _>(
        PluginDefinitionId::new("nara.render.configured", 1),
        bytes,
        move || RenderPlugin { world_canvas },
    )
}

pub const RENDER_PLUGIN_ID: PluginId = PluginId::new("nara.render");
pub const RENDER_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(RENDER_PLUGIN_ID, PluginCategory::Render)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly);

impl crate::CanvasCandidate {
    /// Install the shared resolver once, including for standalone view producers.
    pub fn install(app: &mut App) -> Result<(), PluginError> {
        if app.world().contains_resource::<Self>() {
            return Ok(());
        }
        app.init_resource::<RenderImageTargets>()?
            .init_resource::<crate::CanvasCandidate>()?
            .init_resource::<crate::view_values::ResolvedViewExtents>()?
            .configure_sets(
                CoreStage::Extract,
                RenderExtractSet::PublishSceneResources
                    .after(CameraCanvasSet::Merge)
                    .before(CameraCanvasSet::Freeze),
            )?
            .add_systems(
                CoreStage::Extract,
                crate::canvas::resolve_canvas
                    .in_set(CameraCanvasSet::Resolve)
                    .after(CameraCanvasSet::Collect)
                    .before(RenderExtractSet::AdditionalViews),
            )?;
        Ok(())
    }
}

impl Plugin for RenderPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &RENDER_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        register_shader_loaders(app)?;
        if let Some(canvas) = self.world_canvas {
            app.insert_resource(canvas)?;
        }
        crate::CanvasCandidate::install(app)?;
        app.init_resource::<ClearColor>()?
            .init_resource::<AdditionalViews>()?
            .init_resource::<ExtractedViews>()?
            .init_resource::<crate::view_values::MergedCameraViews>()?
            .init_resource::<crate::view_values::OverrideSnapshot>()?
            .add_systems(
                CoreStage::Extract,
                freeze_overrides
                    .after(CameraCanvasSet::Freeze)
                    .after(CameraCanvasSet::Merge),
            )?
            .configure_sets(
                CoreStage::Extract,
                (RenderExtractSet::AdditionalViews, RenderExtractSet::Views).chain(),
            )?
            .add_systems(
                CoreStage::First,
                invalidate_window_presentation
                    .after(WindowSet::ApplyEvents)
                    .in_set(nara_app::FrameIngress),
            )?
            .add_systems(
                CoreStage::Extract,
                merge_views
                    .in_set(RenderExtractSet::Views)
                    .in_set(CameraCanvasSet::Merge),
            )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_shader_loaders(app)
    }
}

fn register_shader_loaders(app: &mut App) -> Result<(), PluginError> {
    use crate::shader::{ComputeShaderAsset, ComputeShaderLoader};
    #[cfg(feature = "material")]
    use crate::shader::{PostProcessShaderAsset, PostProcessShaderLoader};
    use nara_asset::{AssetAppExt, AssetServer};

    if let Some(server) = app.world().get_resource::<AssetServer>()
        && !server.loader_registry().contains::<ComputeShaderAsset>()
    {
        app.register_asset_loader(ComputeShaderLoader)?;
    }
    #[cfg(feature = "material")]
    if let Some(server) = app.world().get_resource::<AssetServer>()
        && !server
            .loader_registry()
            .contains::<PostProcessShaderAsset>()
    {
        app.register_asset_loader(PostProcessShaderLoader)?;
    }
    Ok(())
}

#[derive(SystemParam)]
struct ViewMerge<'w, 's> {
    canvas_status: Res<'w, crate::CanvasCandidate>,
    contributions: Res<'w, AdditionalViews>,
    merged: ResMut<'w, crate::view_values::MergedCameraViews>,
    extracted: ResMut<'w, ExtractedViews>,
    scratch: Local<'s, Vec<ExtractedView>>,
    image_targets: Res<'w, RenderImageTargets>,
    clear_color: Res<'w, ClearColor>,
    real_time: Res<'w, RealTime>,
    virtual_time: Res<'w, VirtualTime>,
    render_time: Res<'w, RenderTime>,
    time_settings: Res<'w, RuntimeTimeSettings>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
}

#[derive(Debug, thiserror::Error)]
#[error("camera entity {entity:?} has a non-finite target clear color")]
struct NonFiniteClearColor {
    entity: Entity,
}

fn merge_views(mut frame: ViewMerge) -> Result<(), BevyError> {
    if frame.canvas_status.failed() {
        return Ok(());
    }
    let (Some(two_d), Some(three_d)) = (
        frame.contributions.views(ViewDimension::TwoD),
        frame.contributions.views(ViewDimension::ThreeD),
    ) else {
        // Preserve the last coherent frame when a producer already reported an extraction error.
        return Ok(());
    };
    frame.scratch.clear();
    frame.scratch.extend_from_slice(three_d);
    frame.scratch.extend_from_slice(two_d);
    frame.scratch.sort_unstable_by_key(|view| {
        (
            view.order,
            view.camera_entity.to_bits(),
            view.dimension() == ViewDimension::TwoD,
            view.id,
        )
    });

    let primary = frame.primary_window.as_deref().map(|primary| primary.0);
    for index in 0..frame.scratch.len() {
        let (previous, remaining) = frame.scratch.split_at_mut(index);
        let view = &mut remaining[0];
        if view.load == ViewLoadOp::Load
            && !previous
                .iter()
                .any(|previous| frame::targets_match(previous.target, view.target, primary))
        {
            view.load = ViewLoadOp::Clear(frame.clear_color.0);
        }
        if let Some(color) = view.load.clear_color()
            && ![color.r, color.g, color.b, color.a]
                .into_iter()
                .all(f32::is_finite)
        {
            return Err(BevyError::error(NonFiniteClearColor {
                entity: view.camera_entity,
            }));
        }
    }

    let time = CapturedRenderTime::new(
        *frame.real_time,
        *frame.virtual_time,
        *frame.render_time,
        *frame.time_settings,
    );
    frame.merged.generation = frame.merged.generation.wrapping_add(1);
    frame.merged.cameras.clear();
    frame
        .merged
        .cameras
        .extend(frame.scratch.iter().map(|v| (v.id, v.camera_entity)));
    frame.extracted.replace(
        &mut frame.scratch,
        frame.canvas_status.canvas(),
        &frame.image_targets,
        time,
    );
    frame.extracted.overrides = crate::view_values::OverrideSnapshot::new(frame.merged.generation);
    frame.extracted.world_origin_offset = frame.contributions.world_origin_offset();
    Ok(())
}

fn freeze_overrides(
    mut views: ResMut<ExtractedViews>,
    snapshot: Res<crate::view_values::OverrideSnapshot>,
) {
    if snapshot.is_changed() && views.overrides.generation() == snapshot.generation() {
        views.overrides.clone_from(&snapshot);
    }
}
