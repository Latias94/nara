use nara_asset::model::MeshTopology;
use nara_core::{Aabb3d, Affine3A, Mat4, Vec2, Vec3, Vec4, camera::rh::view::look_to_mat4};
use nara_render_core::{Extent2d, gpu::PooledTextureDescriptor};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{RenderFeature3dCascades, ShadowConfig3d};

use super::{
    instances::Draw,
    material::Alpha,
    pipeline::DEPTH_FORMAT,
    scene::{Camera, Scene, ViewData},
};

#[cfg(all(test, not(target_family = "wasm")))]
mod render_tests;

pub(super) const CASCADE_COUNT: usize = 3;
const NORMAL_OFFSET_TEXELS: f32 = 0.6;

pub(super) struct Cascades {
    pub(super) matrices: [Mat4; CASCADE_COUNT],
    splits: [f32; CASCADE_COUNT],
    texel_sizes: [f32; CASCADE_COUNT],
    inverse_depth_spans: [f32; CASCADE_COUNT],
    light: usize,
    overlap: f32,
}

impl Cascades {
    pub(super) fn new(
        scene: &Scene,
        camera: Camera,
        layers: RenderLayers,
        resolution: u32,
    ) -> Option<Self> {
        let lighting = scene.lighting(layers);
        let light = lighting.sun_shadow?;
        let config = scene.shadow_config;
        let [x, y, z, _] = lighting.data[light].direction_outer;
        let [_, normal_bias, softness, _] = lighting.data[light].shadow_filter;
        let margin = projection_margin(NORMAL_OFFSET_TEXELS * normal_bias, softness, resolution);
        let light_direction = Vec3::new(x, y, z);
        let up = if light_direction.y.abs() < 0.95 {
            Vec3::Y
        } else {
            Vec3::Z
        };
        let light_from_world = look_to_mat4(Vec3::ZERO, light_direction, up);
        let light_transform = Affine3A::from_mat4(light_from_world);
        let caster_bounds: Vec<_> = scene
            .instances
            .draws
            .iter()
            .filter_map(|draw| {
                (layers.intersects(draw.layers) && casts_shadow(scene, draw))
                    .then_some(draw.bounds)??
                    .transformed(light_transform)
            })
            .collect();

        let far_center_clip = camera.mapping.clip_to_world_matrix().w_axis;
        let far_center = far_center_clip.truncate() / far_center_clip.w;
        let finite_far = camera.distance(far_center);
        let last = if finite_far.is_finite() && finite_far > 0.0 {
            finite_far.min(config.shadow_distance)
        } else {
            config.shadow_distance
        };
        if last <= 0.0 {
            return None;
        }

        let near = camera.distance(camera.eye.truncate()).abs().max(0.01);
        let splits = std::array::from_fn(|i| {
            let fraction = (i + 1) as f32 / CASCADE_COUNT as f32;
            let linear = last * fraction;
            if camera.eye.w == 0.0 || i + 1 == CASCADE_COUNT {
                linear
            } else {
                let logarithmic = near * ((1.0 + last / near).powf(fraction) - 1.0);
                0.35 * linear + 0.65 * logarithmic
            }
        });
        let rays = [
            Vec2::NEG_ONE,
            Vec2::new(-1.0, 1.0),
            Vec2::new(1.0, -1.0),
            Vec2::ONE,
        ]
        .map(|corner| camera.mapping.ray(corner));
        let [Some(a), Some(b), Some(c), Some(d)] = rays else {
            return None;
        };
        let rays = [a, b, c, d];
        let mut matrices = [Mat4::IDENTITY; CASCADE_COUNT];
        let mut texel_sizes = [0.0; CASCADE_COUNT];
        let mut inverse_depth_spans = [0.0; CASCADE_COUNT];
        for (index, matrix) in matrices.iter_mut().enumerate() {
            let start = if index == 0 {
                0.0
            } else {
                let prior = if index == 1 { 0.0 } else { splits[index - 2] };
                splits[index - 1] * (1.0 - config.cascade_overlap) + prior * config.cascade_overlap
            };
            let end = splits[index];
            let mut corners = [Vec3::ZERO; 8];
            for (corner, ray) in rays.into_iter().enumerate() {
                let rate = ray.direction().dot(camera.depth_axis);
                if rate <= 0.0 {
                    return None;
                }
                let origin = camera.distance(ray.origin());
                corners[corner] = ray.point_at((start - origin) / rate);
                corners[corner + 4] = ray.point_at((end - origin) / rate);
            }
            let fit = fit_cascade(
                corners,
                light_from_world,
                &caster_bounds,
                resolution,
                margin,
            )?;
            *matrix = fit.matrix;
            texel_sizes[index] = fit.texel_size;
            inverse_depth_spans[index] = fit.inverse_depth_span;
        }
        Some(Self {
            matrices,
            splits,
            texel_sizes,
            inverse_depth_spans,
            light,
            overlap: config.cascade_overlap,
        })
    }

