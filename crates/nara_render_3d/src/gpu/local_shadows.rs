use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3, Vec4, camera::rh::view::look_to_mat4};
use nara_render_core::{
    Extent2d, ViewportRect,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_scene::spatial::Frustum;

use super::{pipeline::DEPTH_FORMAT, scene::Scene, shadows};

const TILE_SIDE: u32 = 512;
const MAX_TILES_PER_AXIS: u32 = 8;
pub(super) const MAX_TILES: u32 = MAX_TILES_PER_AXIS * MAX_TILES_PER_AXIS;
const NEAR_FRACTION: f32 = 0.001;
// Reserve three texels per edge for the receiver offset and comparison footprint.
const PROJECTION_SCALE: f32 = 1.0 - 6.0 / TILE_SIDE as f32;

// Keep the face order in sync with point_shadow_face in pbr/shadows.wesl.
const POINT_DIRECTIONS: [Vec3; 6] = [
    Vec3::X,
    Vec3::NEG_X,
    Vec3::Y,
    Vec3::NEG_Y,
    Vec3::Z,
    Vec3::NEG_Z,
];
pub(super) const POINT_FACE_COUNT: u32 = POINT_DIRECTIONS.len() as u32;

#[derive(Clone, Copy)]
pub(super) struct AtlasLayout {
    extent: Extent2d,
}

impl AtlasLayout {
    pub(super) fn for_scene(
        scene: &Scene,
        device: &wgpu::Device,
    ) -> Result<Option<Self>, WgpuRenderError> {
        if scene.local_shadow_tile_count == 0
            || !scene
                .instances
                .draws
                .iter()
                .any(|draw| shadows::casts_shadow(scene, draw))
        {
            return Ok(None);
        }
        Self::new(
            scene.local_shadow_tile_count,
            device.limits().max_texture_dimension_2d,
        )
    }

    pub(super) fn new(
        tile_count: u32,
        max_dimension: u32,
    ) -> Result<Option<Self>, WgpuRenderError> {
        if tile_count == 0 {
            return Ok(None);
        }
        let limit = (max_dimension / TILE_SIDE).min(MAX_TILES_PER_AXIS);
        if tile_count > limit * limit {
            return Err(WgpuRenderError::Capacity("3D local shadow atlas tiles"));
        }
        let root = tile_count.isqrt();
        let columns = root + u32::from(root * root < tile_count);
        let rows = tile_count.div_ceil(columns);
        Ok(Some(Self {
            extent: Extent2d {
                width: columns * TILE_SIDE,
                height: rows * TILE_SIDE,
            },
        }))
    }

    pub(super) fn tile(self, index: u32) -> ViewportRect {
        let columns = self.extent.width / TILE_SIDE;
        ViewportRect {
            physical_x: (index % columns) * TILE_SIDE,
            physical_y: (index / columns) * TILE_SIDE,
            physical_width: TILE_SIDE,
            physical_height: TILE_SIDE,
        }
    }
}

pub(super) fn descriptor(layout: AtlasLayout) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        ..PooledTextureDescriptor::target(layout.extent, DEPTH_FORMAT)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TileData {
    world_to_clip: [[f32; 4]; 4],
    atlas_rect: [u32; 4],
}

impl TileData {
    pub(super) fn new(matrix: Mat4, viewport: ViewportRect) -> Self {
        Self {
            world_to_clip: matrix.to_cols_array_2d(),
            atlas_rect: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
        }
    }
}

pub(super) struct LocalShadowLight {
    pub(super) position: Vec3,
    pub(super) range: f32,
    pub(super) spot: Option<(Vec3, f32)>,
}

pub(super) fn can_project(position: Vec3, range: f32, spot: Option<(Vec3, f32)>) -> bool {
    LocalShadowLight {
        position,
        range,
        spot,
    }
    .projections()
    .is_ok_and(|mut matrices| matrices.all(|matrix| Frustum::from_clip_matrix(matrix).is_some()))
}

impl LocalShadowLight {
    pub(super) fn projections(&self) -> Result<impl Iterator<Item = Mat4> + '_, WgpuRenderError> {
        let (directions, half_angle) = match &self.spot {
            Some((direction, angle)) => (std::slice::from_ref(direction), *angle),
            None => (POINT_DIRECTIONS.as_slice(), FRAC_PI_4),
        };
        if !(half_angle > 0.0 && half_angle < FRAC_PI_2) {
            return Err(WgpuRenderError::InvalidTarget(
                "3D spot shadow requires an outer half-angle between zero and pi/2 (exclusive)",
            ));
        }
        let near = self.range * NEAR_FRACTION;
        let scale = PROJECTION_SCALE / half_angle.tan();
        // A subnormal near plane can flush to zero in GPU clip-space arithmetic.
        if !(near >= f32::MIN_POSITIVE
            && near < self.range
            && self.range.is_finite()
            && scale.is_finite())
        {
            return Err(WgpuRenderError::InvalidTarget(
                "3D local shadow requires a representable perspective projection",
            ));
        }
        // Right-handed perspective with the near plane at depth 1 and the far plane at depth 0.
        let depth_scale = near / (self.range - near);
        let clip_from_light = Mat4::from_cols(
            Vec4::new(scale, 0.0, 0.0, 0.0),
            Vec4::new(0.0, scale, 0.0, 0.0),
            Vec4::new(0.0, 0.0, depth_scale, -1.0),
            Vec4::new(0.0, 0.0, self.range * depth_scale, 0.0),
        );
        Ok(directions.iter().map(move |&direction| {
            let up = if direction.y.abs() < 0.95 {
                Vec3::Y
            } else {
                Vec3::Z
            };
            clip_from_light * look_to_mat4(self.position, direction, up)
        }))
    }
}

