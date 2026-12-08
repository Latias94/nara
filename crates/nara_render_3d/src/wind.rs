use std::{
    f32::consts::TAU,
    sync::{Arc, Weak},
};

use nara_core::Vec2;
use nara_ecs::Resource;
use nara_render_core::gpu::{GpuEpoch, RenderPassContext};

/// Global horizontal wind in world-space XZ coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Resource)]
pub struct WorldWind3d {
    pub direction: Vec2,
    /// Base wind in meters per second.
    pub speed: f32,
    pub gust_strength: f32,
    /// Gust oscillation in hertz.
    pub gust_frequency: f32,
    /// World-space meters per noise tile.
    pub noise_scale: f32,
    pub turbulence: f32,
}

impl Default for WorldWind3d {
    fn default() -> Self {
        Self {
            direction: Vec2::new(0.866, 0.5).normalize(),
            speed: 4.0,
            gust_strength: 0.45,
            gust_frequency: 0.35,
            noise_scale: 48.0,
            turbulence: 0.3,
        }
    }
}

impl WorldWind3d {
    pub(crate) fn sanitized(self) -> Self {
        let default = Self::default();
        let bounded = |value: f32, fallback: f32, min: f32, max: f32| {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        };
        Self {
            direction: self.direction.try_normalize().unwrap_or(default.direction),
            speed: bounded(self.speed, default.speed, 0.0, 1e4),
            gust_strength: bounded(self.gust_strength, default.gust_strength, 0.0, 1.0),
            gust_frequency: bounded(self.gust_frequency, default.gust_frequency, 0.0, 1e3),
            noise_scale: bounded(self.noise_scale, default.noise_scale, 1e-3, f32::MAX),
            turbulence: bounded(self.turbulence, default.turbulence, 0.0, 1.0),
        }
    }

    /// Samples the periodic GPU field with the equivalent of linear repeat filtering.
    #[must_use]
    pub fn sample_wind(&self, world_xz: Vec2, time_seconds: f32) -> Vec2 {
        let wind = self.sanitized();
        let time = if time_seconds.is_finite() {
            f64::from(time_seconds)
        } else {
            0.0
        };
        let uv = (world_xz.as_dvec2() - wind.direction.as_dvec2() * (f64::from(wind.speed) * time))
            / f64::from(wind.noise_scale);
        let wrap = |v: f64| {
            if v.is_finite() {
                v.rem_euclid(1.0) as f32
            } else {
                0.0
            }
        };
        let position = Vec2::new(wrap(uv.x), wrap(uv.y)) * SIZE as f32 - 0.5;
        let base = position.floor();
        let weight = position - base;
        let corner = |x, y| texel(base.x as i32 + x, base.y as i32 + y);
        let samples = [corner(0, 0), corner(1, 0), corner(0, 1), corner(1, 1)];
        let [rolling, detail, curl_x, curl_z] = std::array::from_fn(|channel| {
            let [a, b, c, d] = samples.map(|pixel| f32::from(pixel[channel]));
            let top = a + (b - a) * weight.x;
            let bottom = c + (d - c) * weight.x;
            (top + (bottom - top) * weight.y) * (2.0 / 255.0) - 1.0
        });
        let phase = (time * f64::from(wind.gust_frequency)).rem_euclid(1.0) as f32 * TAU;
        let gust = (0.75 * rolling + 0.25 * detail) * phase.cos();
        let direction = wind.direction * (1.0 + wind.gust_strength * gust)
            + Vec2::new(curl_x, curl_z) * wind.turbulence;
        direction * wind.speed
    }
}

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

const SIZE: i32 = 256;

fn texel(x: i32, y: i32) -> [u8; 4] {
    let x = (x.rem_euclid(SIZE) as f32 + 0.5) * (TAU / SIZE as f32);
    let y = (y.rem_euclid(SIZE) as f32 + 0.5) * (TAU / SIZE as f32);
    let curl_a = (2.0 * x + y).cos();
    let curl_b = (x - 3.0 * y).cos();
    [
        0.65 * (x + y).sin() + 0.35 * (2.0 * x - y).sin(),
        0.6 * (5.0 * x + 3.0 * y).sin() + 0.4 * (4.0 * x - 7.0 * y).cos(),
        (curl_a - 3.0 * curl_b) * 0.25,
        -(2.0 * curl_a + curl_b) / 3.0,
    ]
    .map(|v| ((v * 0.5 + 0.5) * 255.0).round() as u8)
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
