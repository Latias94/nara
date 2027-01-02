use std::{collections::HashMap, sync::Arc};

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImageMip, f16_to_f32,
};
use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Resource};
use nara_render_frame::{RenderTarget, RenderViewId};

use nara_render_data::RenderLayers;
pub use nara_scene::components::Sprite3dFilterMode;

/// Displaced depth-map parameters mirrored from `Sprite3dDepthMap` for CPU ray picking.
#[derive(Clone, Debug, PartialEq)]
pub struct Sprite3dPickDepthMap {
    pub image: Arc<ImageAsset>,
    pub near_offset: f32,
    pub far_offset: f32,
    pub view_ray_axis: bool,
}

/// GPU-free committed world-space quad for one rendered `Sprite3d` instance.
///
/// Local quad UV `(u, v)` in `[0, 1]^2` maps to:
/// `center + (2.0 * u - 1.0) * right_half + (1.0 - 2.0 * v) * up_half`.
///
/// Alpha-test picking reads uncompressed `Rgba8` and `Rgba16Float` pixel data directly and
/// matches GPU atlas half-texel clamping and optional pixel outlines. GPU-compressed formats
/// (`BC*`, `ETC2`, `ASTC`) do not perform CPU block decoding and fall back to quad-bounds
/// intersection.
#[derive(Clone, Debug, PartialEq)]
pub struct Sprite3dPickQuad {
    pub entity: Entity,
    pub render_layers: RenderLayers,
    pub center: Vec3,
    pub right_half: Vec3,
    pub up_half: Vec3,
    pub uv_min: Vec2,
    pub uv_max: Vec2,
    pub flip_x: bool,
    pub flip_y: bool,
    pub alpha_cutoff: f32,
    pub double_sided: bool,
    /// Mirrors GPU filtering mode: `SharpBilinear` and `Nearest` snap to texel centers,
    /// `Linear` uses bilinear alpha interpolation clamped inside `[uv_min, uv_max]`.
    pub filter_mode: Sprite3dFilterMode,
    /// Outline opacity (`<= 0.0` disables outline coverage in CPU picking).
    pub outline_alpha: f32,
    /// Outline sample offset in texture texels (`<= 0.0` disables outline coverage).
    pub outline_width_texels: f32,
    /// Deterministic tie-breaker for equal-depth overlapping sprites (larger wins in front).
    pub sort_key: f32,
    pub image: Option<Arc<ImageAsset>>,
    /// Ordered visible `(image, tint_alpha)` stack when the sprite uses `Sprite3dLayers`.
    /// Empty for single-image sprites.
    pub layer_images: Vec<(Arc<ImageAsset>, f32)>,
    /// Optional depth-map displacement matching GPU `Sprite3dDepthMap` (`None` for flat cards).
    pub depth_map: Option<Sprite3dPickDepthMap>,
}

/// Result of intersecting a 3D ray against a committed [`Sprite3dPickQuad`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sprite3dPickHit {
    pub entity: Entity,
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
    pub uv: Vec2,
    pub sort_key: f32,
}

