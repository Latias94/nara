use super::*;
use crate::{
    Sprite3d, Sprite3dDepthMapAxis, Sprite3dFilterMode, Sprite3dShadowPolicy, geometry::Pose,
};
use bytemuck::{Pod, Zeroable};
use layers::{ResolvedLayer, quantize_tint_bits};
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
    previous_depth: V,
    eye: V,
    forward: V,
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
            eye: view.eye.to_array(),
            forward: v(view.forward),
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
            u.previous_depth = if camera.eye.w == 0.0 {
                (view
                    .temporal
                    .prev_relative_world_to_clip
                    .inverse()
                    .transpose()
                    * view.temporal.prev_forward.extend(0.0))
                .to_array()
            } else {
                [0.0, 0.0, 0.0, 1.0]
            };
            u.normal_view = Mat4::from_mat3(camera.world_to_view_normal()).to_cols_array_2d();
        }
        if let Some(c) = view.shadow_cascades {
            u.matrices = c.matrices_relative_to(origin).map(|m| m.to_cols_array_2d());
            u.splits = c.splits.to_array();
            u.texel_sizes = Vec3::from_array(c.texel_sizes).extend(c.pcss[0]).to_array();
            u.inverse_depth_spans = Vec3::from_array(c.inverse_depth_spans)
                .extend(c.pcss[1])
                .to_array();
            u.depth_axis = c.depth_axis_relative_to(origin).to_array();
            u.filter = c.filter.extend(c.near_distance).to_array();
            u.caster = (-c.light_direction)
                .extend(if c.is_dominant { 2. } else { 1. })
                .to_array();
            u.caster_intensity = v(c.light_radiance.to_vec3());
        }
        if let Some(mask) = cloud {
            u.cloud_bounds = mask.uniform();
            u.cloud_light = v(-mask.light_direction);
        }
        u.rebase(origin);
        u
    }
    // Keep every lighting lookup in the same coordinates as the raster vertices.
    fn rebase(&mut self, origin: Vec3) {
        let origin = origin.as_dvec3();
        for i in 0..3 {
            self.eye[i] = (f64::from(self.eye[i]) - origin[i]) as f32;
            self.fog[4][i] = (f64::from(self.fog[4][i]) - origin[i]) as f32;
        }
        self.fog[1][0] = (f64::from(self.fog[1][0]) - origin.y) as f32;
        self.cloud_bounds[0] = (f64::from(self.cloud_bounds[0]) - origin.x) as f32;
        self.cloud_bounds[1] = (f64::from(self.cloud_bounds[1]) - origin.z) as f32;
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
    logical_size_flip: V,
    tint: V,
    outline: V,
    rim: V,
    surface: V,
    lighting: V,
    flags: V,
    silhouette: V,
    gap_width: V,
    depth_params: V,
    lighting_guard: V,
}

