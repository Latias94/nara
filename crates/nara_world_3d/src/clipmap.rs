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
    [eye_x, _, eye_z]: [f64; 3],
    count: usize,
) -> [[f32; 4]; MAX_RINGS] {
    let axis = |cells: u32, position: f64, extent: f32| {
        let eye = (position / f64::from(extent) + 0.5) * f64::from(cells);
        eye.clamp(0.0, f64::from(cells))
    };
    let x = axis(field.columns() as u32 - 1, eye_x, field.size().x);
    let z = axis(field.rows() as u32 - 1, eye_z, field.size().y);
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
    pub(crate) fn new(resolution: u32, skirts: bool) -> Self {
        let stride = resolution + 1;
        let inner = resolution / 4..resolution * 3 / 4;
        let half = resolution / 2;
        let mut indices =
            Vec::with_capacity((6 * (resolution * resolution + 4 * resolution)) as usize);
        // Both index ranges have four equally sized quadrants in X-major order.
        let mut ring_start = 0;
        for center in [true, false] {
            if !center {
                ring_start = indices.len() as u32;
            }
            for quadrant in 0..4 {
                let x0 = (quadrant % 2) * half;
                let z0 = (quadrant / 2) * half;
                for z in z0..z0 + half {
                    for x in x0..x0 + half {
                        if (inner.contains(&x) && inner.contains(&z)) == center {
                            indices.extend(grid_cell(x, z, stride));
                        }
                    }
                }
                if center || !skirts {
                    continue;
                }
                // Preserve the shader's clockwise edge/offset encoding.
                for edge in 0..4 {
                    let top = |i| match edge {
                        0 => i,
                        1 => i * stride + resolution,
                        2 => resolution * stride + resolution - i,
                        _ => (resolution - i) * stride,
                    };
                    for offset in 0..resolution {
                        let a = top(offset);
                        let b = top(offset + 1);
                        let x = (a % stride).min(b % stride);
                        let z = (a / stride).min(b / stride);
                        if u32::from(x >= half) + 2 * u32::from(z >= half) != quadrant {
                            continue;
                        }
                        let below = stride * (stride + edge) + offset;
                        indices.extend([a, b, below, b, below + 1, below]);
                    }
                }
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
    use nara_core::{Affine3A, Vec2, Vec3};
    use nara_ecs::Entity;

    use super::*;
    use crate::gpu::Surface;

    #[test]
    fn terrain_valley_triangle_budgets_cover_the_full_heightfield() {
        let field = Heightfield3dAsset::flat(801, 801, Vec2::splat(1200.), 0.).unwrap();
        let counts = [64, 96, 128].map(|resolution| {
            let rings = effective_ring_count(&field, resolution, 5);
            let grid = RingIndices::new(resolution, false);
            (grid.ring_start as usize + (grid.indices.len() - grid.ring_start as usize) * rings) / 3
        });
        assert_eq!(counts, [38_912, 87_552, 131_072]);
    }

    #[test]
    fn clipmap_anchors_snap_to_each_grid_and_hold_during_subcell_motion() {
        let field = Heightfield3dAsset::flat(65, 65, Vec2::splat(64.0), 0.0).unwrap();
        let at = |x, z| ring_transforms(&field, [x, 100.0, z], 4);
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
    fn scaled_terrain_snaps_to_the_same_rings_on_both_sides_of_a_rebase() {
        let field = Heightfield3dAsset::flat(129, 129, Vec2::splat(128.0), 0.0).unwrap();
        let offset = Vec3::X * 50_000.0;
        let eye = Vec3::new(50_043.2, 100.0, 0.0);
        let rings = |translation: Vec3, eye| {
            let mut transform = Affine3A::from_scale(Vec3::new(2.7, 1.0, 1.0));
            transform.translation = translation.into();
            let surface = Surface {
                origin_exempt: false,
                entity: Entity::PLACEHOLDER,
                component: (),
                world_from_local: transform,
                local_from_world: transform.inverse(),
            };
            ring_transforms(&field, surface.local_eye(eye), 5)
        };
        let expected = [
            [79.0, 64.0, 1.0, 1.0],
            [78.0, 64.0, 2.0, 2.0],
            [76.0, 64.0, 4.0, 4.0],
            [72.0, 64.0, 8.0, 8.0],
            [64.0, 64.0, 16.0, 16.0],
        ];
        assert_eq!(rings(offset, eye)[..5], expected);
        assert_eq!(rings(Vec3::ZERO, eye - offset)[..5], expected);
        assert_eq!(
            rings(offset, eye + Vec3::X * 0.01)[4],
            [80.0, 64.0, 16.0, 16.0]
        );
    }

    #[test]
    fn coarsest_ring_covers_rectangular_field_from_both_outside_edges() {
        let field = Heightfield3dAsset::flat(19, 513, Vec2::new(96.0, 12.0), 0.0).unwrap();
        for requested in 1..=MAX_RINGS as u32 {
            let count = effective_ring_count(&field, 16, requested);
            for side in [-1.0, 1.0] {
                let rings = ring_transforms(&field, [side * 100_000.0; 3], count);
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
        let rings = ring_transforms(&field, [0.0; 3], count);
        assert_eq!([rings[0][2], rings[0][3]], [1.0, 1.0]);
        let [x, z, dx, dz] = rings[count - 1];
        assert!(x - 16.0 * dx <= 0.0 && x + 16.0 * dx >= 1024.0);
        assert!(z - 16.0 * dz <= 0.0 && z + 16.0 * dz >= 1024.0);
    }
}