#[cfg(test)]
mod tests {
    use nara_core::Aabb3d;

    use super::*;

    #[test]
    fn atlas_packs_point_faces_and_spots_without_overlapping_tiles() {
        let count = POINT_FACE_COUNT * 2 + 1;
        let atlas = AtlasLayout::new(count, 4096).unwrap().unwrap();
        let descriptor = descriptor(atlas);
        assert_eq!(descriptor.size.width, 4 * TILE_SIDE);
        assert_eq!(descriptor.size.height, 4 * TILE_SIDE);
        assert_eq!(descriptor.size.depth_or_array_layers, 1);
        assert_eq!(
            descriptor.view_dimension,
            Some(wgpu::TextureViewDimension::D2)
        );
        for index in 0..count {
            let tile = atlas.tile(index);
            assert_eq!(tile.physical_x, index % 4 * TILE_SIDE);
            assert_eq!(tile.physical_y, index / 4 * TILE_SIDE);
            assert_eq!(tile.extent().width, TILE_SIDE);
            assert_eq!(tile.extent().height, TILE_SIDE);
        }

        assert!(AtlasLayout::new(0, 4096).unwrap().is_none());
        assert!(AtlasLayout::new(MAX_TILES, 4096).is_ok());
        assert!(matches!(
            AtlasLayout::new(MAX_TILES + 1, 8192),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert!(matches!(
            AtlasLayout::new(17, 2048),
            Err(WgpuRenderError::Capacity(_))
        ));
    }

    #[test]
    fn point_faces_have_finite_reverse_depth_and_room_for_filtering_at_seams() {
        let light = LocalShadowLight {
            position: Vec3::new(1.0, 2.0, 3.0),
            range: 16.0,
            spot: None,
        };
        let faces: Vec<_> = light.projections().unwrap().collect();
        assert_eq!(faces.len(), POINT_DIRECTIONS.len());
        for (matrix, direction) in faces.into_iter().zip(POINT_DIRECTIONS) {
            let project = |delta: Vec3| {
                let clip = matrix * (light.position + delta).extend(1.0);
                clip.truncate() / clip.w
            };
            assert!((project(direction * (light.range * NEAR_FRACTION)).z - 1.0).abs() < 1e-4);
            assert!(project(direction * light.range).z.abs() < 1e-6);
            let orthogonal = if direction.x == 0.0 { Vec3::X } else { Vec3::Y };
            let seam = project(direction + orthogonal);
            let margin = (1.0 - seam.x.abs().max(seam.y.abs())) * TILE_SIDE as f32 * 0.5;
            assert!((margin - 3.0).abs() < 1e-4);

            let frustum = Frustum::from_clip_matrix(matrix).unwrap();
            let bounds =
                |delta: Vec3| Aabb3d::new(light.position + delta, light.position + delta).unwrap();
            assert!(frustum.intersects_aabb(bounds(direction)));
            assert!(!frustum.intersects_aabb(bounds(-direction)));
            assert!(!frustum.intersects_aabb(bounds(direction * (2.0 * light.range))));
        }
    }

    #[test]
    fn spot_projection_follows_the_axis_and_rejects_degenerate_cones() {
        let axis = Vec3::new(1.0, -2.0, 1.0).normalize();
        let mut light = LocalShadowLight {
            position: Vec3::ZERO,
            range: 10.0,
            spot: Some((axis, FRAC_PI_4 * 0.5)),
        };
        let mut projections = light.projections().unwrap();
        let clip = projections.next().unwrap() * axis.extend(1.0);
        assert!(clip.truncate().truncate().length() < 1e-6);
        assert!(clip.z > 0.0 && clip.z < clip.w);
        assert!(projections.next().is_none());
        drop(projections);
        for angle in [0.0, FRAC_PI_2] {
            light.spot = Some((axis, angle));
            assert!(matches!(
                light.projections(),
                Err(WgpuRenderError::InvalidTarget(_))
            ));
        }
    }

    #[test]
    fn wide_spot_cones_reserve_three_texels_at_the_outer_edge() {
        for half_angle in [65.0_f32, 75.0, 85.0].map(f32::to_radians) {
            let light = LocalShadowLight {
                position: Vec3::ZERO,
                range: 30.0,
                spot: Some((Vec3::NEG_Z, half_angle)),
            };
            let matrix = light.projections().unwrap().next().unwrap();
            let cone_edge = Vec3::new(half_angle.tan(), 0.0, -1.0);
            let clip = matrix * cone_edge.extend(1.0);
            let margin = (1.0 - clip.x / clip.w) * TILE_SIDE as f32 * 0.5;
            assert!((margin - 3.0).abs() < 1e-4, "{half_angle}: {margin}");
        }
    }

    #[test]
    fn local_shadow_admission_rejects_subnormal_depth_and_nonfinite_clip_matrices() {
        assert!(!can_project(Vec3::ZERO, f32::MIN_POSITIVE, None));
        assert!(!can_project(
            Vec3::splat(f32::MAX),
            10.0,
            Some((Vec3::ONE.normalize(), FRAC_PI_4)),
        ));
        assert!(can_project(Vec3::ZERO, 10.0, None));
        assert!(can_project(
            Vec3::ZERO,
            10.0,
            Some((Vec3::NEG_Z, FRAC_PI_4)),
        ));
    }
}
