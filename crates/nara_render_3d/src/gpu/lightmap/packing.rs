use nara_asset::image::ImageExtent;

type Placement = Option<(u32, [u32; 2])>;

// Cookie mip tails occupy the bottom or right edge of the rectangle, as in cookie_mip_rect.
pub(super) fn cookie_footprint(extent: ImageExtent) -> ImageExtent {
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
pub(super) fn pack(
    requests: &[ImageExtent],
    dimension: u32,
    layers: u32,
    texels: u64,
) -> (wgpu::Extent3d, Vec<Placement>) {
    let mut best_size = super::array_size(1, 1, 0);
    let fits_alone = |size: &&ImageExtent| {
        size.width.max(size.height) <= dimension && (1..=texels).contains(&size.pixel_count())
    };
    let Some(&first) = requests.iter().find(fits_alone) else {
        return (best_size, vec![None; requests.len()]);
    };
    let (max_width, max_height, area) =
        requests
            .iter()
            .filter(fits_alone)
            .fold((0, 0, 0u64), |(width, height, area), size| {
                (
                    width.max(size.width),
                    height.max(size.height),
                    area.saturating_add(size.pixel_count()),
                )
            });
    let square = area.min(texels).isqrt().max(1) as u32;
    let candidates = |start: u32, first: u32| {
        let mut extents = [
            first,
            start,
            start.saturating_add(start.div_ceil(8)).min(dimension),
            start.saturating_add(start.div_ceil(2)).min(dimension),
            square.max(first).min(dimension),
            dimension,
        ];
        extents.sort_unstable();
        extents
    };
    let widths = candidates(max_width, first.width);
    let heights = candidates(max_height, first.height);
    let mut best = vec![None; requests.len()];
    let mut best_area = 0;
    for (i, width) in widths.into_iter().enumerate() {
        if i > 0 && widths[i - 1] == width {
            continue;
        }
        for (j, height) in heights.into_iter().enumerate() {
            if j > 0 && heights[j - 1] == height {
                continue;
            }
            let layer_area = u64::from(width) * u64::from(height);
            let capacity = (texels / layer_area).min(u64::from(layers)) as u32;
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
            let ordering = placements
                .iter()
                .map(Option::is_some)
                .cmp(best.iter().map(Option::is_some));
            let cost = layer_area * u64::from(packer.used);
            if ordering.is_gt() || ordering.is_eq() && cost < best_area {
                best = placements;
                best_size = super::array_size(width, height, packer.used);
                best_area = cost;
            }
        }
    }
    (best_size, best)
}

struct Rect {
    layer: u32,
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
    fn place(&mut self, size: ImageExtent) -> Placement {
        let ImageExtent { width, height } = size;
        if width == 0 || height == 0 || width > self.width || height > self.height {
            return None;
        }
        let best = self
            .free
            .iter()
            .enumerate()
            .filter(|(_, rect)| width <= rect.width && height <= rect.height)
            .min_by_key(|(_, rect)| {
                (
                    u64::from(rect.width) * u64::from(rect.height),
                    rect.layer,
                    rect.y,
                    rect.x,
                )
            });
        let rect = if let Some((index, _)) = best {
            self.free.swap_remove(index)
        } else {
            if self.used == self.capacity {
                return None;
            }
            let layer = self.used;
            self.used += 1;
            Rect {
                layer,
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            }
        };
        let Rect {
            layer,
            x,
            y,
            width: w,
            height: h,
        } = rect;
        let right = w - width;
        let below = h - height;
        // Preserve the longer free dimension when splitting the unused rectangle.
        let split_vertically = right * h > below * w;
        if right != 0 {
            self.free.push(Rect {
                layer,
                x: x + width,
                y,
                width: right,
                height: if split_vertically { h } else { height },
            });
        }
        if below != 0 {
            self.free.push(Rect {
                layer,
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
mod tests {
    use super::*;

    #[test]
    fn mixed_lightmaps_and_cookie_share_the_large_page_without_padding_each_layer() {
        let small = ImageExtent::new(512, 512);
        let requests = [
            ImageExtent::new(4096, 4096),
            small,
            small,
            cookie_footprint(small),
        ];
        let (size, regions) = pack(&requests, 8192, 256, 256 * 1024 * 1024 / 8);
        assert!(regions.iter().all(Option::is_some));
        assert_eq!(size.depth_or_array_layers, 1);
        assert!(super::super::array_bytes(size) <= 160 * 1024 * 1024);
        for (index, place) in regions.iter().enumerate() {
            let (layer, [x, y]) = place.unwrap();
            let ImageExtent { width, height } = requests[index];
            for (other, previous) in regions.iter().take(index).enumerate() {
                let (layer2, [x2, y2]) = previous.unwrap();
                let b = requests[other];
                assert!(
                    layer != layer2
                        || x + width <= x2
                        || x2 + b.width <= x
                        || y + height <= y2
                        || y2 + b.height <= y
                );
            }
        }
    }

    #[test]
    fn pack_preserves_admission_order_at_capacity() {
        let requests = [
            ImageExtent::new(8, 8),
            ImageExtent::new(4, 4),
            ImageExtent::new(4, 4),
        ];
        let (_, placements) = pack(&requests, 8, 2, 64);
        assert_eq!(placements, [Some((0, [0, 0])), None, None]);
    }
}
