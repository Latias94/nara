use crate::texture::sample;
use nara_asset::{
    image::{ImageAsset, SamplerDescriptor},
    model::{AlphaMode, TextureUvSet, UvTransform2d},
};
use nara_core::{Vec2, Vec3, Vec4};
use nara_render_data::RenderLayers;
use std::sync::Arc;

use super::bvh::{Bounds, Ray};

#[derive(Clone)]
pub(crate) struct Triangle {
    pub(crate) positions: [Vec3; 3],
    pub(crate) normals: [Vec3; 3],
    pub(crate) normal: Vec3,
    pub(crate) albedo: Vec3,
    pub(crate) emissive: Vec3,
    pub(crate) alpha_mode: AlphaMode,
    pub(crate) double_sided: bool,
    pub(crate) layers: RenderLayers,
    pub(crate) casts_shadows: bool,
    pub(crate) receives_shadows: bool,
    pub(crate) use_vertex_colors: bool,
    pub(crate) colors: [Vec3; 3],
    pub(crate) color_alpha: [f32; 3],
    pub(crate) base_alpha: f32,
    pub(crate) uv0: Option<[Vec2; 3]>,
    pub(crate) uv1: Option<[Vec2; 3]>,
    pub(crate) base_texture: Option<TextureSample>,
    pub(crate) emissive_texture: Option<TextureSample>,
}

#[derive(Clone)]
pub(crate) struct TextureSample {
    pub(crate) image: Arc<ImageAsset>,
    pub(crate) sampler: SamplerDescriptor,
    pub(crate) uv_set: TextureUvSet,
    pub(crate) transform: UvTransform2d,
}

impl Triangle {
    pub(crate) fn interpolate(values: [Vec3; 3], bary: Vec2) -> Vec3 {
        values[0] * (1.0 - bary.x - bary.y) + values[1] * bary.x + values[2] * bary.y
    }

    pub(crate) fn normal_at(&self, bary: Vec2) -> Vec3 {
        Self::interpolate(self.normals, bary)
            .try_normalize()
            .unwrap_or(self.normal)
    }

    pub(super) fn hit(&self, ray: Ray) -> Option<(f32, Vec2, bool)> {
        let [a, b, c] = self.positions;
        let ab = b - a;
        let ac = c - a;
        let cross = ray.direction.cross(ac);
        let det = ab.dot(cross);
        if det == 0.0 || (det < 0.0 && !self.double_sided) {
            return None;
        }
        let offset = ray.origin - a;
        let u = offset.dot(cross) / det;
        let cross = offset.cross(ab);
        let v = ray.direction.dot(cross) / det;
        let distance = ac.dot(cross) / det;
        (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && distance > 0.0 && distance < ray.limit)
            .then_some((distance, Vec2::new(u, v), det > 0.0))
    }

    fn uv_at(&self, set: TextureUvSet, bary: Vec2) -> Option<Vec2> {
        let values = match set {
            TextureUvSet::Uv0 => self.uv0,
            TextureUvSet::Uv1 => self.uv1,
        }?;
        Some(Self::interpolate_uv(values, bary))
    }

    fn texture_at(&self, texture: &TextureSample, bary: Vec2) -> Vec4 {
        self.uv_at(texture.uv_set, bary)
            .map(|uv| sample(&texture.image, texture.transform.apply(uv), texture.sampler))
            .unwrap_or(Vec4::ONE)
    }

    fn opacity_at(&self, bary: Vec2) -> f32 {
        let vertex_alpha = if self.use_vertex_colors {
            Self::interpolate_scalar(self.color_alpha, bary)
        } else {
            1.0
        };
        let texture_alpha = self
            .base_texture
            .as_ref()
            .map_or(1.0, |texture| self.texture_at(texture, bary).w);
        self.base_alpha * vertex_alpha * texture_alpha
    }

    pub(super) fn ray_is_blocked(&self, bary: Vec2) -> bool {
        match self.alpha_mode {
            AlphaMode::Blend(_) => false,
            AlphaMode::Mask { cutoff } => self.opacity_at(bary) >= cutoff,
            AlphaMode::Opaque => true,
        }
    }

    pub(super) fn albedo_at(&self, bary: Vec2) -> Vec3 {
        let vertex = if self.use_vertex_colors {
            Self::interpolate(self.colors, bary)
        } else {
            Vec3::ONE
        };
        let texture = self.base_texture.as_ref().map_or(Vec3::ONE, |texture| {
            self.texture_at(texture, bary).truncate()
        });
        self.albedo * vertex * texture
    }

    pub(super) fn emission_at(&self, bary: Vec2) -> Vec3 {
        self.emissive_texture
            .as_ref()
            .map_or(self.emissive, |texture| {
                self.emissive * self.texture_at(texture, bary).truncate()
            })
    }

    fn interpolate_uv(values: [Vec2; 3], bary: Vec2) -> Vec2 {
        values[0] * (1.0 - bary.x - bary.y) + values[1] * bary.x + values[2] * bary.y
    }

    fn interpolate_scalar(values: [f32; 3], bary: Vec2) -> f32 {
        values[0] * (1.0 - bary.x - bary.y) + values[1] * bary.x + values[2] * bary.y
    }

    pub(super) fn bounds(&self) -> Bounds {
        let [a, b, c] = self.positions;
        Bounds {
            min: a.min(b).min(c),
            max: a.max(b).max(c),
        }
    }
}
