//! Rectangle packing for the shared lightmap and cookie atlas.

use nara_asset::image::ImageExtent;

pub type Placement = Option<(u32, [u32; 2])>;

#[derive(Clone, Copy)]
pub struct Footprint {
    pub extent: ImageExtent,
    pub layers: u32,
}

impl Footprint {
    fn texels(self) -> u64 {
        self.extent
            .pixel_count()
            .saturating_mul(u64::from(self.layers))
    }
}

// Cookie mip tails occupy the bottom or right edge of the rectangle, as in cookie_mip_rect.
pub fn cookie_footprint(extent: ImageExtent) -> ImageExtent {
    let Some(next) = extent.mip_extent(1) else {
        return extent;
    };
    if extent.width >= extent.height {
        ImageExtent::new(extent.width, extent.height.saturating_add(next.height))
    } else {
        ImageExtent::new(extent.width.saturating_add(next.width), extent.height)
    }
}

/// Chooses a rectangle shape within the array budget. Higher-priority items win admission,
/// and among layouts admitting the same items the smallest backing allocation wins.
pub fn pack(
    requests: &[Footprint],
    dimension: u32,
    layers: u32,
    texels: u64,
) -> ([u32; 3], Vec<Placement>) {
    pack_prioritized(
        requests,
        requests.len(),
        dimension,
        layers,
        texels,
        |_, _, n| n,
    )
}

/// Freeze the primary prefix's admission before considering optional textures.
/// The physical layer count must be monotonic in the logical count.
pub fn pack_prioritized(
    requests: &[Footprint],
    primary: usize,
    dimension: u32,
    layers: u32,
    texels: u64,
    physical: impl Fn(u32, u32, u32) -> u32,
) -> ([u32; 3], Vec<Placement>) {
    let primary = primary.min(requests.len());
    let baseline = &requests[..primary];
    let mut candidates = shapes(baseline, dimension, layers, texels);
    let choose = |requests: &[Footprint], shapes: &[(u32, u32)], required: &[Placement]| {
        let mut best_size = [1, 1, 0];
        let mut best = vec![None; requests.len()];
        let mut best_area = 0;
        for &(width, height) in shapes {
            let layer_area = u64::from(width) * u64::from(height);
            let limit = (texels / layer_area).min(u64::from(layers)) as u32;
            // Charge GL padding before admission, including cube avoidance.
            let mut capacity = limit;
            while capacity != 0 && physical(width, height, capacity) > limit {
                capacity -= 1;
            }
            if capacity == 0 || (layer_area > best_area && best.iter().all(Option::is_some)) {
                continue;
            }
            let mut packer = Packer {
                width,
                height,
                capacity,
                used: 0,
                free: Vec::new(),
            };
            let placements: Vec<_> = requests.iter().map(|&size| packer.place(size)).collect();
            if required
                .iter()
                .zip(&placements)
                .any(|(base, next)| base.is_some() && next.is_none())
            {
                continue;
            }
            let ordering = placements
                .iter()
                .map(Option::is_some)
                .cmp(best.iter().map(Option::is_some));
            let cost = layer_area * u64::from(physical(width, height, packer.used));
            if ordering.is_gt() || ordering.is_eq() && cost < best_area {
                best = placements;
                best_size = [width, height, packer.used];
                best_area = cost;
            }
        }
        (best_size, best)
    };
    let base = choose(baseline, &candidates, &[]);
    if primary == requests.len() {
        return base;
    }
    candidates.extend(shapes(requests, dimension, layers, texels));
    candidates.sort_unstable();
    candidates.dedup();
    choose(requests, &candidates, &base.1)
}
fn shapes(requests: &[Footprint], dimension: u32, layers: u32, texels: u64) -> Vec<(u32, u32)> {
    let fits_alone = |size: &&Footprint| {
        size.extent.width.max(size.extent.height) <= dimension
            && size.layers <= layers
            && (1..=texels).contains(&size.texels())
    };
    let Some(&first) = requests.iter().find(fits_alone) else {
        return vec![];
    };
    let (max_width, max_height, area) =
        requests
            .iter()
            .filter(fits_alone)
            .fold((0, 0, 0u64), |(width, height, area), size| {
                (
                    width.max(size.extent.width),
                    height.max(size.extent.height),
                    area.saturating_add(size.texels()),
                )
            });
    let square = area.min(texels).isqrt().clamp(1, u64::from(dimension)) as u32;
    let candidates = |start: u32, axis: fn(ImageExtent) -> u32| {
        let first = axis(first.extent);
        let mut extents = vec![
            first,
            start,
            start.saturating_add(start.div_ceil(8)).min(dimension),
            start.saturating_add(start.div_ceil(2)).min(dimension),
            square.max(first).min(dimension),
            dimension,
        ];
        // Try exact side-by-side extents for the leading requests before padding to a heuristic.
        extents.extend(
            requests
                .iter()
                .filter(fits_alone)
                .take(4)
                .scan(0u32, |sum, item| {
                    *sum = sum.saturating_add(axis(item.extent)).min(dimension);
                    Some(*sum)
                }),
        );
        extents.sort_unstable();
        extents.dedup();
        extents
    };
    let widths = candidates(max_width, |extent| extent.width);
    let heights = candidates(max_height, |extent| extent.height);
    widths
        .into_iter()
        .flat_map(|w| heights.iter().map(move |&h| (w, h)))
        .collect()
}