impl Sprite3dPickQuad {
    /// Intersects `ray` against this sprite quad, solving the exact 2x2 Gram system for
    /// sheared/non-orthogonal axes and honoring `Rgba8` alpha-test + outline coverage when
    /// `image` is present and `alpha_cutoff > 0.0`.
    #[must_use]
    pub fn intersect_ray(&self, ray: Ray3d, max_distance: f32) -> Option<Sprite3dPickHit> {
        self.intersect_relative(ray, max_distance, self.center, Vec3::ZERO)
            .map(|(hit, _)| hit)
    }
    /// Intersect without rounding a local offset into a large world position.
    pub fn intersect_split(
        &self,
        ray: Ray3d,
        limit: f32,
        anchor: Vec3,
        offset: Vec3,
    ) -> Option<Sprite3dPickHit> {
        self.intersect_split_precise(ray, limit, anchor, offset)
            .map(|(hit, _)| hit)
    }
    /// Intersect in `f64` without truncating large world coordinates, returning both the
    /// [`Sprite3dPickHit`] and the exact `f64` hit distance along `ray`.
    pub fn intersect_split_precise(
        &self,
        ray: Ray3d,
        limit: f32,
        anchor: Vec3,
        offset: Vec3,
    ) -> Option<(Sprite3dPickHit, f64)> {
        self.intersect_relative(ray, limit, anchor, offset)
    }
    fn intersect_relative(
        &self,
        ray: Ray3d,
        max_distance: f32,
        anchor: Vec3,
        offset: Vec3,
    ) -> Option<(Sprite3dPickHit, f64)> {
        let relative = (anchor.as_dvec3() - ray.origin().as_dvec3()) + offset.as_dvec3();
        if !max_distance.is_finite() || max_distance < 0.0 || !relative.is_finite() {
            return None;
        }
        let right_d = self.right_half.as_dvec3();
        let up_d = self.up_half.as_dvec3();
        let a = right_d.dot(right_d);
        let b = right_d.dot(up_d);
        let c = up_d.dot(up_d);
        let gram_det = a * c - b * b;
        if !a.is_finite()
            || !b.is_finite()
            || !c.is_finite()
            || !gram_det.is_finite()
            || a <= 1e-12
            || c <= 1e-12
            || gram_det <= 1e-16
            || gram_det <= 1e-12 * a * c
        {
            return None;
        }
        let raw_normal = right_d.cross(up_d);
        let normal_len = raw_normal.length();
        if !normal_len.is_finite() || normal_len <= 1e-12 {
            return None;
        }
        let normal_d = raw_normal / normal_len;
        let dir_d = ray.direction().as_dvec3();
        let denom = dir_d.dot(normal_d);
        if !denom.is_finite() || denom.abs() <= 1e-6 {
            return None;
        }
        if !self.double_sided && denom > 0.0 {
            return None;
        }
        let distance_d = relative.dot(normal_d) / denom;
        if !distance_d.is_finite() || distance_d < 0.0 {
            return None;
        }
        if self.depth_map.is_none() && distance_d > f64::from(max_distance) {
            return None;
        }
        let mut normal = normal_d.as_vec3();
        if denom > 0.0 {
            normal = -normal;
        }
        let offset = dir_d * distance_d - relative;
        let rhs_x = offset.dot(right_d);
        let rhs_y = offset.dot(up_d);
        let local_x = ((c * rhs_x - b * rhs_y) / gram_det) as f32;
        let local_y = ((a * rhs_y - b * rhs_x) / gram_det) as f32;
        if !(-1.0..=1.0).contains(&local_x) || !(-1.0..=1.0).contains(&local_y) {
            return None;
        }
        let mut u = 0.5 * (local_x + 1.0);
        let mut v = 0.5 * (1.0 - local_y);
        if self.flip_x {
            u = 1.0 - u;
        }
        if self.flip_y {
            v = 1.0 - v;
        }
        let uv = self.uv_min + (self.uv_max - self.uv_min) * Vec2::new(u, v);
        if !uv.is_finite() || !self.uv_min.cmple(self.uv_max).all() {
            return None;
        }
        if self.alpha_cutoff.is_finite() && self.alpha_cutoff > 0.0 {
            if !self.layer_images.is_empty() {
                if !self.sample_layered_coverage_passes(uv) {
                    return None;
                }
            } else if let Some(image) = self.image.as_deref() {
                if !self.sample_coverage_passes(image, uv) {
                    return None;
                }
            } else if self.alpha_cutoff > 1.0 {
                // Without an image the GPU samples a 1.0-alpha white fallback texture.
                return None;
            }
        }
        let (final_rel, final_distance_d) = if let Some(dm) = self.depth_map.as_ref() {
            if let Some(depth_sample) = sample_depth_map(&dm.image, uv, self.uv_min, self.uv_max) {
                let near = if dm.near_offset.is_finite() {
                    dm.near_offset
                } else {
                    0.0
                };
                let far = if dm.far_offset.is_finite() {
                    dm.far_offset
                } else {
                    0.0
                };
                let disp =
                    f64::from(near) + (f64::from(far) - f64::from(near)) * f64::from(depth_sample);
                let axis_d = if dm.view_ray_axis { -dir_d } else { normal_d };
                let displaced_rel = dir_d * distance_d + axis_d * disp;
                let displaced_dist = displaced_rel.dot(dir_d);
                (displaced_rel, displaced_dist)
            } else {
                (dir_d * distance_d, distance_d)
            }
        } else {
            (dir_d * distance_d, distance_d)
        };
        if !final_distance_d.is_finite()
            || final_distance_d < 0.0
            || final_distance_d > f64::from(max_distance)
        {
            return None;
        }
        let final_distance_d = if final_distance_d == 0.0 {
            0.0
        } else {
            final_distance_d
        };
        let distance = (final_distance_d as f32).abs();
        if !distance.is_finite() || distance > max_distance {
            return None;
        }
        let point = (ray.origin().as_dvec3() + final_rel).as_vec3();
        Some((
            Sprite3dPickHit {
                entity: self.entity,
                distance,
                point,
                normal,
                uv,
                sort_key: if self.sort_key.is_finite() {
                    self.sort_key
                } else {
                    0.0
                },
            },
            final_distance_d,
        ))
    }

