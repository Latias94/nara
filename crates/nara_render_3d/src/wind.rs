use nara_ecs::World;
use nara_render_core::gpu::{GpuAllocation, GpuAllocationId};
use nara_render_core::gpu::{GpuEpoch, RenderPassContext};
use nara_render_data::GlobalShaderParams;
use nara_scene::spatial::wind3d::{SIZE, texel};
use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WorldWind3d};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExtractedWind3d {
    params: WorldWind3d,
    authored: bool,
    time_seconds: f32,
    current: Option<EnvironmentFrame3d>,
    previous: Option<EnvironmentFrame3d>,
}

impl ExtractedWind3d {
    pub(crate) fn capture(world: &World) -> Self {
        let history = world.get_resource::<EnvironmentHistory3d>();
        let current = history.map(|history| *history.current());
        let wind = current
            .map(|frame| frame.wind)
            .or_else(|| WorldWind3d::from_world(world));
        Self {
            params: wind.unwrap_or_default().sanitized(),
            authored: wind.is_some(),
            current,
            previous: history.map(|history| *history.previous()),
            ..Self::default()
        }
    }

    pub(crate) fn at_time(self, time_seconds: f32) -> Self {
        Self {
            time_seconds,
            ..self
        }
    }

    pub(crate) fn globals(self, origin: [f64; 3]) -> GlobalShaderParams {
        self.sample(self.current.as_ref(), self.time_seconds, origin)
    }

    pub(crate) fn previous_globals(
        self,
        delta_seconds: f32,
        origin: [f64; 3],
    ) -> GlobalShaderParams {
        self.sample(
            self.previous.as_ref(),
            (self.time_seconds - delta_seconds).max(0.0),
            origin,
        )
    }

    fn sample(
        self,
        environment: Option<&EnvironmentFrame3d>,
        time: f32,
        origin: [f64; 3],
    ) -> GlobalShaderParams {
        environment.map_or_else(
            || GlobalShaderParams::new(self.params, time, origin),
            |frame| GlobalShaderParams::from_environment(frame, origin),
        )
    }
}

/// Borrowed global wind field and the residency token for its sampled texture.
#[derive(Clone, Debug)]
pub struct WindField3d {
    pub params: WorldWind3d,
    /// True when the world provides environment history or an active wind component.
    pub authored: bool,
    pub time_seconds: f32,
    /// RGBA8 UNORM channels contain rolling gust, fine gust, and XZ curl.
    /// Use a linear repeat sampler and decode each channel with `value * 2 - 1`.
    pub noise: wgpu::TextureView,
    pub noise_residency: GpuAllocationId,
    wind: ExtractedWind3d,
}

impl WindField3d {
    /// Packs the extracted environment at the supplied absolute view origin.
    pub fn globals(&self, origin: [f64; 3]) -> GlobalShaderParams {
        self.wind.globals(origin)
    }
}

pub(crate) struct WindNoise {
    pub(crate) epoch: GpuEpoch,
    view: wgpu::TextureView,
    residency: GpuAllocation,
}

impl WindNoise {
    pub(crate) fn new(context: &mut RenderPassContext<'_>) -> Self {
        let size = wgpu::Extent3d {
            width: SIZE as u32,
            height: SIZE as u32,
            depth_or_array_layers: 1,
        };
        let texture =
            context.create_sampled_texture("3D wind noise", size, wgpu::TextureFormat::Rgba8Unorm);
        let pixels: Vec<_> = (0..SIZE)
            .flat_map(|y| (0..SIZE).map(move |x| texel(x, y)))
            .collect();
        context.write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(&pixels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.width * 4),
                rows_per_image: Some(size.height),
            },
            size,
        );
        Self {
            epoch: context.epoch,
            view: texture.create_view(&Default::default()),
            residency: GpuAllocation::default(),
        }
    }

    pub(crate) fn view(&self, wind: ExtractedWind3d) -> WindField3d {
        WindField3d {
            params: wind.params,
            authored: wind.authored,
            time_seconds: wind.time_seconds,
            wind,
            noise: self.view.clone(),
            noise_residency: self.residency.id(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/wind.rs"]
mod tests;
