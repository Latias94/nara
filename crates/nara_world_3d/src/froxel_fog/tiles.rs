use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Mat4, Vec2, Vec3};

#[repr(C)]
#[derive(Default, Clone, Copy, Pod, Zeroable)]
pub(super) struct TileMask {
    lo: u32,
    hi: u32,
}

const TILE: [u32; 3] = [8, 8, 4];

fn dimensions(grid: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| grid[i].div_ceil(TILE[i]))
}

pub(super) fn tile_count(grid: [u32; 3]) -> usize {
    dimensions(grid).into_iter().product::<u32>() as usize
}

// Projective coordinates are monotone along edges while w stays positive.
// At the eye or across the near plane keep the whole screen.
fn project_xy(bounds: Aabb3d, clip: Mat4) -> Option<(Vec2, Vec2)> {
    if bounds.min().cmple(Vec3::ZERO).all() && bounds.max().cmpge(Vec3::ZERO).all() {
        return None;
    }
    let mut min = Vec2::ONE;
    let mut max = Vec2::ZERO;
    for i in 0..8 {
        let corner = Vec3::from_array(std::array::from_fn(|axis| {
            if i & (1 << axis) == 0 {
                bounds.min()[axis]
            } else {
                bounds.max()[axis]
            }
        }));
        let p = clip * corner.extend(1.0);
        if !p.is_finite() || p.w <= f32::EPSILON || p.z >= p.w {
            return None;
        }
        let uv = p.truncate().truncate() / p.w * Vec2::new(0.5, -0.5) + Vec2::splat(0.5);
        if !uv.is_finite() {
            return None;
        }
        min = min.min(uv);
        max = max.max(uv);
    }
    Some((min, max))
}

pub(super) fn build_masks(
    masks: &mut [TileMask],
    grid: [u32; 3],
    clip: Mat4,
    range: [f32; 4],
    volumes: impl Iterator<Item = Aabb3d>,
) {
    masks.fill(TileMask::default());
    let dims = dimensions(grid);
    let determinant = clip.determinant();
    let degenerate = !determinant.is_finite() || determinant == 0.0;
    let forward = (clip.row(3) - clip.row(2)).truncate().normalize_or_zero();
    // At very small relative spans several slice depths round to the same f32.
    let narrow = range[1] - range[0] <= range[0] * f32::EPSILON * 8.0 * grid[2] as f32;
    let slice = |depth: f32| {
        let normalized = ((depth.max(range[0]) / range[0]).ln() / range[3]).clamp(0.0, 1.0);
        normalized.powf(range[2].recip())
    };
    for (index, bounds) in volumes.enumerate() {
        let depth = forward.dot(bounds.center());
        let radius = forward.abs().dot(bounds.half_extents());
        let (min, max) = if degenerate {
            None
        } else {
            project_xy(bounds, clip)
        }
        .unwrap_or((Vec2::ZERO, Vec2::ONE));
        let (front, back) =
            if narrow || forward == Vec3::ZERO || !(depth.abs() + radius).is_finite() {
                (0.0, 1.0)
            } else {
                // Bound dot product cancellation and shader exp/log rounding in metres.
                // Expand before the inverse power so compressed slices near the eye
                // get a larger slice-space guard for high depth distributions.
                let scale = forward.abs().dot(bounds.center().abs()) + radius;
                let padding =
                    scale.max(range[0]) * f32::EPSILON * (16.0 + 4.0 * range[2] * range[3]);
                (
                    slice(depth - radius - padding),
                    slice(depth + radius + padding),
                )
            };
        // Round outward before tile division. Leave a sub-cell guard for the
        // shader's inverse projection and log/exp rounding at tile boundaries.
        let tile = |v: Vec3, bias: f32| -> [u32; 3] {
            std::array::from_fn(|axis| {
                let cell = v[axis].clamp(0.0, 1.0) * grid[axis] as f32 + bias;
                ((cell.floor() as u32) / TILE[axis]).min(dims[axis] - 1)
            })
        };
        let low = tile(min.extend(front), -0.01);
        let high = tile(max.extend(back), 0.01);
        for z in low[2]..=high[2] {
            for y in low[1]..=high[1] {
                let row = (z * dims[1] + y) * dims[0];
                for x in low[0]..=high[0] {
                    let mask = &mut masks[(row + x) as usize];
                    if index < 32 {
                        mask.lo |= 1 << index;
                    } else {
                        mask.hi |= 1 << (index - 32);
                    }
                }
            }
        }
    }
}