    fn sample_coverage_passes(&self, image: &ImageAsset, uv: Vec2) -> bool {
        if !image.format().is_uncompressed() {
            return true;
        }
        let logical_extent = image.extent();
        if logical_extent.width == 0 || logical_extent.height == 0 {
            return false;
        }
        let mip = image.resident_base_mip();
        if mip.extent.width == 0 || mip.extent.height == 0 {
            return false;
        }
        let format = image.format();
        let cutoff = self.alpha_cutoff;
        let (center, alpha) = match self.filter_mode {
            Sprite3dFilterMode::Nearest => {
                // Match GPU `pixel_uv` + `nearest_texel`: keep raw UV for outline neighbors.
                let (x, y) = nearest_texel_coord(uv, self.uv_min, self.uv_max, mip.extent);
                (uv, uncompressed_texel_alpha(format, mip, x, y))
            }
            Sprite3dFilterMode::SharpBilinear => {
                let raw_clamped = clamp_uv_inside_region(uv, self.uv_min, self.uv_max, mip.extent);
                let extent = Vec2::new(mip.extent.width as f32, mip.extent.height as f32);
                let snapped = ((raw_clamped * extent).floor() + Vec2::splat(0.5)) / extent;
                let center = clamp_uv_inside_region(snapped, self.uv_min, self.uv_max, mip.extent);
                (center, sample_uncompressed_alpha(format, mip, center, true))
            }
            Sprite3dFilterMode::Linear => {
                let center = clamp_uv_inside_region(uv, self.uv_min, self.uv_max, mip.extent);
                (
                    center,
                    sample_uncompressed_alpha(format, mip, center, false),
                )
            }
        };
        if alpha >= cutoff {
            return true;
        }
        if self.outline_alpha.is_finite()
            && self.outline_alpha > 0.0
            && self.outline_width_texels.is_finite()
            && self.outline_width_texels > 0.0
        {
            let dx = self.outline_width_texels / logical_extent.width as f32;
            let dy = self.outline_width_texels / logical_extent.height as f32;
            for offset in [
                Vec2::new(dx, 0.0),
                Vec2::new(-dx, 0.0),
                Vec2::new(0.0, dy),
                Vec2::new(0.0, -dy),
            ] {
                let candidate = center + offset;
                if candidate.x < self.uv_min.x
                    || candidate.y < self.uv_min.y
                    || candidate.x >= self.uv_max.x
                    || candidate.y >= self.uv_max.y
                {
                    continue;
                }
                let neighbor_alpha = if self.filter_mode == Sprite3dFilterMode::Nearest {
                    let (x, y) =
                        nearest_texel_coord(candidate, self.uv_min, self.uv_max, mip.extent);
                    uncompressed_texel_alpha(format, mip, x, y)
                } else {
                    let sample_uv =
                        clamp_uv_inside_region(candidate, self.uv_min, self.uv_max, mip.extent);
                    sample_uncompressed_alpha(format, mip, sample_uv, false)
                };
                if neighbor_alpha >= cutoff {
                    return true;
                }
            }
        }
        false
    }

