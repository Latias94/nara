use nara_core::Vec3;

use crate::{Heightfield3dAsset, gpu::grid_cell};

pub(crate) const MAX_RINGS: usize = 6;

pub(crate) fn ring_resolution(resolution: u32) -> u32 {
    // The central hole has half the width of the grid, with even-aligned corners.
    resolution.clamp(16, 128).next_multiple_of(4)
}

pub(crate) fn ring_count(rings: u32) -> usize {
    rings.clamp(1, MAX_RINGS as u32) as usize
}

/// Snaps in source sample coordinates, so unmorphed 1x vertices land exactly on the source grid.
/// The coarsest box covers the finite footprint even with the eye on either edge of the field.
pub(crate) fn ring_transforms(
    field: &Heightfield3dAsset,
    eye: Vec3,
    resolution: u32,
    count: usize,
) -> [[f32; 4]; MAX_RINGS] {
    let coverage = (resolution / 2 - 1) << (count - 1);
    let axis = |cells: u32, position: f32, extent: f32| {
        let eye = (f64::from(position) / f64::from(extent) + 0.5) * f64::from(cells);
        (
            eye.clamp(0.0, f64::from(cells)),
            cells.div_ceil(coverage).next_power_of_two(),
        )
    };
    let (x, step_x) = axis(field.columns() as u32 - 1, eye.x, field.size().x);
    let (z, step_z) = axis(field.rows() as u32 - 1, eye.z, field.size().y);
    let mut transforms = [[0.0; 4]; MAX_RINGS];
    for (level, transform) in transforms[..count].iter_mut().enumerate() {
        let step_x = f64::from(step_x << level);
        let step_z = f64::from(step_z << level);
        *transform = [
            (x / step_x).floor().mul_add(step_x, 0.0) as f32,
            (z / step_z).floor().mul_add(step_z, 0.0) as f32,
            step_x as f32,
            step_z as f32,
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
        for count in 1..=MAX_RINGS {
            for side in [-1.0, 1.0] {
                let [x, z, dx, dz] =
                    ring_transforms(&field, Vec3::splat(side * 100_000.0), 16, count)[count - 1];
                assert!(x - 8.0 * dx <= 0.0 && x + 8.0 * dx >= 512.0);
                assert!(z - 8.0 * dz <= 0.0 && z + 8.0 * dz >= 18.0);
            }
        }
    }
}
