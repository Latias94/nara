use std::{collections::HashMap, sync::Arc};

use nara_asset::image::{ImageAsset, ImageFormat};
use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Resource};
use nara_render_frame::RenderViewId;

use nara_render_data::RenderLayers;

/// GPU-free committed world-space quad for one rendered `Sprite3d` instance.
///
/// Local quad UV `(u, v)` in `[0, 1]^2` maps to:
/// `center + (2.0 * u - 1.0) * right_half + (1.0 - 2.0 * v) * up_half`.
///
/// Alpha-test picking reads uncompressed `Rgba8` pixel data directly and matches GPU atlas
/// half-texel clamping and optional pixel outlines. GPU-compressed formats (`BC*`, `ETC2`,
/// `ASTC`) do not perform CPU block decoding and fall back to quad-bounds intersection.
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
    /// Mirrors GPU `sharp_bilinear` sampling: `true` uses nearest texel centers, `false` uses
    /// bilinear alpha interpolation clamped inside `[uv_min, uv_max]`.
    pub sharp_bilinear: bool,
    /// Outline opacity (`<= 0.0` disables outline coverage in CPU picking).
    pub outline_alpha: f32,
    /// Outline sample offset in texture texels (`<= 0.0` disables outline coverage).
    pub outline_width_texels: f32,
    /// Deterministic tie-breaker for equal-depth overlapping sprites (larger wins in front).
    pub sort_key: f32,
    pub image: Option<Arc<ImageAsset>>,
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
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let a = self.right_half.dot(self.right_half);
        let b = self.right_half.dot(self.up_half);
        let c = self.up_half.dot(self.up_half);
        let gram_det = a * c - b * b;
        if !a.is_finite()
            || !b.is_finite()
            || !c.is_finite()
            || !gram_det.is_finite()
            || a <= 1e-12
            || c <= 1e-12
            || gram_det <= 1e-12 * a * c
        {
            return None;
        }
        let raw_normal = self.right_half.cross(self.up_half);
        let normal_len = raw_normal.length();
        if !normal_len.is_finite() || normal_len <= 1e-12 {
            return None;
        }
        let mut normal = raw_normal / normal_len;
        let denom = ray.direction().dot(normal);
        if denom.abs() <= 1e-6 {
            return None;
        }
        if !self.double_sided && denom > 0.0 {
            return None;
        }
        let distance = (self.center - ray.origin()).dot(normal) / denom;
        if !distance.is_finite() || distance < 0.0 || distance > max_distance {
            return None;
        }
        if denom > 0.0 {
            normal = -normal;
        }
        let point = ray.point_at(distance);
        let offset = point - self.center;
        let rhs_x = offset.dot(self.right_half);
        let rhs_y = offset.dot(self.up_half);
        let local_x = (c * rhs_x - b * rhs_y) / gram_det;
        let local_y = (a * rhs_y - b * rhs_x) / gram_det;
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
        if self.alpha_cutoff.is_finite()
            && self.alpha_cutoff > 0.0
            && let Some(image) = self.image.as_deref()
            && !self.sample_coverage_passes(image, uv)
        {
            return None;
        }
        Some(Sprite3dPickHit {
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
        })
    }

    fn sample_coverage_passes(&self, image: &ImageAsset, uv: Vec2) -> bool {
        if image.format() != ImageFormat::Rgba8 {
            return true;
        }
        let extent = image.extent();
        if extent.width == 0 || extent.height == 0 {
            return false;
        }
        let cutoff = self.alpha_cutoff;
        let clamped = clamp_uv_inside_region(uv, self.uv_min, self.uv_max, extent);
        let alpha = sample_rgba8_alpha(image, clamped, self.sharp_bilinear);
        if alpha >= cutoff {
            return true;
        }
        if self.outline_alpha.is_finite()
            && self.outline_alpha > 0.0
            && self.outline_width_texels.is_finite()
            && self.outline_width_texels > 0.0
        {
            let dx = self.outline_width_texels / extent.width as f32;
            let dy = self.outline_width_texels / extent.height as f32;
            for offset in [
                Vec2::new(dx, 0.0),
                Vec2::new(-dx, 0.0),
                Vec2::new(0.0, dy),
                Vec2::new(0.0, -dy),
            ] {
                let candidate = clamped + offset;
                if candidate.x < self.uv_min.x
                    || candidate.y < self.uv_min.y
                    || candidate.x >= self.uv_max.x
                    || candidate.y >= self.uv_max.y
                {
                    continue;
                }
                let sample_uv = clamp_uv_inside_region(candidate, self.uv_min, self.uv_max, extent);
                if sample_rgba8_alpha(image, sample_uv, false) >= cutoff {
                    return true;
                }
            }
        }
        false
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

fn rgba8_texel_alpha(image: &ImageAsset, x: u32, y: u32) -> f32 {
    let extent = image.extent();
    let cx = x.min(extent.width - 1);
    let cy = y.min(extent.height - 1);
    let index = (cy as usize * extent.width as usize + cx as usize) * 4 + 3;
    image
        .pixels()
        .get(index)
        .map_or(1.0, |&alpha_u8| f32::from(alpha_u8) / 255.0)
}

fn sample_rgba8_alpha(image: &ImageAsset, uv: Vec2, nearest: bool) -> f32 {
    let extent = image.extent();
    let u = uv.x.clamp(0.0, 1.0);
    let v = uv.y.clamp(0.0, 1.0);
    if nearest {
        let x = ((u * extent.width as f32).floor() as u32).min(extent.width - 1);
        let y = ((v * extent.height as f32).floor() as u32).min(extent.height - 1);
        return rgba8_texel_alpha(image, x, y);
    }
    let fx = (u * extent.width as f32 - 0.5).clamp(0.0, (extent.width - 1) as f32);
    let fy = (v * extent.height as f32 - 0.5).clamp(0.0, (extent.height - 1) as f32);
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(extent.width - 1);
    let y1 = (y0 + 1).min(extent.height - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let a00 = rgba8_texel_alpha(image, x0, y0);
    let a10 = rgba8_texel_alpha(image, x1, y0);
    let a01 = rgba8_texel_alpha(image, x0, y1);
    let a11 = rgba8_texel_alpha(image, x1, y1);
    let top = a00 + (a10 - a00) * tx;
    let bottom = a01 + (a11 - a01) * tx;
    top + (bottom - top) * ty
}

/// GPU-free per-view snapshot of committed `Sprite3d` quads for 3D ray picking and editor selection.
///
/// Explicitly committed empty views remain present as empty slices so picking against a view
/// that excluded or culled all sprites does not silently fall back to the live fallback list.
/// Call [`Self::retire_view`] or [`Self::retain_views`] when a view target is retired.
#[derive(Clone, Debug, Default, Resource)]
pub struct Sprite3dPickSnapshot {
    views: HashMap<RenderViewId, Vec<Sprite3dPickQuad>>,
    fallback: Vec<Sprite3dPickQuad>,
}

impl Sprite3dPickSnapshot {
    pub fn clear(&mut self) {
        self.views.clear();
        self.fallback.clear();
    }

    /// Publishes the exact committed quad set for `view`, preserving empty committed views.
    pub fn set_view_quads(&mut self, view: RenderViewId, quads: Vec<Sprite3dPickQuad>) {
        self.views.insert(view, quads);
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
        self.fallback = quads;
    }

    /// Returns the committed quad list for `view` when present (including an empty committed
    /// view), falling back to the simulation fallback quads only for uncommitted or viewless
    /// queries.
    #[must_use]
    pub fn quads_for_view(&self, view: Option<RenderViewId>) -> &[Sprite3dPickQuad] {
        if let Some(id) = view
            && let Some(quads) = self.views.get(&id)
        {
            return quads;
        }
        &self.fallback
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fallback.is_empty() && self.views.is_empty()
    }
}
