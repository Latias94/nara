//! Linear RGBA8 surface maps and the common byte export path.
use crate::{Canvas2d, Field2d, TextureGenError as Error, TileDomain, WrapMode};
use nara_asset_formats::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::Color;

pub(crate) fn image(
    domain: TileDomain,
    space: ImageColorSpace,
    mut pixel: impl FnMut(usize) -> Color,
) -> Result<ImageAsset, Error> {
    let mut bytes = Vec::new();
    let len = domain
        .pixel_count()
        .checked_mul(4)
        .ok_or(Error::InvalidDimensions {
            width: domain.width(),
            height: domain.height(),
        })?;
    bytes.try_reserve_exact(len)?;
    for i in 0..domain.pixel_count() {
        let c = pixel(i);
        bytes.extend(if space == ImageColorSpace::Srgb {
            c.to_srgb_u8()
        } else {
            c.to_array().map(|x| (x.clamp(0., 1.) * 255.).round() as u8)
        });
    }
    Ok(ImageAsset::new(
        ImageExtent::new(domain.width(), domain.height()),
        ImageFormat::Rgba8,
        space,
        bytes,
    )?)
}

fn normal(x: f64, y: f64) -> Color {
    let z = 1. / (1. + x * x + y * y).sqrt();
    let encode = |n: f64| (0.5 + 0.5 * n * z) as f32;
    Color::rgb(encode(x), encode(y), encode(1.))
}

/// glTF / Nara PBR: +X follows +u (right), +Y follows the signed bitangent
/// (+v, down in the source image), +Z points out. Central differences are
/// per unit UV, so strength is independent of resolution. The encoded vector
/// is normalize(-strength * dh/du, -strength * dh/dv, 1). For green-up
/// sprites use [alpha_to_bevel_normal] or invert this map's green channel.
pub fn height_to_normal(
    height: &Field2d,
    strength: f32,
    wrap: WrapMode,
) -> Result<ImageAsset, Error> {
    if !strength.is_finite() {
        return Err(Error::InvalidParameter("normal strength"));
    }
    height.validate_finite()?;
    let domain = height.domain(wrap);
    let sample = |x, y| f64::from(height.values()[domain.wrap_index(x, y)]);
    let scale = 0.5 * f64::from(strength);
    image(domain, ImageColorSpace::Linear, |i| {
        let x = i as i32 % domain.width() as i32;
        let y = i as i32 / domain.width() as i32;
        normal(
            (sample(x - 1, y) - sample(x + 1, y)) * scale * f64::from(domain.width()),
            (sample(x, y - 1) - sample(x, y + 1)) * scale * f64::from(domain.height()),
        )
    })
}

/// glTF channels: occlusion (default white), roughness, metallic (default black).
pub struct PackedOrm<'a> {
    pub ao: Option<&'a Field2d>,
    pub roughness: &'a Field2d,
    pub metallic: Option<&'a Field2d>,
}

impl PackedOrm<'_> {
    pub fn pack(&self) -> Result<ImageAsset, Error> {
        let domain = self.roughness.domain(WrapMode::Clamp);
        for field in [Some(self.roughness), self.ao, self.metallic]
            .into_iter()
            .flatten()
        {
            domain.check_size(field.domain(WrapMode::Clamp))?;
            field.validate_finite()?;
        }
        image(domain, ImageColorSpace::Linear, |i| {
            Color::rgb(
                self.ao.map_or(1., |f| f.values()[i]),
                self.roughness.values()[i],
                self.metallic.map_or(0., |f| f.values()[i]),
            )
        })
    }
}