    /// Evaluates Porter-Duff source-over composited alpha at one integer composite texel,
    /// matching GPU `layer_composite.wesl` (nearest layer sampling + UNORM8 target blend).
    fn composite_texel_alpha(&self, x: u32, y: u32, composite_extent: ImageExtent) -> f32 {
        let u = (x as f32 + 0.5) / composite_extent.width as f32;
        let v = (y as f32 + 0.5) / composite_extent.height as f32;
        let mut acc = 0.0_f32;
        for (image, tint_alpha) in &self.layer_images {
            let tint_a = if tint_alpha.is_finite() {
                tint_alpha.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if tint_a <= 0.0 {
                continue;
            }
            let layer_a = if !image.format().is_uncompressed() {
                tint_a
            } else {
                let mip = image.resident_base_mip();
                if mip.extent.width == 0 || mip.extent.height == 0 {
                    0.0
                } else {
                    let lx =
                        ((u * mip.extent.width as f32).floor() as u32).min(mip.extent.width - 1);
                    let ly =
                        ((v * mip.extent.height as f32).floor() as u32).min(mip.extent.height - 1);
                    uncompressed_texel_alpha(image.format(), mip, lx, ly) * tint_a
                }
            };
            acc = layer_a + acc * (1.0 - layer_a);
            acc = (acc.clamp(0.0, 1.0) * 255.0).round() / 255.0;
        }
        acc
    }

    /// Samples the composited layer alpha at `uv`: composites integer texels first (matching
    /// the GPU offscreen composite pass), then applies nearest or bilinear filtering.
    fn sample_layered_alpha(&self, uv: Vec2, composite_extent: ImageExtent, nearest: bool) -> f32 {
        if nearest {
            let (x, y) = nearest_texel_coord(uv, self.uv_min, self.uv_max, composite_extent);
            return self.composite_texel_alpha(x, y, composite_extent);
        }
        let clamped = clamp_uv_inside_region(uv, self.uv_min, self.uv_max, composite_extent);
        let u = clamped.x.clamp(0.0, 1.0);
        let v = clamped.y.clamp(0.0, 1.0);
        let fx = (u * composite_extent.width as f32 - 0.5)
            .clamp(0.0, (composite_extent.width - 1) as f32);
        let fy = (v * composite_extent.height as f32 - 0.5)
            .clamp(0.0, (composite_extent.height - 1) as f32);
        let x0 = fx.floor() as u32;
        let y0 = fy.floor() as u32;
        let x1 = (x0 + 1).min(composite_extent.width - 1);
        let y1 = (y0 + 1).min(composite_extent.height - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let a00 = self.composite_texel_alpha(x0, y0, composite_extent);
        let a10 = if x1 == x0 {
            a00
        } else {
            self.composite_texel_alpha(x1, y0, composite_extent)
        };
        let a01 = if y1 == y0 {
            a00
        } else {
            self.composite_texel_alpha(x0, y1, composite_extent)
        };
        let a11 = if x1 == x0 {
            a01
        } else if y1 == y0 {
            a10
        } else {
            self.composite_texel_alpha(x1, y1, composite_extent)
        };
        let top = a00 + (a10 - a00) * tx;
        let bottom = a01 + (a11 - a01) * tx;
        top + (bottom - top) * ty
    }

    fn sample_layered_coverage_passes(&self, uv: Vec2) -> bool {
        let Some((base_image, _)) = self.layer_images.first() else {
            return false;
        };
        let logical_extent = base_image.extent();
        if logical_extent.width == 0 || logical_extent.height == 0 {
            return false;
        }
        let cutoff = self.alpha_cutoff;
        let (center, alpha) = match self.filter_mode {
            Sprite3dFilterMode::Nearest => {
                (uv, self.sample_layered_alpha(uv, logical_extent, true))
            }
            Sprite3dFilterMode::SharpBilinear => {
                let raw_clamped =
                    clamp_uv_inside_region(uv, self.uv_min, self.uv_max, logical_extent);
                let extent = Vec2::new(logical_extent.width as f32, logical_extent.height as f32);
                let snapped = ((raw_clamped * extent).floor() + Vec2::splat(0.5)) / extent;
                let center =
                    clamp_uv_inside_region(snapped, self.uv_min, self.uv_max, logical_extent);
                (
                    center,
                    self.sample_layered_alpha(center, logical_extent, true),
                )
            }
            Sprite3dFilterMode::Linear => {
                let center = clamp_uv_inside_region(uv, self.uv_min, self.uv_max, logical_extent);
                (
                    center,
                    self.sample_layered_alpha(center, logical_extent, false),
                )
            }
        };
        if alpha >= cutoff {
            return true;
        }
        if self.outline_alpha.is_finite()
            && self.outline_alpha > 0.0
            && self.outline_width_texels.is_finite()
            && self.outline_width_texels > 0.0
        {
            let dx = self.outline_width_texels / logical_extent.width as f32;
            let dy = self.outline_width_texels / logical_extent.height as f32;
            let neighbor_nearest = self.filter_mode == Sprite3dFilterMode::Nearest;
            for offset in [
                Vec2::new(dx, 0.0),
                Vec2::new(-dx, 0.0),
                Vec2::new(0.0, dy),
                Vec2::new(0.0, -dy),
            ] {
                let candidate = center + offset;
                if candidate.x < self.uv_min.x
                    || candidate.y < self.uv_min.y
                    || candidate.x >= self.uv_max.x
                    || candidate.y >= self.uv_max.y
                {
                    continue;
                }
                if self.sample_layered_alpha(candidate, logical_extent, neighbor_nearest) >= cutoff
                {
                    return true;
                }
            }
        }
        false
    }
}

fn nearest_texel_coord(uv: Vec2, uv_min: Vec2, uv_max: Vec2, extent: ImageExtent) -> (u32, u32) {
    let max_x = (extent.width as i32 - 1).max(0);
    let max_y = (extent.height as i32 - 1).max(0);
    let fw = extent.width as f32;
    let fh = extent.height as f32;
    let lo_x = ((uv_min.x * fw + 1e-4).floor() as i32).clamp(0, max_x);
    let lo_y = ((uv_min.y * fh + 1e-4).floor() as i32).clamp(0, max_y);
    let hi_x = ((uv_max.x * fw - 1e-4).floor() as i32).clamp(lo_x, max_x);
    let hi_y = ((uv_max.y * fh - 1e-4).floor() as i32).clamp(lo_y, max_y);
    let x = ((uv.x * fw).floor() as i32).clamp(lo_x, hi_x) as u32;
    let y = ((uv.y * fh).floor() as i32).clamp(lo_y, hi_y) as u32;
    (x, y)
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn sample_depth_map(image: &ImageAsset, uv: Vec2, uv_min: Vec2, uv_max: Vec2) -> Option<f32> {
    if !image.format().is_uncompressed() {
        return None;
    }
    let mip = image.resident_base_mip();
    if mip.extent.width == 0 || mip.extent.height == 0 {
        return None;
    }
    let (x, y) = nearest_texel_coord(uv, uv_min, uv_max, mip.extent);
    let texel = y as usize * mip.extent.width as usize + x as usize;
    match image.format() {
        ImageFormat::Rgba8 => {
            let r = f32::from(*mip.bytes.get(texel * 4)?) / 255.0;
            Some(if image.color_space() == ImageColorSpace::Srgb {
                srgb_to_linear(r)
            } else {
                r
            })
        }
        ImageFormat::Rgba16Float => {
            let offset = texel * 8;
            let pair = mip.bytes.get(offset..offset + 2)?;
            let value = f16_to_f32(u16::from_le_bytes([pair[0], pair[1]]));
            Some(if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            })
        }
        _ => None,
    }
}

fn clamp_uv_inside_region(
    uv: Vec2,
    uv_min: Vec2,
    uv_max: Vec2,
    extent: nara_asset::image::ImageExtent,
) -> Vec2 {
    let half = Vec2::new(0.5 / extent.width as f32, 0.5 / extent.height as f32);
    let min_x = uv_min.x.min(uv_max.x);
    let max_x = uv_min.x.max(uv_max.x);
    let min_y = uv_min.y.min(uv_max.y);
    let max_y = uv_min.y.max(uv_max.y);
    let x = if max_x - min_x <= 2.0 * half.x {
        0.5 * (min_x + max_x)
    } else {
        uv.x.clamp(min_x + half.x, max_x - half.x)
    };
    let y = if max_y - min_y <= 2.0 * half.y {
        0.5 * (min_y + max_y)
    } else {
        uv.y.clamp(min_y + half.y, max_y - half.y)
    };
    Vec2::new(x, y)
}

fn uncompressed_texel_alpha(format: ImageFormat, mip: ImageMip<'_>, x: u32, y: u32) -> f32 {
    let extent = mip.extent;
    let cx = x.min(extent.width - 1);
    let cy = y.min(extent.height - 1);
    let texel = cy as usize * extent.width as usize + cx as usize;
    match format {
        ImageFormat::Rgba8 => mip
            .bytes
            .get(texel * 4 + 3)
            .map_or(1.0, |&alpha_u8| f32::from(alpha_u8) / 255.0),
        ImageFormat::Rgba16Float => {
            let offset = texel * 8 + 6;
            mip.bytes.get(offset..offset + 2).map_or(1.0, |pair| {
                let value = f16_to_f32(u16::from_le_bytes([pair[0], pair[1]]));
                if value.is_finite() {
                    value.clamp(0.0, 1.0)
                } else {
                    0.0
                }
            })
        }
        _ => 1.0,
    }
}

fn sample_uncompressed_alpha(
    format: ImageFormat,
    mip: ImageMip<'_>,
    uv: Vec2,
    nearest: bool,
) -> f32 {
    let extent = mip.extent;
    let u = uv.x.clamp(0.0, 1.0);
    let v = uv.y.clamp(0.0, 1.0);
    if nearest {
        let x = ((u * extent.width as f32).floor() as u32).min(extent.width - 1);
        let y = ((v * extent.height as f32).floor() as u32).min(extent.height - 1);
        return uncompressed_texel_alpha(format, mip, x, y);
    }
    let fx = (u * extent.width as f32 - 0.5).clamp(0.0, (extent.width - 1) as f32);
    let fy = (v * extent.height as f32 - 0.5).clamp(0.0, (extent.height - 1) as f32);
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(extent.width - 1);
    let y1 = (y0 + 1).min(extent.height - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let a00 = uncompressed_texel_alpha(format, mip, x0, y0);
    let a10 = uncompressed_texel_alpha(format, mip, x1, y0);
    let a01 = uncompressed_texel_alpha(format, mip, x0, y1);
    let a11 = uncompressed_texel_alpha(format, mip, x1, y1);
    let top = a00 + (a10 - a00) * tx;
    let bottom = a01 + (a11 - a01) * tx;
    top + (bottom - top) * ty
}

/// Quad geometry and optional split centers in matching draw order.
#[derive(Clone, Debug, Default)]
pub struct Sprite3dPickBatch {
    quads: Vec<Sprite3dPickQuad>,
    centers: Vec<(Vec3, Vec3)>,
}
impl Sprite3dPickBatch {
    pub fn push(&mut self, quad: Sprite3dPickQuad, anchor: Vec3, offset: Vec3) {
        self.quads.push(quad);
        self.centers.push((anchor, offset));
    }
    pub fn quads(&self) -> &[Sprite3dPickQuad] {
        &self.quads
    }
    pub fn intersect(&self, index: usize, ray: Ray3d, limit: f32) -> Option<Sprite3dPickHit> {
        self.intersect_precise(index, ray, limit)
            .map(|(hit, _)| hit)
    }
    /// Intersect quad `index` in `f64`, returning both the hit and the unrounded `f64` distance.
    pub fn intersect_precise(
        &self,
        index: usize,
        ray: Ray3d,
        limit: f32,
    ) -> Option<(Sprite3dPickHit, f64)> {
        let quad = self.quads.get(index)?;
        let (anchor, offset) = self
            .centers
            .get(index)
            .copied()
            .unwrap_or((quad.center, Vec3::ZERO));
        quad.intersect_split_precise(ray, limit, anchor, offset)
    }
}

/// The producer supplies the stamp type so headless data users need no frame runtime.
type Batches = HashMap<RenderViewId, Arc<Sprite3dPickBatch>>;
struct Submission<S> {
    stamp: S,
    visible: Vec<RenderViewId>,
    views: Batches,
    displayed: bool,
    sequence: u64,
}
struct TargetQueue<S> {
    targets: HashMap<RenderTarget, Vec<Submission<S>>>,
    next_sequence: u64,
}
impl<S> Default for TargetQueue<S> {
    fn default() -> Self {
        Self {
            targets: HashMap::new(),
            next_sequence: 0,
        }
    }
}
impl<S> TargetQueue<S> {
    fn alloc_sequence(&mut self) -> u64 {
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.next_sequence
    }
}
#[derive(Clone, Resource)]
pub struct PresentedSpriteQuads<S: Send + Sync + 'static>(Arc<std::sync::RwLock<TargetQueue<S>>>);
impl<S: Send + Sync + 'static> Default for PresentedSpriteQuads<S> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<S: Send + Sync + Copy + Eq + 'static> PresentedSpriteQuads<S> {
    /// Replace an already confirmed presentation supplied by a host.
    pub fn publish(&self, target: RenderTarget, stamp: S, views: Batches) {
        let removed = {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sequence = queue.alloc_sequence();
            let entry = Submission {
                stamp,
                visible: views.keys().copied().collect(),
                views,
                displayed: true,
                sequence,
            };
            if entry.views.is_empty() {
                queue.targets.remove(&target)
            } else {
                queue.targets.insert(target, vec![entry])
            }
        };
        drop(removed);
    }
    /// The first pipeline freezes the final composited view set for all contributors.
    pub fn stage(&self, target: RenderTarget, stamp: S, visible: &[RenderViewId], views: Batches) {
        self.stage_with(target, stamp, || visible.to_vec(), views);
    }

    /// Compute compositing once for the target, outside the lock. Submission hooks
    /// for one packet run in order, and each contributes only its own views.
    pub fn stage_with(
        &self,
        target: RenderTarget,
        stamp: S,
        composited: impl FnOnce() -> Vec<RenderViewId>,
        mut views: Batches,
    ) {
        const MAX_PENDING: usize = 8;
        let existing = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .get(&target)
            .is_some_and(|frames| frames.iter().any(|f| f.stamp == stamp));
        let visible = (!existing).then(composited);
        let mut removed = Vec::new();
        let mut evicted = None;
        {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let frames = if existing {
                let Some(frames) = queue.targets.get_mut(&target) else {
                    return;
                };
                frames
            } else {
                queue.targets.entry(target).or_default()
            };
            let i = match frames.iter().position(|f| f.stamp == stamp) {
                Some(i) => i,
                None => {
                    // Retirement between lookup and merge wins over a late contributor.
                    let Some(visible) = visible else { return };
                    if frames.iter().filter(|f| !f.displayed).count() >= MAX_PENDING
                        && let Some(index) = frames.iter().position(|f| !f.displayed)
                    {
                        evicted = Some(frames.remove(index));
                    }
                    frames.push(Submission {
                        stamp,
                        visible,
                        views: Default::default(),
                        displayed: false,
                        sequence: 0,
                    });
                    frames.len() - 1
                }
            };
            let frame = &mut frames[i];
            for id in &frame.visible {
                if let Some(batch) = views.remove(id) {
                    removed.extend(frame.views.insert(*id, batch));
                }
            }
        }
        drop((removed, evicted));
    }
    /// Keep other outstanding submissions for out-of-order presentation.
    pub fn confirm(&self, target: RenderTarget, stamp: S) {
        let old = {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sequence = queue.alloc_sequence();
            let Some(frames) = queue.targets.get_mut(&target) else {
                return;
            };
            let Some(f) = frames.iter_mut().find(|f| f.stamp == stamp) else {
                return;
            };
            f.displayed = true;
            f.sequence = sequence;
            frames
                .iter()
                .position(|f| f.displayed && f.stamp != stamp)
                .map(|i| frames.remove(i))
        };
        drop(old);
    }
    pub fn stamps(&self) -> Vec<(RenderTarget, S)> {
        self.entries(false)
    }
    pub fn presentations(&self) -> Vec<(RenderTarget, S)> {
        self.entries(true)
    }
    fn entries(&self, displayed_only: bool) -> Vec<(RenderTarget, S)> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .targets
            .iter()
            .flat_map(|(&target, t)| {
                t.iter()
                    .filter(move |f| !displayed_only || f.displayed)
                    .map(move |f| (target, f.stamp))
            })
            .collect()
    }
    pub fn discard(&self, target: RenderTarget, stamp: S) {
        self.remove(target, stamp, None);
    }
    pub fn retire(&self, target: RenderTarget, stamp: S, view: RenderViewId) {
        self.remove(target, stamp, Some(view));
    }
    fn remove(&self, target: RenderTarget, stamp: S, view: Option<RenderViewId>) {
        let mut batch = None;
        let mut removed = None;
        let mut empty = None;
        {
            let mut queue = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(t) = queue.targets.get_mut(&target) else {
                return;
            };
            let Some(i) = t.iter().position(|f| f.stamp == stamp) else {
                return;
            };
            if let Some(view) = view {
                batch = t[i].views.remove(&view);
            }
            if view.is_none() || t[i].views.is_empty() {
                removed = Some(t.remove(i));
            }
            if t.is_empty() {
                empty = queue.targets.remove(&target);
            }
        }
        drop((batch, removed, empty));
    }
    pub fn snapshot(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        stamp: S,
    ) -> Option<Arc<Sprite3dPickBatch>> {
        let queue = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue
            .targets
            .get(&target)?
            .iter()
            .find(|f| f.displayed && f.stamp == stamp)?
            .views
            .get(&view)
            .cloned()
    }
    pub fn sync_views(&self, snapshot: &mut Sprite3dPickSnapshot) {
        let mut best: HashMap<RenderViewId, (u64, Arc<Sprite3dPickBatch>)> = HashMap::new();
        {
            let queue = self
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for frame in queue.targets.values().flatten().filter(|f| f.displayed) {
                for (&id, batch) in &frame.views {
                    match best.entry(id) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert((frame.sequence, batch.clone()));
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot)
                            if frame.sequence >= slot.get().0 =>
                        {
                            slot.insert((frame.sequence, batch.clone()));
                        }
                        std::collections::hash_map::Entry::Occupied(_) => {}
                    }
                }
            }
        }
        snapshot.views.clear();
        snapshot
            .views
            .extend(best.into_iter().map(|(id, (_, batch))| (id, batch)));
    }
}

