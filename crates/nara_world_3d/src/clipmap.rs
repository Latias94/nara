use nara_core::Vec3;

use crate::{Heightfield3dAsset, gpu::grid_cell};

pub(crate) const MAX_RINGS: usize = 11;

pub(crate) fn ring_resolution(resolution: u32) -> u32 {
    // The central hole has half the width of the grid, with even-aligned corners.
    resolution.clamp(16, 128).next_multiple_of(4)
}

pub(crate) fn ring_count(rings: u32) -> usize {
    rings.clamp(1, MAX_RINGS as u32) as usize
}

/// Ensures enough nested 2^k rings exist to cover the entire heightfield footprint while keeping
/// the innermost ring at an exact 1x source-sample step (matching Rapier collision near the camera).
pub(crate) fn effective_ring_count(
    field: &Heightfield3dAsset,
    resolution: u32,
    requested: u32,
) -> usize {
    let mut count = ring_count(requested);
    let max_cells = (field.columns() as u32 - 1).max(field.rows() as u32 - 1);
    let inner_reach = resolution / 2 - 1;
    while count < MAX_RINGS && (inner_reach << (count - 1)) < max_cells {
        count += 1;
    }
    count
}

/// Snaps in source sample coordinates, so unmorphed 1x vertices land exactly on the source grid.
/// Ring 0 always uses a 1x source step; additional coarse rings cover the full footprint.
pub(crate) fn ring_transforms(
    field: &Heightfield3dAsset,
    eye: Vec3,
    _resolution: u32,
    count: usize,
) -> [[f32; 4]; MAX_RINGS] {
    let axis = |cells: u32, position: f32, extent: f32| {
        let eye = (f64::from(position) / f64::from(extent) + 0.5) * f64::from(cells);
        eye.clamp(0.0, f64::from(cells))
    };
    let x = axis(field.columns() as u32 - 1, eye.x, field.size().x);
    let z = axis(field.rows() as u32 - 1, eye.z, field.size().y);
    let mut transforms = [[0.0; 4]; MAX_RINGS];
    for (level, transform) in transforms[..count.min(MAX_RINGS)].iter_mut().enumerate() {
        let step = f64::from(1u32 << level);
        *transform = [
            (x / step).floor().mul_add(step, 0.0) as f32,
            (z / step).floor().mul_add(step, 0.0) as f32,
            step as f32,
            step as f32,
        ];
    }
    transforms
}

/// All levels share one index buffer. Only the innermost level draws the center tiles.
pub(crate) struct RingIndices {
    pub(crate) indices: Vec<u32>,
    pub(crate) ring_start: u32,
}

impl RingIndices {
    pub(crate) fn new(resolution: u32) -> Self {
        let stride = resolution + 1;
        let inner = resolution / 4..resolution * 3 / 4;
        let mut indices =
            Vec::with_capacity((6 * (resolution * resolution + 4 * resolution)) as usize);
        for z in inner.clone() {
            for x in inner.clone() {
                indices.extend(grid_cell(x, z, stride));
            }
        }
        let ring_start = indices.len() as u32;
        for z in 0..resolution {
            for x in 0..resolution {
                if !(inner.contains(&x) && inner.contains(&z)) {
                    indices.extend(grid_cell(x, z, stride));
                }
            }
        }
        // Walk clockwise around the rim. The shader decodes the same edge/offset for skirt vertices.
        for edge in 0..4 {
            for offset in 0..resolution {
                let top = |i| match edge {
                    0 => i,
                    1 => i * stride + resolution,
                    2 => resolution * stride + resolution - i,
                    _ => (resolution - i) * stride,
                };
                let a = top(offset);
                let b = top(offset + 1);
                let below = stride * (stride + edge) + offset;
                indices.extend([a, b, below, b, below + 1, below]);
            }
        }
        Self {
            indices,
            ring_start,
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_core::Vec2;

    use super::*;

    #[test]
    fn clipmap_anchors_snap_to_each_grid_and_hold_during_subcell_motion() {
        let field = Heightfield3dAsset::flat(65, 65, Vec2::splat(64.0), 0.0).unwrap();
        let at = |x, z| ring_transforms(&field, Vec3::new(x, 100.0, z), 32, 4);
        let start = at(-4.99, 3.01);
        assert_eq!(start, at(-4.01, 3.99));
        assert_eq!(
            start[..4],
            [
                [27., 35., 1., 1.],
                [26., 34., 2., 2.],
                [24., 32., 4., 4.],
                [24., 32., 8., 8.]
            ]
        );
        assert_eq!(at(-4.0, 4.0)[0], [28., 36., 1., 1.]);
        for level in 1..4 {
            let [fx, fz, sx, sz] = start[level - 1];
            let [cx, cz, dx, dz] = start[level];
            assert!([0., sx].contains(&(fx - cx)) && [0., sz].contains(&(fz - cz)));
            assert_eq!([dx, dz], [2. * sx, 2. * sz]);
        }
    }

    #[test]
    fn coarsest_ring_covers_rectangular_field_from_both_outside_edges() {
        let field = Heightfield3dAsset::flat(19, 513, Vec2::new(96.0, 12.0), 0.0).unwrap();
        for requested in 1..=MAX_RINGS as u32 {
            let count = effective_ring_count(&field, 16, requested);
            for side in [-1.0, 1.0] {
                let rings = ring_transforms(&field, Vec3::splat(side * 100_000.0), 16, count);
                assert_eq!([rings[0][2], rings[0][3]], [1.0, 1.0]);
                let [x, z, dx, dz] = rings[count - 1];
                assert!(x - 8.0 * dx <= 0.0 && x + 8.0 * dx >= 512.0);
                assert!(z - 8.0 * dz <= 0.0 && z + 8.0 * dz >= 18.0);
            }
        }
    }

    #[test]
    fn default_config_on_1025_heightfield_keeps_1x_inner_ring_and_covers_full_footprint() {
        let field = Heightfield3dAsset::flat(1025, 1025, Vec2::splat(1024.0), 0.0).unwrap();
        let count = effective_ring_count(&field, 32, 4);
        assert!(count > 4 && count <= MAX_RINGS);
        let rings = ring_transforms(&field, Vec3::ZERO, 32, count);
        assert_eq!([rings[0][2], rings[0][3]], [1.0, 1.0]);
        let [x, z, dx, dz] = rings[count - 1];
        assert!(x - 16.0 * dx <= 0.0 && x + 16.0 * dx >= 1024.0);
        assert!(z - 16.0 * dz <= 0.0 && z + 16.0 * dz >= 1024.0);
    }
}
