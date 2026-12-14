use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginDefinition,
    PluginDefinitionId, PluginError, PluginId, RealTime, RenderTime, RuntimeTimeSettings,
    VirtualTime,
};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Local, Res, ResMut, Resource, SystemParam,
    bevy_ecs::error::BevyError,
};
use nara_window::{PrimaryWindowId, WindowSet};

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
    PluginDeclaration::new(RENDER_PLUGIN_ID, PluginCategory::Render);

impl Plugin for RenderPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &RENDER_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        #[cfg(feature = "material")]
        register_post_process_shader_loader(app)?;
        if let Some(canvas) = self.world_canvas {
            app.insert_resource(canvas)?;
        }
        #[cfg(feature = "wgpu")]
        {
            app.init_resource::<crate::gpu::GpuDeviceRequirements>()?;
            crate::gpu::telemetry::init_resources(app)?;
            app.add_systems(
                CoreStage::Extract,
                request_color_grading_luts.in_set(RenderExtractSet::Views),
            )?;
        }
        app.init_resource::<ClearColor>()?
            .init_resource::<AdditionalViews>()?
            .init_resource::<ExtractedViews>()?
            .init_resource::<RenderImageTargets>()?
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
                merge_views.in_set(RenderExtractSet::Views),
            )?;
        Ok(())
    }

    #[cfg(feature = "material")]
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_post_process_shader_loader(app)
    }
}

#[cfg(feature = "material")]
fn register_post_process_shader_loader(app: &mut App) -> Result<(), PluginError> {
    use crate::shader::{PostProcessShaderAsset, PostProcessShaderLoader};
    use nara_asset::{AssetAppExt, AssetServer};

    if let Some(server) = app.world().get_resource::<AssetServer>()
        && !server
            .loader_registry()
            .contains::<PostProcessShaderAsset>()
    {
        app.register_asset_loader(PostProcessShaderLoader)?;
    }
    Ok(())
}

#[cfg(feature = "wgpu")]
fn request_color_grading_luts(
    settings: nara_ecs::Query<&nara_render_settings::ColorGradingSettings>,
    server: Option<nara_ecs::ResMut<nara_asset::AssetServer>>,
    images: Option<nara_ecs::Res<nara_asset::Assets<nara_asset::image::ImageAsset>>>,
    states: Option<nara_ecs::Res<nara_asset::AssetStates>>,
) {
    use nara_asset::AssetResolver;

    let Some(mut server) = server else {
        return;
    };
    for slot in settings
        .iter()
        .filter(|settings| settings.enabled)
        .flat_map(|settings| [&settings.lut, &settings.secondary_lut])
        .filter_map(|lut| lut.as_ref().map(|lut| lut.image()))
    {
        let _ = AssetResolver::request_from(
            slot,
            &mut server,
            states.as_deref(),
            images.as_deref(),
            false,
        );
    }
}

#[derive(SystemParam)]
struct ViewMerge<'w, 's> {
    contributions: Res<'w, AdditionalViews>,
    extracted: ResMut<'w, ExtractedViews>,
    scratch: Local<'s, Vec<ExtractedView>>,
    image_targets: Res<'w, RenderImageTargets>,
    clear_color: Res<'w, ClearColor>,
    real_time: Res<'w, RealTime>,
    virtual_time: Res<'w, VirtualTime>,
    render_time: Res<'w, RenderTime>,
    time_settings: Res<'w, RuntimeTimeSettings>,
    primary_window: Option<Res<'w, PrimaryWindowId>>,
    canvas: Option<Res<'w, WorldCanvas>>,
}

#[derive(Debug, thiserror::Error)]
#[error("camera entity {entity:?} has a non-finite target clear color")]
struct NonFiniteClearColor {
    entity: Entity,
}

fn merge_views(mut frame: ViewMerge) -> Result<(), BevyError> {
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
    frame.extracted.replace(
        &mut frame.scratch,
        frame.canvas.as_deref().copied(),
        &frame.image_targets,
        time,
    );
    frame.extracted.world_origin_offset = frame.contributions.world_origin_offset();
    Ok(())
}
