use nara_app::{App, Plugin, PluginDeclaration, PluginDefinition, PluginDefinitionId, PluginError};

pub use nara_render_frame::{ClearColor, RENDER_PLUGIN_DECLARATION, RENDER_PLUGIN_ID};

use crate::WorldCanvas;

/// Captures ordered views, target configuration and time, and installs GPU resources when enabled.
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
            bytes.extend_from_slice(&(value + 0.0).to_bits().to_le_bytes());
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

impl Plugin for RenderPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &RENDER_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        #[cfg(feature = "wgpu")]
        {
            use crate::view::RenderExtractSet;
            use nara_app::CoreStage;
            use nara_ecs::IntoScheduleConfigs;

            app.init_resource::<crate::gpu::GpuDeviceRequirements>()?;
            crate::gpu::telemetry::init_resources(app)?;
            app.add_systems(
                CoreStage::Extract,
                request_color_grading_luts.in_set(RenderExtractSet::Views),
            )?;
        }
        nara_render_frame::RenderPlugin {
            world_canvas: self.world_canvas,
        }
        .build(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_frame::RenderPlugin {
            world_canvas: self.world_canvas,
        }
        .finish(app)
    }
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
