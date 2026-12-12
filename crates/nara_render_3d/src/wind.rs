use nara_render_core::gpu::{GpuAllocation, GpuAllocationId};
use nara_render_core::gpu::{GpuEpoch, RenderPassContext};
use nara_render_data::wind3d::{SIZE, texel};
pub use nara_render_data::{WorldWind3d, WorldWindState3d};

pub(crate) fn vertex_wind_phase([x, _, z]: [f64; 3], params: WorldWind3d, time: f32) -> [f32; 4] {
    let advection = params.direction.as_dvec2() * (f64::from(params.speed) * f64::from(time));
    let scale = f64::from(params.noise_scale);
    [
        ((x - advection.x) / scale).rem_euclid(1.0) as f32,
        ((z - advection.y) / scale).rem_euclid(1.0) as f32,
        0.0,
        0.0,
    ]
}

/// Borrowed global wind field and the residency token for its sampled texture.
#[derive(Clone, Debug)]
pub struct WindField3d {
    pub params: WorldWind3d,
    /// True when the world provides an authored [`WorldWind3d`] component or [`WorldWindState3d`].
    pub authored: bool,
    pub time_seconds: f32,
    /// RGBA8 UNORM channels contain rolling gust, fine gust, and XZ curl.
    /// Use a linear repeat sampler and decode each channel with `value * 2 - 1`.
    pub noise: wgpu::TextureView,
    pub noise_residency: GpuAllocationId,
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

    pub(crate) fn view(
        &self,
        params: WorldWind3d,
        authored: bool,
        time_seconds: f32,
    ) -> WindField3d {
        WindField3d {
            params,
            authored,
            time_seconds,
            noise: self.view.clone(),
            noise_residency: self.residency.id(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/wind.rs"]
mod tests;
