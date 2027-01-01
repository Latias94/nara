//! Local-light shadow prioritization, atlas layout and relative projections.
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

use crate::{ShadowConfig3d, light_extraction::ViewLights};
use bytemuck::{Pod, Zeroable};
use nara_core::{Extent2d, ViewportRect};
use nara_core::{Mat4, Vec3, Vec4, camera::rh::view::look_to_mat4};
use nara_scene::spatial::Frustum;
/// A shadow projection anchored before its translation can lose precision in f32.
#[derive(Clone, Copy, Debug)]
pub struct ShadowProjection {
    pub origin: Vec3,
    pub relative: Mat4,
}

impl ShadowProjection {
    pub fn relative_to(self, origin: Vec3) -> Mat4 {
        let delta = origin.as_dvec3() - self.origin.as_dvec3();
        let translation = self.relative.as_dmat4() * delta.extend(1.0);
        Mat4::from_cols(
            self.relative.x_axis,
            self.relative.y_axis,
            self.relative.z_axis,
            translation.as_vec4(),
        )
    }
}

pub fn projection_margin(normal_offset: f32, filter_radius: f32, resolution: u32) -> f32 {
    // Leave room for the normal offset, bilinear footprint, and cascade texel snapping.
    (normal_offset + filter_radius + 1.0)
        .ceil()
        .max(3.0)
        .min(resolution as f32 * 0.25)
}

const MIN_SIDE: u32 = 8;
const MAX_TILES_PER_AXIS: u32 = 8;
pub const MAX_TILES: u32 = MAX_TILES_PER_AXIS * MAX_TILES_PER_AXIS;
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
pub const POINT_FACE_COUNT: u32 = POINT_DIRECTIONS.len() as u32;

/// The selected atlas is specific to the view's layers and shadow priority.
pub struct LocalShadows {
    pub layout: AtlasLayout,
    pub light_tiles: Vec<(usize, u32)>,
    pub matrices: Vec<ShadowProjection>,
}

impl LocalShadows {
    pub fn new(
        lights: &ViewLights,
        eye: Vec3,
        frustum_origin: Vec3,
        frustum: &Frustum,
        config: ShadowConfig3d,
        max_dimension: u32,
    ) -> Option<Self> {
        let capacity = AtlasLayout::capacity(MIN_SIDE, max_dimension);
        let budget = config.local_shadow_budget.min(capacity);
        if config.local_shadow_resolution == 0
            || budget == 0
            || lights.local_shadow_candidates().is_empty()
        {
            return None;
        }
        let mut candidates: Vec<_> = lights
            .local_shadow_candidates()
            .iter()
            .filter(|&&(index, _)| {
                let (center, radius) = lights.data()[index].sphere();
                let relative = (center.as_dvec3() - frustum_origin.as_dvec3()).as_vec3();
                nara_core::BoundingSphere::new(relative, radius)
                    .is_some_and(|sphere| frustum.intersects_sphere(sphere))
            })
            .map(|&(index, entity)| {
                let light = &lights.data()[index];
                (
                    index,
                    entity,
                    light.local_shadow(),
                    light.shadow_importance(eye),
                )
            })
            .collect();
        // Preserve coverage before increasing texel density. Each point light needs six tiles.
        let demand = candidates
            .iter()
            .map(|entry| entry.2.tile_count())
            .fold(0, u32::saturating_add);
        let required = demand.min(budget);
        let max_side = max_dimension.checked_div(AtlasLayout::columns(required))?;
        let tile_side = config.local_shadow_resolution.clamp(MIN_SIDE, max_side);
        if demand > budget {
            candidates.sort_unstable_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.1.cmp(&b.1)));
        }
        let mut selected = Vec::new();
        let mut tiles = 0;
        for (index, _, light, _) in candidates {
            if light.tile_count() > budget - tiles {
                continue;
            }
            let [_, normal_bias, softness, _] = lights.data()[index].shadow_filter;
            let margin = projection_margin(NORMAL_OFFSET_TEXELS * normal_bias, softness, tile_side);
            if let Ok(projections) = light.projections(tile_side, margin) {
                let mut matrices = [ShadowProjection {
                    origin: light.position,
                    relative: Mat4::IDENTITY,
                }; POINT_FACE_COUNT as usize];
                let valid = matrices.iter_mut().zip(projections).all(|(slot, matrix)| {
                    *slot = matrix;
                    Frustum::from_clip_matrix(matrix.relative).is_some()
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
pub struct AtlasLayout {
    extent: Extent2d,
    tile_side: u32,
}

impl AtlasLayout {
    pub fn capacity(tile_side: u32, max_dimension: u32) -> u32 {
        if tile_side < MIN_SIDE {
            return 0;
        }
        (max_dimension / tile_side).min(MAX_TILES_PER_AXIS).pow(2)
    }

    fn columns(tile_count: u32) -> u32 {
        let root = tile_count.isqrt();
        root + u32::from(root * root < tile_count)
    }

    pub fn new(tile_count: u32, tile_side: u32) -> Option<Self> {
        if tile_side < MIN_SIDE || !(1..=MAX_TILES).contains(&tile_count) {
            return None;
        }
        let columns = Self::columns(tile_count);
        let rows = tile_count.div_ceil(columns);
        Some(Self {
            extent: Extent2d {
                width: columns.checked_mul(tile_side)?,
                height: rows.checked_mul(tile_side)?,
            },
            tile_side,
        })
    }

    pub fn extent(self) -> Extent2d {
        self.extent
    }

    pub fn tile(self, index: u32) -> ViewportRect {
        let columns = self.extent.width / self.tile_side;
        ViewportRect {
            physical_x: (index % columns) * self.tile_side,
            physical_y: (index / columns) * self.tile_side,
            physical_width: self.tile_side,
            physical_height: self.tile_side,
        }
    }
}

/// Five 16-byte shader lanes: column-major world-to-clip matrix followed by
/// the atlas rectangle (x, y, width, height) in physical pixels.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct TileData {
    world_to_clip: [[f32; 4]; 4],
    atlas_rect: [u32; 4],
}

const _: () = assert!(size_of::<TileData>() == 5 * 16);

impl TileData {
    pub fn new(matrix: Mat4, viewport: ViewportRect) -> Self {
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

pub struct LocalShadowLight {
    pub position: Vec3,
    pub range: f32,
    pub spot: Option<(Vec3, f32)>,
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
    ) -> Result<impl Iterator<Item = ShadowProjection> + '_, LocalProjectionError> {
        let (directions, half_angle) = match &self.spot {
            Some((direction, angle)) => (std::slice::from_ref(direction), *angle),
            None => (POINT_DIRECTIONS.as_slice(), FRAC_PI_4),
        };
        if !(half_angle > 0.0 && half_angle < FRAC_PI_2) {
            return Err(LocalProjectionError(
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
            return Err(LocalProjectionError(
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
            ShadowProjection {
                origin: self.position,
                relative: clip_from_light * look_to_mat4(Vec3::ZERO, direction, up),
            }
        }))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct LocalProjectionError(&'static str);
#[cfg(test)]
#[path = "../tests/unit/local_shadows.rs"]
mod tests;