#[test]
fn decal_cannot_displace_probe_pages_by_changing_candidate_shapes() {
    let requests = [3584, 2560, 2560, 4096].map(|side| Footprint {
        extent: ImageExtent::new(side, side),
        layers: 1,
    });
    for gl in [false, true] {
        let physical = |w, h, n: u32| {
            if gl && n > 0 {
                n.max(2) + u32::from(w == h && n.is_multiple_of(6))
            } else {
                n
            }
        };
        let pack = |r: &[Footprint]| pack_prioritized(r, 3, 8192, 256, 32 << 20, physical);
        let base = pack(&requests[..3]);
        let full = pack(&requests);
        if !gl {
            assert!(base.1.iter().all(Option::is_some));
        }
        assert_eq!(
            base.1.iter().map(Option::is_some).collect::<Vec<_>>(),
            full.1[..3].iter().map(Option::is_some).collect::<Vec<_>>()
        );
        assert!(full.1[3].is_none());
    }
}

struct Rect {
    layer: u32,
    layers: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

struct Packer {
    width: u32,
    height: u32,
    capacity: u32,
    used: u32,
    free: Vec<Rect>,
}

impl Packer {
    fn place(&mut self, footprint: Footprint) -> Placement {
        let ImageExtent { width, height } = footprint.extent;
        let layers = footprint.layers;
        if layers == 0 || width == 0 || height == 0 || width > self.width || height > self.height {
            return None;
        }
        let best = self
            .free
            .iter()
            .enumerate()
            .filter(|(_, rect)| {
                width <= rect.width && height <= rect.height && layers <= rect.layers
            })
            .min_by_key(|(_, rect)| {
                (
                    u64::from(rect.width) * u64::from(rect.height) * u64::from(rect.layers),
                    rect.layer,
                    rect.y,
                    rect.x,
                )
            });
        let rect = if let Some((index, _)) = best {
            self.free.swap_remove(index)
        } else {
            if layers > self.capacity - self.used {
                return None;
            }
            let layer = self.used;
            self.used += layers;
            Rect {
                layer,
                layers,
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            }
        };
        let Rect {
            layer,
            layers: available,
            x,
            y,
            width: w,
            height: h,
        } = rect;
        if available > layers {
            self.free.push(Rect {
                layer: layer + layers,
                layers: available - layers,
                x,
                y,
                width: w,
                height: h,
            });
        }
        let right = w - width;
        let below = h - height;
        // Preserve the longer free dimension when splitting the unused rectangle.
        let split_vertically = u64::from(right) * u64::from(h) > u64::from(below) * u64::from(w);
        if right != 0 {
            self.free.push(Rect {
                layer,
                layers,
                x: x + width,
                y,
                width: right,
                height: if split_vertically { h } else { height },
            });
        }
        if below != 0 {
            self.free.push(Rect {
                layer,
                layers,
                x,
                y: y + height,
                width: if split_vertically { width } else { w },
                height: below,
            });
        }
        Some((layer, [x, y]))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/lightmap_packing.rs"]
mod tests;
