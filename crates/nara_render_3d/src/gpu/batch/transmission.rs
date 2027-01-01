//! Refraction footprints and non-overlapping transmission layers.

use super::*;

#[derive(Default)]
pub(in crate::gpu) struct TransmissionScratch {
    pub ordered: Vec<DrawBatch>,
    pub footprints: FootprintGrid,
}

pub(in crate::gpu) fn refraction_footprint<'a>(
    origin: Vec3,
    clip: Mat4,
    viewport: nara_render_core::ViewportRect,
    draws: impl Iterator<Item = (Option<Aabb3d>, &'a nara_core::Affine3A)>,
    level: u32,
    material: Option<&nara_asset::model::Material3dDescriptor>,
) -> nara_render_core::ViewportRect {
    let Some(desc) = material else {
        return viewport;
    };
    let mut unknown = false;
    let boxes = draws.map_while(|(bounds, transform)| {
        let bounds = bounds.and_then(|bounds| {
            let bounds = relative_bounds(bounds, origin)?;
            if desc.ior == 0.0 || desc.thickness_factor == 0.0 {
                return Some(bounds);
            }
            // Perturbed normals can send a ray along the slab. Use the grazing clamp
            // from transmit_scene and bound transformed thickness by the Frobenius norm.
            let m = &transform.matrix3;
            let scale =
                (m.x_axis.length_squared() + m.y_axis.length_squared() + m.z_axis.length_squared())
                    .sqrt();
            let margin = Vec3::splat(desc.thickness_factor * scale / 0.001);
            Aabb3d::new(bounds.min() - margin, bounds.max() + margin)
        });
        unknown |= bounds.is_none();
        bounds
    });
    let Some(rect) = nara_render_core::gpu::projected_scissor(clip, viewport, boxes) else {
        return viewport;
    };
    if unknown {
        return viewport;
    }
    // Include bilinear taps and downsample support at the coarsest trilinear level.
    let margin = 2u32.checked_shl(level).unwrap_or(u32::MAX);
    let axis = |x: u32, width: u32, start: u32, size: u32| {
        let lo = x.saturating_sub(margin).max(start);
        let hi = x
            .saturating_add(width)
            .saturating_add(margin)
            .min(start.saturating_add(size));
        (lo, hi.saturating_sub(lo))
    };
    let (x, w) = axis(
        rect.physical_x,
        rect.physical_width,
        viewport.physical_x,
        viewport.physical_width,
    );
    let (y, h) = axis(
        rect.physical_y,
        rect.physical_height,
        viewport.physical_y,
        viewport.physical_height,
    );
    nara_render_core::ViewportRect::new(x, y, w, h).unwrap_or(viewport)
}

/// Rectangles are half-open in physical pixels. Grid cells only reject distant
/// candidates. Exact tests preserve the original greedy layer boundaries.
#[derive(Default)]
pub(in crate::gpu) struct FootprintGrid {
    cells: HashMap<(u32, u32), usize>,
    links: Vec<(usize, Option<usize>)>,
    rects: Vec<nara_render_core::ViewportRect>,
    large: Vec<usize>,
}

impl FootprintGrid {
    pub fn clear(&mut self) {
        self.cells.clear();
        self.links.clear();
        self.rects.clear();
        self.large.clear();
    }
    pub fn len(&self) -> usize {
        self.rects.len()
    }
    pub fn insert_disjoint(&mut self, rect: nara_render_core::ViewportRect) -> bool {
        const CELL: u32 = 32;
        let right = rect.physical_x.saturating_add(rect.physical_width - 1);
        let bottom = rect.physical_y.saturating_add(rect.physical_height - 1);
        let overlaps = |i: usize| {
            let other = self.rects[i];
            other.physical_x <= right
                && other.physical_y <= bottom
                && rect.physical_x <= other.physical_x.saturating_add(other.physical_width - 1)
                && rect.physical_y <= other.physical_y.saturating_add(other.physical_height - 1)
        };
        let xs = rect.physical_x / CELL..=right / CELL;
        let ys = rect.physical_y / CELL..=bottom / CELL;
        let index = self.rects.len();
        // Bound the number of links for screen-spanning or unusually large projections.
        if xs.clone().count().saturating_mul(ys.clone().count()) > 256 {
            if (0..index).any(overlaps) {
                return false;
            }
            self.large.push(index);
        } else {
            if self.large.iter().copied().any(overlaps) {
                return false;
            }
            let cells = xs.flat_map(|x| ys.clone().map(move |y| (x, y)));
            for key in cells.clone() {
                let mut cursor = self.cells.get(&key).copied();
                while let Some(link) = cursor {
                    let (other, next) = self.links[link];
                    if overlaps(other) {
                        return false;
                    }
                    cursor = next;
                }
            }
            for key in cells {
                let previous = self.cells.insert(key, self.links.len());
                self.links.push((index, previous));
            }
        }
        self.rects.push(rect);
        true
    }
}
