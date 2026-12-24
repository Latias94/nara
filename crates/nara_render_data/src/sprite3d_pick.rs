use std::{collections::HashMap, sync::Arc};

use nara_asset::image::{ImageAsset, ImageFormat};
use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Resource};
use nara_render_frame::RenderViewId;

use crate::RenderLayers;

/// GPU-free committed world-space quad for one rendered `Sprite3d` instance.
///
/// Local quad UV `(u, v)` in `[0, 1]^2` maps to:
/// `center + (2.0 * u - 1.0) * right_half + (1.0 - 2.0 * v) * up_half`.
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
}

impl Sprite3dPickQuad {
    /// Intersects `ray` against this sprite quad, honoring alpha-test cutout when `image` is
    /// present and `alpha_cutoff > 0.0`.
    #[must_use]
    pub fn intersect_ray(&self, ray: Ray3d, max_distance: f32) -> Option<Sprite3dPickHit> {
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let right_len_sq = self.right_half.length_squared();
        let up_len_sq = self.up_half.length_squared();
        if !right_len_sq.is_finite()
            || !up_len_sq.is_finite()
            || right_len_sq <= 1e-12
            || up_len_sq <= 1e-12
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
        let local_x = offset.dot(self.right_half) / right_len_sq;
        let local_y = offset.dot(self.up_half) / up_len_sq;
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
        if self.alpha_cutoff > 0.0
            && let Some(image) = self.image.as_deref()
            && !sample_alpha_passes(image, uv, self.alpha_cutoff)
        {
            return None;
        }
        Some(Sprite3dPickHit {
            entity: self.entity,
            distance,
            point,
            normal,
            uv,
        })
    }
}

fn sample_alpha_passes(image: &ImageAsset, uv: Vec2, cutoff: f32) -> bool {
    if image.format() != ImageFormat::Rgba8 {
        return true;
    }
    let extent = image.extent();
    if extent.width == 0 || extent.height == 0 {
        return false;
    }
    let u = uv.x.clamp(0.0, 1.0);
    let v = uv.y.clamp(0.0, 1.0);
    let x = ((u * extent.width as f32).floor() as u32).min(extent.width - 1);
    let y = ((v * extent.height as f32).floor() as u32).min(extent.height - 1);
    let index = (y as usize * extent.width as usize + x as usize) * 4 + 3;
    let Some(&alpha_u8) = image.pixels().get(index) else {
        return true;
    };
    (f32::from(alpha_u8) / 255.0) >= cutoff
}

/// GPU-free per-view snapshot of committed `Sprite3d` quads for 3D ray picking and editor selection.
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

    pub fn set_view_quads(&mut self, view: RenderViewId, quads: Vec<Sprite3dPickQuad>) {
        if quads.is_empty() {
            self.views.remove(&view);
        } else {
            self.views.insert(view, quads);
        }
    }

    pub fn set_fallback_quads(&mut self, quads: Vec<Sprite3dPickQuad>) {
        self.fallback = quads;
    }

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