/// GPU-free per-view snapshot of committed `Sprite3d` quads for 3D ray picking and editor selection.
///
/// Explicitly committed empty views remain present as empty slices so picking against a view
/// that excluded or culled all sprites does not silently fall back to the live fallback list.
/// Call [`Self::retire_view`] or [`Self::retain_views`] when a view target is retired.
#[derive(Clone, Debug, Default, Resource)]
pub struct Sprite3dPickSnapshot {
    views: HashMap<RenderViewId, Arc<Sprite3dPickBatch>>,
    fallback: Sprite3dPickBatch,
}

impl Sprite3dPickSnapshot {
    pub fn clear(&mut self) {
        self.views.clear();
        self.begin_simulation();
    }

    /// Publishes the exact committed quad set for `view`, preserving empty committed views.
    pub fn set_view_quads(&mut self, view: RenderViewId, quads: Vec<Sprite3dPickQuad>) {
        self.views.insert(
            view,
            Arc::new(Sprite3dPickBatch {
                quads,
                ..Default::default()
            }),
        );
    }

    /// Removes `view`'s committed snapshot when that view or render target is retired.
    pub fn retire_view(&mut self, view: RenderViewId) {
        self.views.remove(&view);
    }

    /// Retains only committed views for which `keep` returns `true`.
    pub fn retain_views(&mut self, mut keep: impl FnMut(RenderViewId) -> bool) {
        self.views.retain(|&id, _| keep(id));
    }

    #[must_use]
    pub fn has_committed_view(&self, view: RenderViewId) -> bool {
        self.views.contains_key(&view)
    }

    pub fn set_fallback_quads(&mut self, quads: Vec<Sprite3dPickQuad>) {
        self.fallback = Sprite3dPickBatch {
            quads,
            ..Default::default()
        };
    }
    pub fn begin_simulation(&mut self) -> &mut Sprite3dPickBatch {
        self.fallback.quads.clear();
        self.fallback.centers.clear();
        &mut self.fallback
    }
    pub fn batch(&self, view: Option<RenderViewId>) -> Option<&Sprite3dPickBatch> {
        match view {
            None => Some(&self.fallback),
            Some(id) => self.views.get(&id).map(Arc::as_ref),
        }
    }

    /// Passing `None` explicitly selects simulation. A missing or retired view is empty.
    #[must_use]
    pub fn quads_for_view(&self, view: Option<RenderViewId>) -> &[Sprite3dPickQuad] {
        self.batch(view).map_or(&[], Sprite3dPickBatch::quads)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fallback.quads.is_empty() && self.views.is_empty()
    }
}

#[cfg(test)]
#[path = "../tests/unit/sprite3d_pick.rs"]
mod tests;
