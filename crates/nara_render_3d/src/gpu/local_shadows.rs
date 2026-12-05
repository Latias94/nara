use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3, Vec4, camera::rh::view::look_to_mat4};
use nara_render_core::{
    Extent2d, ViewportRect,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_scene::spatial::Frustum;

use crate::ShadowConfig3d;

use super::{lighting::ViewLights, pipeline::DEPTH_FORMAT, shadows::projection_margin};

const MAX_TILES_PER_AXIS: u32 = 8;
pub(super) const MAX_TILES: u32 = MAX_TILES_PER_AXIS * MAX_TILES_PER_AXIS;
const NEAR_FRACTION: f32 = 0.001;
const NORMAL_OFFSET_TEXELS: f32 = 0.3;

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

/// The selected atlas is specific to the view's layers and shadow priority.
pub(super) struct LocalShadows {
    pub(super) layout: AtlasLayout,
    pub(super) light_tiles: Vec<(usize, u32)>,
    pub(super) matrices: Vec<Mat4>,
}

impl LocalShadows {
    pub(super) fn new(
        lights: &ViewLights,
        eye: Vec3,
        config: ShadowConfig3d,
        max_dimension: u32,
    ) -> Option<Self> {
        let tile_side = config.local_shadow_resolution.max(8).min(max_dimension);
        let budget = config
            .local_shadow_budget
            .min(AtlasLayout::capacity(tile_side, max_dimension));
        if budget == 0 || lights.local_shadow_candidates.is_empty() {
            return None;
        }
        let mut candidates: Vec<_> = lights
            .local_shadow_candidates
            .iter()
            .map(|&(index, entity)| {
                let light = &lights.data[index];
                (
                    index,
                    entity,
                    light.local_shadow(),
                    light.shadow_importance(eye),
                )
            })
            .collect();
        if candidates
            .iter()
            .map(|entry| u64::from(entry.2.tile_count()))
            .sum::<u64>()
            > u64::from(budget)
        {
            candidates.sort_unstable_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.1.cmp(&b.1)));
        }
        let mut selected = Vec::new();
        let mut tiles = 0;
        for (index, _, light, _) in candidates {
            if light.tile_count() > budget - tiles {
                continue;
            }
            let [_, normal_bias, softness, _] = lights.data[index].shadow_filter;
            let margin = projection_margin(NORMAL_OFFSET_TEXELS * normal_bias, softness, tile_side);
            if let Ok(projections) = light.projections(tile_side, margin) {
                let mut matrices = [Mat4::IDENTITY; POINT_FACE_COUNT as usize];
                let valid = matrices.iter_mut().zip(projections).all(|(slot, matrix)| {
                    *slot = matrix;
                    Frustum::from_clip_matrix(matrix).is_some()
                });
                if valid {
                    tiles += light.tile_count();
                    selected.push((index, matrices, light.tile_count()));
                }
            }
            if tiles == budget {
                break;
            }
        }
        let layout = AtlasLayout::new(tiles, tile_side)?;
        // Keep atlas order independent of the camera whenever the selected lights match.
        selected.sort_unstable_by_key(|(index, ..)| *index);
        let mut matrices = Vec::with_capacity(tiles as usize);
        let mut light_tiles = Vec::with_capacity(selected.len());
        for (index, projections, count) in selected {
            light_tiles.push((index, matrices.len() as u32 + 1));
            matrices.extend_from_slice(&projections[..count as usize]);
        }
        Some(Self {
            layout,
            light_tiles,
            matrices,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct AtlasLayout {
    extent: Extent2d,
    tile_side: u32,
}

impl AtlasLayout {
    fn capacity(tile_side: u32, max_dimension: u32) -> u32 {
        if tile_side < 8 {
            return 0;
        }
        (max_dimension / tile_side).min(MAX_TILES_PER_AXIS).pow(2)
    }

    fn new(tile_count: u32, tile_side: u32) -> Option<Self> {
        if tile_count == 0 {
            return None;
        }
        let root = tile_count.isqrt();
        let columns = root + u32::from(root * root < tile_count);
        let rows = tile_count.div_ceil(columns);
        Some(Self {
            extent: Extent2d {
                width: columns * tile_side,
                height: rows * tile_side,
            },
            tile_side,
        })
    }

    pub(super) fn tile(self, index: u32) -> ViewportRect {
        let columns = self.extent.width / self.tile_side;
        ViewportRect {
            physical_x: (index % columns) * self.tile_side,
            physical_y: (index / columns) * self.tile_side,
            physical_width: self.tile_side,
            physical_height: self.tile_side,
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

impl LocalShadowLight {
    fn tile_count(&self) -> u32 {
        if self.spot.is_some() {
            1
        } else {
            POINT_FACE_COUNT
        }
    }

    fn projections(
        &self,
        resolution: u32,
        margin: f32,
    ) -> Result<impl Iterator<Item = Mat4> + '_, WgpuRenderError> {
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
        let scale = (1.0 - 2.0 * margin / resolution as f32) / half_angle.tan();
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

    const TILE_SIDE: u32 = 512;

    use super::*;

    #[test]
    fn atlas_packs_point_faces_and_spots_without_overlapping_tiles() {
        let count = POINT_FACE_COUNT * 2 + 1;
        let atlas = AtlasLayout::new(count, TILE_SIDE).unwrap();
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

        assert!(AtlasLayout::new(0, TILE_SIDE).is_none());
        assert_eq!(AtlasLayout::capacity(TILE_SIDE, 4096), MAX_TILES);
        assert_eq!(AtlasLayout::capacity(TILE_SIDE, 2048), 16);
        assert_eq!(AtlasLayout::capacity(1024, 2048), 4);
    }

    #[test]
    fn point_faces_have_finite_reverse_depth_and_room_for_filtering_at_seams() {
        let light = LocalShadowLight {
            position: Vec3::new(1.0, 2.0, 3.0),
            range: 16.0,
            spot: None,
        };
        let faces: Vec<_> = light.projections(TILE_SIDE, 3.0).unwrap().collect();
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
        let mut projections = light.projections(TILE_SIDE, 3.0).unwrap();
        let clip = projections.next().unwrap() * axis.extend(1.0);
        assert!(clip.truncate().truncate().length() < 1e-6);
        assert!(clip.z > 0.0 && clip.z < clip.w);
        assert!(projections.next().is_none());
        drop(projections);
        for angle in [0.0, FRAC_PI_2] {
            light.spot = Some((axis, angle));
            assert!(matches!(
                light.projections(TILE_SIDE, 3.0),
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
            let matrix = light.projections(TILE_SIDE, 3.0).unwrap().next().unwrap();
            let cone_edge = Vec3::new(half_angle.tan(), 0.0, -1.0);
            let clip = matrix * cone_edge.extend(1.0);
            let margin = (1.0 - clip.x / clip.w) * TILE_SIDE as f32 * 0.5;
            assert!((margin - 3.0).abs() < 1e-4, "{half_angle}: {margin}");
        }
    }
}