    pub(super) fn write_view(&self, data: &mut ViewData, camera: Camera) {
        data.shadow_matrices = self.matrices.map(|matrix| matrix.to_cols_array_2d());
        data.shadow_splits[..CASCADE_COUNT].copy_from_slice(&self.splits);
        data.shadow_splits[3] = self.overlap;
        data.shadow_texel_sizes[..CASCADE_COUNT].copy_from_slice(&self.texel_sizes);
        data.shadow_inverse_depth_spans[..CASCADE_COUNT].copy_from_slice(&self.inverse_depth_spans);
        data.shadow_depth_axis = camera
            .depth_axis
            .extend(-camera.near_center.dot(camera.depth_axis))
            .to_array();
        data.counts[2] = self.light as u32 + 1;
    }

    pub(super) fn to_feature_cascades<'a>(
        &self,
        shadow_map: &'a wgpu::TextureView,
        camera: Camera,
    ) -> RenderFeature3dCascades<'a> {
        RenderFeature3dCascades {
            shadow_map,
            matrices: self.matrices,
            splits: Vec4::new(self.splits[0], self.splits[1], self.splits[2], self.overlap),
            texel_sizes: self.texel_sizes,
            inverse_depth_spans: self.inverse_depth_spans,
            depth_axis: camera
                .depth_axis
                .extend(-camera.near_center.dot(camera.depth_axis)),
        }
    }
}

pub(super) fn casts_shadow(scene: &Scene, draw: &Draw) -> bool {
    !draw.no_shadow_caster
        && scene.instances.materials.get(draw.material).alpha != Alpha::Blend
        && draw.mesh.0.topology() == MeshTopology::TriangleList
}

pub(super) fn resolution(config: ShadowConfig3d, device: &wgpu::Device) -> u32 {
    config
        .cascade_resolution
        .min(device.limits().max_texture_dimension_2d)
}

pub(super) fn projection_margin(normal_offset: f32, filter_radius: f32, resolution: u32) -> f32 {
    // Leave room for the normal offset, bilinear footprint, and cascade texel snapping.
    (normal_offset + filter_radius + 1.0)
        .ceil()
        .max(3.0)
        .min(resolution as f32 * 0.25)
}

pub(super) fn descriptor(resolution: u32) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: wgpu::Extent3d {
            width: resolution,
            height: resolution,
            depth_or_array_layers: CASCADE_COUNT as u32,
        },
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..PooledTextureDescriptor::target(
            Extent2d {
                width: resolution,
                height: resolution,
            },
            DEPTH_FORMAT,
        )
    }
}

struct CascadeFit {
    matrix: Mat4,
    texel_size: f32,
    inverse_depth_span: f32,
}