impl SpriteInstanceGpu {
    pub fn silhouette_enabled(&self) -> bool {
        self.silhouette[3] > 0. && self.gap_width[1] > 0.
    }
    fn checked(self) -> Option<Self> {
        bytemuck::cast_slice::<_, f32>(std::slice::from_ref(&self))
            .iter()
            .all(|v| v.is_finite())
            .then_some(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct LayerBatchEntry {
    albedo: [u8; 32],
    tint_bits: [u32; 4],
    normal: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum AlbedoSourceKey {
    Single {
        albedo: Option<[u8; 32]>,
        normal: Option<[u8; 32]>,
    },
    Layers(Vec<LayerBatchEntry>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct BatchKey {
    source: AlbedoSourceKey,
    depth_map: Option<[u8; 32]>,
}

pub(super) struct Item {
    pub origin_exempt: bool,
    pub quad: Sprite3dPickQuad,
    pub pose: Pose,
    pub sprite: Sprite3d,
    pub normal: Option<Arc<ImageAsset>>,
    pub depth_map: Option<Arc<ImageAsset>>,
    pub layers: Vec<ResolvedLayer>,
    pub transform: GlobalTransform,
    pub scale: Vec2,
    pub offset: Vec2,
    pub extent: Vec2,
}
impl Item {
    pub fn has_depth_map(&self) -> bool {
        self.sprite.depth_map.is_some() && self.depth_map.is_some()
    }
    pub fn silhouette_enabled(&self) -> bool {
        self.sprite
            .occluded_silhouette
            .is_some_and(|rim| rim.strength > 0. && rim.outline_width_texels > 0.)
    }
    pub fn key(&self) -> BatchKey {
        let source = if self.layers.is_empty() {
            AlbedoSourceKey::Single {
                albedo: self
                    .quad
                    .image
                    .as_ref()
                    .map(|i| i.content_hash().as_bytes()),
                normal: self.normal.as_ref().map(|i| i.content_hash().as_bytes()),
            }
        } else {
            AlbedoSourceKey::Layers(
                self.layers
                    .iter()
                    .map(|l| LayerBatchEntry {
                        albedo: l.image.content_hash().as_bytes(),
                        tint_bits: quantize_tint_bits(l.tint),
                        normal: l.normal.as_ref().map(|n| n.content_hash().as_bytes()),
                    })
                    .collect(),
            )
        };
        BatchKey {
            source,
            depth_map: self
                .has_depth_map()
                .then(|| self.depth_map.as_ref().map(|d| d.content_hash().as_bytes()))
                .flatten(),
        }
    }
    pub fn pose(&self) -> Pose {
        self.pose
    }
    pub fn shadow_bounds(&self) -> Option<Aabb3d> {
        // A rejected proxy must not expand the cascade fit for valid casters.
        let center = self.transform.translation();
        let size = match self.sprite.shadow_policy {
            Sprite3dShadowPolicy::None => return None,
            Sprite3dShadowPolicy::ShadowProxy { size, y_offset } => {
                self.shadow(center, Vec3::Z.extend(0.))?
                    .checked_center(center)?;
                size.as_dvec2().abs() + Vec2::Y.as_dvec2() * f64::from(y_offset).abs()
            }
            Sprite3dShadowPolicy::FollowTransform | Sprite3dShadowPolicy::FaceLight => {
                self.shadow(center, Vec3::Z.extend(0.))?
                    .checked_center(center)?;
                self.offset.as_dvec2().abs() + self.extent.as_dvec2().abs() * 0.5
            }
        };
        let radius = self.scale.as_dvec2().abs().dot(size) as f32;
        Aabb3d::from_center_half_extents(center, Vec3::splat(radius))
    }
    fn shadow(&self, origin: Vec3, light: nara_core::Vec4) -> Option<Pose> {
        if !light.is_finite() {
            return None;
        }
        let anchor = self.transform.translation();
        let toward = light.truncate().as_dvec3()
            - (anchor.as_dvec3() - origin.as_dvec3()) * f64::from(light.w);
        let scale = self.scale;
        let right = Vec3::Y
            .as_dvec3()
            .cross(toward)
            .try_normalize()
            .map_or(Vec3::X, |dir| dir.as_vec3())
            * scale.x.abs();
        let up = Vec3::Y * scale.y.abs();
        let offset = self.offset.as_dvec2().to_array();
        let (axes, offset, extent) = match self.sprite.shadow_policy {
            Sprite3dShadowPolicy::None => return None,
            Sprite3dShadowPolicy::FollowTransform => (
                [
                    self.transform.right() * scale.x,
                    self.transform.up() * scale.y,
                ],
                offset,
                self.extent,
            ),
            Sprite3dShadowPolicy::FaceLight => ([right, up], offset, self.extent),
            Sprite3dShadowPolicy::ShadowProxy { size, y_offset } => (
                [right, up],
                [0., f64::from(y_offset) + f64::from(size.y) * 0.5],
                size,
            ),
        };
        Some(Pose::from_axes(anchor, axes, offset, extent))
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
            Some(l) => self.shadow(origin, l)?,
            None => self.pose(),
        };
        let center = p.checked_center(origin)?;
        let motion = previous.and_then(|old| Some((old, old.checked_center(Vec3::ZERO)?)));
        let (old, old_center) = motion.unwrap_or((p, center));
        let logical = self
            .layers
            .first()
            .map(|l| l.image.as_ref())
            .or(q.image.as_deref())
            .map_or(Vec2::ONE, |image| {
                let size = image.extent();
                Vec2::new(size.width as f32, size.height as f32)
            });
        let has_normal = if self.layers.is_empty() {
            self.normal.is_some()
        } else {
            self.layers.iter().any(|l| l.normal.is_some())
        };
        let filter_flag = match s.filter_mode {
            Sprite3dFilterMode::Linear => 0.,
            Sprite3dFilterMode::SharpBilinear => 1.,
            Sprite3dFilterMode::Nearest => 2.,
        };
        let (near_offset, far_offset, axis) = match s.depth_map.as_ref() {
            Some(dm) if self.depth_map.is_some() => (
                dm.near_offset,
                dm.far_offset,
                match dm.axis {
                    Sprite3dDepthMapAxis::PlaneNormal => 0.,
                    Sprite3dDepthMapAxis::ViewRay => 1.,
                },
            ),
            _ => (0., 0., 0.),
        };
        SpriteInstanceGpu {
            anchor: v((p.anchor.as_dvec3() - origin.as_dvec3()).as_vec3()),
            center: v(center),
            right: v(p.right),
            up: v(p.up),
            old_center: v(old_center),
            old_right: v(old.right),
            old_up: v(old.up),
            region: [q.uv_min.x, q.uv_min.y, q.uv_max.x, q.uv_max.y],
            logical_size_flip: [
                logical.x,
                logical.y,
                1. - 2. * flag(q.flip_x),
                1. - 2. * flag(q.flip_y),
            ],
            silhouette: s.occluded_silhouette.map_or([0.; 4], |rim| {
                rim.color.to_vec3().extend(rim.strength).to_array()
            }),
            gap_width: s.occluded_silhouette.map_or([0.; 4], |rim| {
                // Pad the companion quad by 1.5 outline widths per side. Keep the
                // vertex stage independent of texture bindings, including on WebGPU.
                let pixels = logical * (q.uv_max - q.uv_min);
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
                flag(has_normal),
            ],
            flags: [
                filter_flag,
                flag(s.double_sided),
                flag(motion.is_some()),
                flag(matches!(
                    s.shadow_policy,
                    Sprite3dShadowPolicy::FaceLight | Sprite3dShadowPolicy::ShadowProxy { .. }
                )),
            ],
            depth_params: [near_offset, far_offset, axis, s.bloom_contribution],
            lighting_guard: [
                s.directional_shadow_strength,
                s.min_diffuse_luminance,
                s.max_diffuse_multiplier,
                flag(s.cast_local_shadows),
            ],
        }
        .checked()
    }
}

#[derive(Default)]
pub(super) struct History {
    transaction: Option<nara_render_core::gpu::HistoryTransactionId>,
    committed: HashMap<Entity, (Pose, bool)>,
    pending: HashMap<Entity, (Pose, bool)>,
    origin: [f64; 3],
    next_origin: [f64; 3],
}
impl History {
    pub fn prepare_version(
        &mut self,
        versions: &mut nara_render_3d::ProducerHistory3d<Self>,
        handle: nara_render_core::gpu::HistoryTransactionHandle,
    ) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
        if self.transaction == Some(handle.id()) {
            return Ok(());
        }
        self.committed.clear();
        if let Some(previous) = versions.previous(handle) {
            self.origin = previous.origin;
            self.committed.clone_from(&previous.committed);
        }
        versions.stage(
            handle,
            Self {
                committed: self.pending.clone(),
                origin: self.next_origin,
                ..Default::default()
            },
        )?;
        self.transaction = Some(handle.id());
        Ok(())
    }
    pub fn stage(&mut self, origin: [f64; 3], poses: impl Iterator<Item = (Entity, (Pose, bool))>) {
        self.pending.clear();
        self.pending.extend(poses);
        self.next_origin = origin;
    }
    pub fn finish(&mut self, success: bool) {
        if self.transaction.take().is_some() {
            self.committed.clear();
        } else if success {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_z_previous_clip_measures_depth_from_the_near_plane() {
        // Reverse the projection endpoints so near maps to clip z = w.
        let projection =
            nara_core::camera::rh::proj::directx::orthographic(-2., 2., -2., 2., 24., -2.);
        let mut uniform = Uniform::zeroed();
        uniform.previous = projection.to_cols_array_2d();
        let clip = Mat4::from_cols_array_2d(&uniform.previous);
        let depth = |z| {
            let p = clip * Vec3::new(0., 0., z).extend(1.);
            p.w - p.z
        };
        assert!(depth(1.) > 0.);
        assert!(depth(2.).abs() < 1e-6);
        assert!(depth(3.) < 0.);
    }

    #[test]
    fn lighting_uses_relative_eye_height_cloud_and_cascade_coordinates() {
        let large = 1048576.;
        let origin = Vec3::splat(large);
        let mut u = Uniform::zeroed();
        u.eye = [large, large, large, 1.];
        u.fog[4] = [large, large, large, 2.];
        u.fog[1][0] = large;
        u.cloud_bounds = [large, large, 0.25, 1.];
        // Cascade depth_axis is already computed origin-relative via
        // RenderFeature3dCascades::depth_axis_relative_to(origin) in Uniform::new.
        u.depth_axis = [0., 0., -1., -0.1];
        u.rebase(origin);
        assert_eq!(u.eye, [0., 0., 0., 1.]);
        assert_eq!(u.fog[4], [0., 0., 0., 2.]);
        assert_eq!(u.fog[1][0], 0.);
        assert_eq!(u.cloud_bounds, [0., 0., 0.25, 1.]);
        assert_eq!(u.depth_axis, [0., 0., -1., -0.1]);

        // P2-13: origin-relative cascade projection preserves sub-texel offsets at 2^20.
        let scale = 1. / 16.;
        let sub_texel = -2. / 1024.;
        let relative = Mat4::from_translation(Vec3::new(sub_texel, 0., 0.))
            * Mat4::from_scale(Vec3::splat(scale));
        let proj = nara_render_3d::ShadowProjection { origin, relative };
        assert_eq!(proj.relative_to(origin).w_axis.x, sub_texel);
    }

    #[test]
    fn degenerate_follow_transform_shadow_is_excluded_from_bounds() {
        let mut sprite = crate::tests::sprite();
        sprite.shadow_policy = Sprite3dShadowPolicy::FollowTransform;
        // Parent Y scale = 0 with child Z rotation 45° produces collinear right/up axes.
        let transform = GlobalTransform::from_affine(
            nara_core::Affine3A::from_scale(Vec3::new(1., 0., 1.))
                * nara_core::Affine3A::from_rotation_z(std::f32::consts::FRAC_PI_4),
        );
        let card = sprite.resolve(&transform, Vec2::ONE, Vec3::Z, None, None);
        let quad = card
            .pick_quad(
                Entity::from_bits(1),
                &sprite,
                nara_render_data::RenderLayers::DEFAULT,
                None,
            )
            .unwrap();
        let item = Item {
            origin_exempt: false,
            pose: card.pose,
            quad,
            normal: None,
            depth_map: None,
            layers: Vec::new(),
            sprite,
            transform,
            scale: Vec2::ONE,
            offset: card.offset,
            extent: card.extent,
        };
        assert!(
            item.instance(Vec3::ZERO, None, Some(Vec3::Z.extend(0.)))
                .is_none()
        );
        assert!(item.shadow_bounds().is_none());
    }

    #[test]
    fn outline_and_silhouette_use_logical_texels_at_both_resident_levels() {
        use nara_asset::image::{
            ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
            ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
        };
        struct NoStreaming;
        impl ImageMipProvider for NoStreaming {
            fn load_mip(&self, _: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                panic!("picking must use the resident tail")
            }
        }
        let extent = ImageExtent::new(256, 256);
        let count = extent.mip_level_count();
        let format = ImageFormat::Rgba8;
        let space = ImageColorSpace::Linear;
        let flags = ImageFlags::empty();
        for base in [0, 2] {
            let mut tail = Vec::new();
            for level in base..count {
                let mip = extent.mip_extent(level).unwrap();
                for _ in 0..mip.height {
                    for x in 0..mip.width {
                        tail.extend_from_slice(&[
                            255,
                            255,
                            255,
                            if x < mip.width / 2 { 255 } else { 0 },
                        ]);
                    }
                }
            }
            let hash = ImageContentHash::for_streamable(
                extent, format, space, flags, count, [1; 32], b"outline",
            );
            let image = ImageAsset::from_streamable(
                StreamableImageDescriptor::new(
                    extent,
                    format,
                    space,
                    flags,
                    count,
                    base,
                    hash,
                    tail,
                    Arc::new(NoStreaming),
                )
                .unwrap(),
            );
            let sprite = Sprite3d::new(Arc::new(image))
                .with_pivot(Vec2::ZERO)
                .with_outline(Color::WHITE, 4.)
                .with_occluded_silhouette(crate::Sprite3dOccludedSilhouette {
                    outline_width_texels: 2.,
                    ..Default::default()
                });
            let item = super::super::tests::extracted_items([sprite])
                .pop()
                .unwrap();
            let packed = item.instance(Vec3::ZERO, None, None).unwrap();
            assert_eq!(packed.surface[1] / packed.logical_size_flip[0], 4. / 256.);
            assert_eq!(packed.gap_width[1] / packed.logical_size_flip[1], 2. / 256.);
            assert_eq!(&packed.gap_width[2..], &[6. / 256., 6. / 256.]);
            for (pixels, hit) in [(3., true), (5., false)] {
                let ray =
                    nara_core::Ray3d::new(Vec3::new(pixels / 256., 0., 1.), Vec3::NEG_Z).unwrap();
                assert_eq!(
                    item.quad.intersect_ray(ray, 2.).is_some(),
                    hit,
                    "mip {base}, offset {pixels}"
                );
            }
        }
    }
}
