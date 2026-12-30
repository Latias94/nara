use super::*;
use crate::{Sprite3d, Sprite3dShadowPolicy, geometry::Pose};
use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Mat4, Vec2};
use nara_render_data_3d::Sprite3dPickQuad;
use nara_scene::spatial::GlobalTransform;

type V = [f32; 4];
type Matrix = [V; 4];
#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Uniform {
    raster: Matrix,
    current: Matrix,
    previous: Matrix,
    normal_view: Matrix,
    origin: V,
    eye: V,
    forward: V,
    prev_depth_axis: V,
    sun: V,
    intensity: V,
    ambient: V,
    horizon: V,
    zenith: V,
    fog: [V; 5],
    matrices: [Matrix; 3],
    splits: V,
    texel_sizes: V,
    inverse_depth_spans: V,
    depth_axis: V,
    filter: V,
    caster: V,
    caster_intensity: V,
    cloud_bounds: V,
    cloud_light: V,
}
impl Uniform {
    pub fn new(
        view: &RenderFeature3dView<'_>,
        shadow: Option<Mat4>,
        cloud: Option<ProjectedLightMask>,
    ) -> Self {
        let origin = view.raster_origin();
        let light = view.lighting;
        let mut u = Self {
            raster: shadow
                .unwrap_or(view.raster_relative_world_to_clip)
                .to_cols_array_2d(),
            previous: view.temporal.prev_relative_world_to_clip.to_cols_array_2d(),
            origin: v(origin),
            eye: view.eye.to_array(),
            forward: v(view.forward),
            prev_depth_axis: v(view.temporal.prev_forward),
            sun: v(-light.sun_direction),
            intensity: v(light.sun_radiance.to_vec3()),
            ambient: v(light.ambient_color.to_vec3()),
            horizon: v(light.sky_horizon.to_vec3()),
            zenith: v(light.sky_zenith.to_vec3()),
            fog: view.fog_uniform,
            ..Self::zeroed()
        };
        if let Some(camera) = view.view.mapping_3d().and_then(CameraGeometry3d::new) {
            u.current = camera.relative_clip(origin).to_cols_array_2d();
            u.normal_view = Mat4::from_mat3(camera.world_to_view_normal()).to_cols_array_2d();
        }
        if let Some(c) = view.shadow_cascades {
            u.matrices = c.matrices.map(|m| m.to_cols_array_2d());
            u.splits = c.splits.to_array();
            u.texel_sizes = Vec3::from_array(c.texel_sizes).extend(c.pcss[0]).to_array();
            u.inverse_depth_spans = Vec3::from_array(c.inverse_depth_spans)
                .extend(c.pcss[1])
                .to_array();
            u.depth_axis = c.depth_axis.to_array();
            u.filter = v(c.filter);
            u.caster = (-c.light_direction)
                .extend(if c.is_dominant { 2. } else { 1. })
                .to_array();
            u.caster_intensity = v(c.light_radiance.to_vec3());
        }
        if let Some(mask) = cloud {
            u.cloud_bounds = mask.uniform();
            u.cloud_light = v(-mask.light_direction);
        }
        u
    }
}
fn v(p: Vec3) -> V {
    p.extend(0.).to_array()
}
fn color(c: Color) -> V {
    [c.r, c.g, c.b, c.a]
}
fn flag(b: bool) -> f32 {
    if b { 1. } else { 0. }
}
#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SpriteInstanceGpu {
    anchor: V,
    center: V,
    right: V,
    up: V,
    old_center: V,
    old_right: V,
    old_up: V,
    region: V,
    trim_flip: V,
    tint: V,
    outline: V,
    rim: V,
    surface: V,
    lighting: V,
    flags: V,
    silhouette: V,
    gap_width: V,
}