fn fit_cascade(
    corners: [Vec3; 8],
    light_from_world: Mat4,
    caster_bounds: &[Aabb3d],
    resolution: u32,
    margin: f32,
) -> Option<CascadeFit> {
    let center: Vec3 = corners.iter().map(|&corner| corner * 0.125).sum();
    let radius = corners
        .iter()
        .map(|corner| corner.distance(center))
        .fold(0.0, f32::max);
    if !radius.is_finite() || radius <= 0.0 || resolution <= 6 {
        return None;
    }
    // Quantize the footprint and snap its center to shadow texels to reduce camera-motion shimmer.
    let radius = (radius * 16.0).ceil() / 16.0;
    let radius = radius / (1.0 - 2.0 * margin / resolution as f32);
    let texel = 2.0 * radius / resolution as f32;
    let center = light_from_world.transform_point3(center);
    let center_xy = (center.truncate() / texel).round() * texel;
    let min_xy = center_xy - Vec2::splat(radius);
    let max_xy = center_xy + Vec2::splat(radius);

    let light_depth = |point| light_from_world.transform_point3(point).z;
    let mut min_z = f32::INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    for point in corners {
        let depth = light_depth(point);
        min_z = min_z.min(depth);
        max_z = max_z.max(depth);
    }
    for bounds in caster_bounds {
        if bounds.max().truncate().cmpge(min_xy).all()
            && bounds.min().truncate().cmple(max_xy).all()
        {
            // Include casters outside the camera frustum when they are between the light and a receiver.
            max_z = max_z.max(bounds.max().z);
        }
    }
    let margin = (radius * 0.02).max(0.05);
    min_z -= margin;
    max_z += margin;
    let inverse_depth = (max_z - min_z).recip();
    let xy_scale = radius.recip();
    let clip_from_light = Mat4::from_cols(
        Vec4::new(xy_scale, 0.0, 0.0, 0.0),
        Vec4::new(0.0, xy_scale, 0.0, 0.0),
        Vec4::new(0.0, 0.0, inverse_depth, 0.0),
        Vec4::new(
            -center_xy.x * xy_scale,
            -center_xy.y * xy_scale,
            -min_z * inverse_depth,
            1.0,
        ),
    );
    let matrix = clip_from_light * light_from_world;
    Frustum::from_clip_matrix(matrix)?;
    Some(CascadeFit {
        matrix,
        texel_size: texel,
        inverse_depth_span: inverse_depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHADOW_RESOLUTION: u32 = 1024;

    #[test]
    fn cascade_keeps_the_comparison_margin_after_texel_snapping() {
        let texel = 8.0 / (SHADOW_RESOLUTION - 6) as f32;
        let center = Vec3::new(0.49, -0.49, 0.0) * texel;
        let corners = [
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
            Vec3::ZERO,
            Vec3::ZERO,
        ]
        .map(|axis| center + axis * 4.0);
        let fit = fit_cascade(corners, Mat4::IDENTITY, &[], SHADOW_RESOLUTION, 3.0).unwrap();
        let margin = corners
            .iter()
            .map(|&corner| {
                let ndc = fit.matrix.transform_point3(corner);
                (1.0 - ndc.x.abs().max(ndc.y.abs())) * SHADOW_RESOLUTION as f32 * 0.5
            })
            .fold(f32::INFINITY, f32::min);
        assert!((margin - 2.51).abs() < 1e-3, "{margin}");
    }

    #[test]
    fn cascade_depth_span_changes_without_widening_its_texels() {
        let corners = [
            [-2.0, -2.0, -4.0],
            [-2.0, 2.0, -4.0],
            [2.0, -2.0, -4.0],
            [2.0, 2.0, -4.0],
            [-2.0, -2.0, 0.0],
            [-2.0, 2.0, 0.0],
            [2.0, -2.0, 0.0],
            [2.0, 2.0, 0.0],
        ]
        .map(Vec3::from_array);
        let high_caster =
            Aabb3d::new(Vec3::new(-1.0, -1.0, 90.0), Vec3::new(1.0, 1.0, 100.0)).unwrap();
        let fit = fit_cascade(corners, Mat4::IDENTITY, &[], SHADOW_RESOLUTION, 3.0).unwrap();
        let extended = fit_cascade(
            corners,
            Mat4::IDENTITY,
            &[high_caster],
            SHADOW_RESOLUTION,
            3.0,
        )
        .unwrap();
        assert_eq!(fit.texel_size, extended.texel_size);
        assert!(extended.inverse_depth_span < fit.inverse_depth_span);

        for fit in [fit, extended] {
            let footprint = fit.matrix.transform_vector3(Vec3::X * fit.texel_size).x;
            assert!((footprint - 2.0 / SHADOW_RESOLUTION as f32).abs() < 1e-6);
            let projected_depth = fit.matrix.transform_vector3(Vec3::Z).z;
            assert!((projected_depth - fit.inverse_depth_span).abs() < 1e-6);
        }
    }
}
