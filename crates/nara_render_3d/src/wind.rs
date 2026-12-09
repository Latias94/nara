use nara_render_core::gpu::{GpuEpoch, RenderPassContext};
use nara_render_data::wind3d::{SIZE, texel};
pub use nara_render_data::{WorldWind3d, WorldWindState3d};
use std::sync::{Arc, Weak};
/// Borrowed global wind field and the residency token for its sampled texture.
#[derive(Clone, Debug)]
pub struct WorldWind3dView<'a> {
    pub params: WorldWind3d,
    pub time_seconds: f32,
    /// RGBA8 UNORM channels contain rolling gust, fine gust, and XZ curl.
    /// Use a linear repeat sampler and decode each channel with `value * 2 - 1`.
    pub noise: &'a wgpu::TextureView,
    pub noise_residency: Weak<()>,
}

pub(crate) struct WindNoise {
    pub(crate) epoch: GpuEpoch,
    view: wgpu::TextureView,
    residency: Arc<()>,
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
            residency: Arc::new(()),
        }
    }

    pub(crate) fn view(&self, params: WorldWind3d, time_seconds: f32) -> WorldWind3dView<'_> {
        WorldWind3dView {
            params,
            time_seconds,
            noise: &self.view,
            noise_residency: Arc::downgrade(&self.residency),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;

    #[test]
    fn wind_repeats_and_is_continuous_at_tile_boundaries() {
        let wind = WorldWind3d::default();
        let point = Vec2::new(0.0, 8.0);
        let sample = wind.sample_wind(point, 0.0);
        for axis in [Vec2::X, Vec2::Y] {
            assert!(
                sample.abs_diff_eq(wind.sample_wind(point + wind.noise_scale * axis, 0.0), 1e-5)
            );
            assert!(
                wind.sample_wind(point + 1e-4 * axis, 0.0)
                    .abs_diff_eq(wind.sample_wind(point - 1e-4 * axis, 0.0), 1e-3)
            );
        }
        assert_ne!(wind.sample_wind(point, 1.0), sample);
        assert_eq!(
            WorldWind3d { speed: 0.0, ..wind }.sample_wind(point, 1.0),
            Vec2::ZERO
        );
    }
}