pub(super) struct Item {
    pub origin_exempt: bool,
    pub quad: Sprite3dPickQuad,
    pub pose: Pose,
    pub sprite: Sprite3d,
    pub normal: Option<Arc<ImageAsset>>,
    pub transform: GlobalTransform,
    pub scale: Vec2,
    pub offset: Vec2,
    pub extent: Vec2,
}
impl Item {
    pub fn silhouette_enabled(&self) -> bool {
        self.sprite
            .occluded_silhouette
            .is_some_and(|rim| rim.strength > 0. && rim.outline_width_texels > 0.)
    }
    pub fn key(&self) -> [Option<[u8; 32]>; 2] {
        [&self.quad.image, &self.normal].map(|i| i.as_ref().map(|i| i.content_hash().as_bytes()))
    }
    pub fn pose(&self) -> Pose {
        self.pose
    }
    pub fn radius(&self) -> f32 {
        let scale = self.scale.abs();
        let size = match self.sprite.shadow_policy {
            Sprite3dShadowPolicy::ShadowProxy { size, y_offset } => {
                size.abs() + Vec2::Y * y_offset.abs()
            }
            _ => self.offset.abs() + self.extent.abs() * 0.5,
        };
        (scale * size).element_sum()
    }
    fn shadow(&self, toward: Vec3) -> Option<Pose> {
        let scale = self.scale;
        let right = Vec3::Y.cross(toward).try_normalize().unwrap_or(Vec3::X) * scale.x.abs();
        let up = Vec3::Y * scale.y.abs();
        let (x, y, offset, extent) = match self.sprite.shadow_policy {
            Sprite3dShadowPolicy::None => return None,
            Sprite3dShadowPolicy::FollowTransform => (
                self.transform.right() * scale.x,
                self.transform.up() * scale.y,
                self.offset,
                self.extent,
            ),
            Sprite3dShadowPolicy::FaceLight => (right, up, self.offset, self.extent),
            Sprite3dShadowPolicy::ShadowProxy { size, y_offset } => {
                (right, up, Vec2::Y * (y_offset + size.y * 0.5), size)
            }
        };
        Some(Pose {
            anchor: self.transform.translation(),
            local_center_offset: x * offset.x + y * offset.y,
            right: x * (extent.x * 0.5),
            up: y * (extent.y * 0.5),
        })
    }
    pub fn instance(
        &self,
        origin: Vec3,
        previous: Option<Pose>,
        light: Option<nara_core::Vec4>,
    ) -> Option<SpriteInstanceGpu> {
        let s = &self.sprite;
        let q = &self.quad;
        let p = match light {
            Some(l) => self.shadow(l.truncate() - (self.transform.translation() - origin) * l.w)?,
            None => self.pose(),
        };
        let old = previous.unwrap_or(p);
        Some(SpriteInstanceGpu {
            anchor: v(self.transform.translation() - origin),
            center: v(p.relative_center(origin)),
            right: v(p.right),
            up: v(p.up),
            old_center: v(old.relative_center(if previous.is_some() {
                Vec3::ZERO
            } else {
                origin
            })),
            old_right: v(old.right),
            old_up: v(old.up),
            region: [q.uv_min.x, q.uv_min.y, q.uv_max.x, q.uv_max.y],
            trim_flip: [
                self.offset.x,
                self.offset.y,
                1. - 2. * flag(q.flip_x),
                1. - 2. * flag(q.flip_y),
            ],
            silhouette: s.occluded_silhouette.map_or([0.; 4], |rim| {
                rim.color.to_vec3().extend(rim.strength).to_array()
            }),
            gap_width: s.occluded_silhouette.map_or([0.; 4], |rim| {
                // Pad the companion quad by 1.5 outline widths per side. Keep the
                // vertex stage independent of texture bindings, including on WebGPU.
                let pixels = q.image.as_ref().map_or(Vec2::ONE, |image| {
                    let size = image.extent();
                    Vec2::new(size.width as f32, size.height as f32) * (q.uv_max - q.uv_min)
                });
                let padding =
                    (rim.outline_width_texels / pixels.max(Vec2::ONE)).min(Vec2::ONE) * 3.;
                [
                    rim.min_depth_gap,
                    rim.outline_width_texels,
                    padding.x,
                    padding.y,
                ]
            }),
            tint: color(s.tint),
            outline: color(s.outline_color),
            rim: s.rim_color.to_vec3().extend(s.rim_strength).to_array(),
            surface: [
                q.alpha_cutoff,
                s.outline_width_texels,
                s.flash_white,
                s.reactive_strength,
            ],
            lighting: [
                s.normal_bend,
                s.wrap_diffuse,
                flag(s.receive_shadows),
                flag(self.normal.is_some()),
            ],
            flags: [
                flag(s.sharp_bilinear),
                flag(s.double_sided),
                flag(previous.is_some()),
                flag(matches!(
                    s.shadow_policy,
                    Sprite3dShadowPolicy::FaceLight | Sprite3dShadowPolicy::ShadowProxy { .. }
                )),
            ],
        })
    }
}

#[derive(Default)]
pub(super) struct History {
    committed: HashMap<Entity, (Pose, bool)>,
    pending: HashMap<Entity, (Pose, bool)>,
    origin: [f64; 3],
    next_origin: [f64; 3],
}
impl History {
    pub fn stage(&mut self, origin: [f64; 3], poses: impl Iterator<Item = (Entity, (Pose, bool))>) {
        self.pending.clear();
        self.pending.extend(poses);
        self.next_origin = origin;
    }
    pub fn finish(&mut self, success: bool) {
        if success {
            std::mem::swap(&mut self.pending, &mut self.committed);
            self.origin = self.next_origin;
        }
        self.pending.clear();
    }
    // The renderer accounts for camera_origin_exempt in prev_origin. Only the
    // entity's own spatial domain determines whether its old center moves.
    pub fn previous(&self, entity: Entity, prev_origin: Vec3, reset: bool) -> Option<Pose> {
        if reset {
            return None;
        }
        let (mut p, exempt) = *self.committed.get(&entity)?;
        if self.pending.get(&entity)?.1 != exempt {
            return None;
        }
        p.anchor = Vec3::from_array(std::array::from_fn(|i| {
            (f64::from(p.anchor[i])
                + if exempt {
                    0.
                } else {
                    self.origin[i] - self.next_origin[i]
                }
                - f64::from(prev_origin[i])
                + f64::from(p.local_center_offset[i])) as f32
        }));
        p.local_center_offset = Vec3::ZERO;
        Some(p)
    }
}