/// Interior chamfer distance. Outside the sprite (including beyond its
/// texture bounds) is transparent. Each pass visits only finalized neighbors.
fn chamfer(mask: &Field2d) -> Result<Field2d, Error> {
    let w = mask.width() as usize;
    let h = mask.height() as usize;
    let mut distance = mask.map(|a| if a >= 0.5 { f32::INFINITY } else { 0. })?;
    let d = distance.values_mut();
    for step in [1_isize, -1] {
        for k in 0..d.len() {
            let i = if step > 0 { k } else { d.len() - 1 - k };
            if d[i] == 0. {
                continue;
            }
            let (x, y) = (i % w, i / w);
            if x == 0 || x + 1 == w || y == 0 || y + 1 == h {
                d[i] = 1.;
                continue;
            }
            let row = i.wrapping_add_signed(-step * w as isize);
            let axial = d[i.wrapping_add_signed(-step)].min(d[row]) + 1.;
            let diagonal = d[row - 1].min(d[row + 1]) + std::f32::consts::SQRT_2;
            d[i] = d[i].min(axial).min(diagonal);
        }
    }
    Ok(distance)
}

/// Nara 2D sprite tangent frame: +X right, +Y up (green), +Z toward the
/// viewer. The 0.5 alpha contour bounds a bevel of the given pixel width.
/// Strength sets the slope at the rim. The exterior and deep interior are flat.
pub fn alpha_to_bevel_normal(
    alpha_mask: &Field2d,
    bevel_width_px: f32,
    strength: f32,
) -> Result<ImageAsset, Error> {
    if !bevel_width_px.is_finite() || bevel_width_px <= 0. || !strength.is_finite() {
        return Err(Error::InvalidParameter("bevel width or strength"));
    }
    alpha_mask.validate_finite()?;
    let distance = chamfer(alpha_mask)?;
    let w = distance.width() as i32;
    let h = distance.height() as i32;
    let sample = |x: i32, y: i32| {
        if (0..w).contains(&x) && (0..h).contains(&y) {
            distance.values()[(y * w + x) as usize]
        } else {
            0.
        }
    };
    image(
        distance.domain(WrapMode::Clamp),
        ImageColorSpace::Linear,
        |i| {
            let d = distance.values()[i];
            if d == 0. || d - 1. >= bevel_width_px {
                return normal(0., 0.);
            }
            let (x, y) = (i as i32 % w, i as i32 / w);
            let slope = f64::from(strength) * (1. - f64::from(d - 1.) / f64::from(bevel_width_px));
            normal(
                0.5 * slope * f64::from(sample(x - 1, y) - sample(x + 1, y)),
                0.5 * slope * f64::from(sample(x, y + 1) - sample(x, y - 1)),
            )
        },
    )
}

/// Linear RGB specular multiplier, with alpha replaced by the roughness multiplier.
pub fn pack_specular_roughness_2d(
    specular_rgb: &Canvas2d,
    roughness: &Field2d,
) -> Result<ImageAsset, Error> {
    specular_rgb
        .domain
        .check_size(roughness.domain(WrapMode::Clamp))?;
    roughness.validate_finite()?;
    if specular_rgb
        .pixels()
        .iter()
        .any(|c| ![c.r, c.g, c.b].into_iter().all(f32::is_finite))
    {
        return Err(Error::InvalidParameter("non-finite specular channel"));
    }
    image(specular_rgb.domain, ImageColorSpace::Linear, |i| Color {
        a: roughness.values()[i],
        ..specular_rgb.pixels()[i]
    })
}

#[cfg(feature = "render-data")]
pub fn pack_light_surface_2d(
    normal_map: impl Into<Option<ImageAsset>>,
    specular_roughness_map: impl Into<Option<ImageAsset>>,
    mask_map: impl Into<Option<ImageAsset>>,
    normal_scale: f32,
    specular: Color,
    roughness: f32,
) -> nara_render_data::LightSurface2d {
    use nara_asset_formats::AssetSlot;
    nara_render_data::LightSurface2d {
        normal_map: normal_map.into().map(AssetSlot::inline),
        specular_roughness_map: specular_roughness_map.into().map(AssetSlot::inline),
        mask_map: mask_map.into().map(AssetSlot::inline),
        normal_scale,
        specular,
        roughness,
    }
}
