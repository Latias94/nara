use std::{
    collections::HashMap,
    f32::consts::{PI, TAU},
};

use nara_asset::image::{ImageAsset, ImageColorSpace, ImageContentHash};
use nara_core::Vec3;

pub(super) type Irradiance = [[f32; 4]; 9];

#[derive(Default)]
pub(super) struct EnvironmentCache(HashMap<ImageContentHash, Irradiance>);

impl EnvironmentCache {
    pub(super) fn irradiance(&mut self, image: &ImageAsset) -> Irradiance {
        let hash = image.content_hash();
        if let Some(&irradiance) = self.0.get(&hash) {
            return irradiance;
        }
        let irradiance = project_irradiance(image);
        if self.0.len() < 128 {
            self.0.insert(hash, irradiance);
        }
        irradiance
    }
}

// Project an equirectangular image into three bands of real spherical harmonics, then
// convolve them with a Lambert cosine lobe. A constant image yields its linear color.
fn project_irradiance(image: &ImageAsset) -> Irradiance {
    const COLUMNS: u32 = 64;
    const ROWS: u32 = 32;
    let extent = image.extent();
    let srgb = image.color_space() == ImageColorSpace::Srgb;
    let mut coefficients = [Vec3::ZERO; 9];
    for row in 0..ROWS {
        let theta = PI * (row as f32 + 0.5) / ROWS as f32;
        let (ring, y) = theta.sin_cos();
        let low = PI * row as f32 / ROWS as f32;
        let high = PI * (row + 1) as f32 / ROWS as f32;
        let solid_angle = (low.cos() - high.cos()) * TAU / COLUMNS as f32;
        let pixel_y =
            (u64::from(extent.height) * u64::from(row * 2 + 1) / u64::from(ROWS * 2)) as usize;
        for column in 0..COLUMNS {
            let phi = TAU * ((column as f32 + 0.5) / COLUMNS as f32 - 0.5);
            let (sin_phi, cos_phi) = phi.sin_cos();
            let x = ring * cos_phi;
            let z = ring * sin_phi;
            let pixel_x = (u64::from(extent.width) * u64::from(column * 2 + 1)
                / u64::from(COLUMNS * 2)) as usize;
            let start = (pixel_y * extent.width as usize + pixel_x) * 4;
            let channels = &image.pixels()[start..start + 3];
            let decode = |channel| {
                let value = f32::from(channel) / 255.0;
                if !srgb {
                    value
                } else if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            let rgb = Vec3::new(
                decode(channels[0]),
                decode(channels[1]),
                decode(channels[2]),
            );
            // Keep this basis in the same order as diffuse_environment in the shader.
            let basis = [
                0.282_095,
                0.488_603 * x,
                0.488_603 * y,
                0.488_603 * z,
                1.092_548 * x * y,
                1.092_548 * y * z,
                1.092_548 * x * z,
                0.315_392 * (3.0 * y * y - 1.0),
                0.546_274 * (x * x - z * z),
            ];
            for (coefficient, basis) in coefficients.iter_mut().zip(basis) {
                *coefficient += rgb * (basis * solid_angle);
            }
        }
    }
    std::array::from_fn(|index| {
        let band_scale = match index {
            0 => 1.0,
            1..=3 => 2.0 / 3.0,
            _ => 0.25,
        };
        (coefficients[index] * band_scale).extend(0.0).to_array()
    })
}
