use super::{Sprite, TextureRegion};
use nara_core::Vec2;
use nara_render_core::image::ImageExtent;

/// Controls how a sprite's texture fits its local size.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum SpriteScaleMode {
    #[default]
    Stretch,
    /// Preserves the borders of a textured sprite while stretching its center and edges.
    /// Uses stretch until the source image is available.
    Sliced(NineSlice),
}

/// Nine-slice borders measured in pixels of the source image or atlas region.
///
/// Each border keeps one local unit per source pixel. Opposite borders shrink proportionally
/// when they exceed the source region or the sprite's local size. Flips mirror both the border
/// widths and their texture coordinates. Negative and non-finite values are treated as zero.
/// When the source center collapses, any remaining destination center samples the join.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct NineSlice {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

impl NineSlice {
    #[must_use]
    pub const fn new(left: f32, right: f32, top: f32, bottom: f32) -> Self {
        Self {
            left,
            right,
            top,
            bottom,
        }
        .nonnegative()
    }

    pub(crate) const fn nonnegative(self) -> Self {
        const fn border(value: f32) -> f32 {
            if value.is_finite() && value > 0.0 {
                value
            } else {
                0.0
            }
        }

        Self {
            left: border(self.left),
            right: border(self.right),
            top: border(self.top),
            bottom: border(self.bottom),
        }
    }
}

pub(crate) struct SliceAxis {
    /// Normalized positions along the original quad, increasing rightward or downward.
    pub(crate) positions: [f32; 4],
    pub(crate) uvs: [f32; 4],
}

impl SliceAxis {
    fn sample(&self, point: f32) -> f32 {
        for i in 0..3 {
            let (start, end) = (self.positions[i], self.positions[i + 1]);
            if point < end && start < end {
                let t = (point - start) / (end - start);
                return self.uvs[i] + (self.uvs[i + 1] - self.uvs[i]) * t;
            }
        }
        self.uvs[3]
    }

    pub(crate) fn new(borders: [f32; 2], pixels: u32, size: f32, uv: [f32; 2]) -> Self {
        let [start, span] = uv.map(f64::from);
        let source_size = span.abs() * f64::from(pixels);
        let destination_size = f64::from(size.abs());
        let [first, last] = borders.map(f64::from);
        let borders = if span < 0.0 {
            [last, first]
        } else {
            [first, last]
        };
        let source = split_axis(borders, source_size);
        let destination = split_axis([source[1], source_size - source[2]], destination_size);

        Self {
            positions: destination.map(|point| (2.0 * (point / destination_size) - 1.0) as f32),
            uvs: source.map(|point| (start + span * (point / source_size)) as f32),
        }
    }
}

fn split_axis([first, last]: [f64; 2], length: f64) -> [f64; 4] {
    let sum = first + last;
    if sum >= length {
        let middle = length * (first / sum);
        [0.0, middle, middle, length]
    } else {
        [0.0, first, length - last, length]
    }
}

impl Sprite {
    /// Maps a point on the visible quad (top left -1,-1 to bottom right 1,1) to image UVs.
    #[must_use]
    pub fn texture_uv_at(&self, point: Vec2, extent: ImageExtent) -> Vec2 {
        let region = self.texture_region.unwrap_or(TextureRegion::FULL);
        let mut start = region.min;
        let mut span = region.size;
        if self.flip_x {
            start.x += span.x;
            span.x = -span.x;
        }
        if self.flip_y {
            start.y += span.y;
            span.y = -span.y;
        }
        let size = self.visible_size();
        let point = point.clamp(Vec2::NEG_ONE, Vec2::ONE);
        if let SpriteScaleMode::Sliced(borders) = self.scale_mode
            && region.is_valid_uv()
            && extent.width > 0
            && extent.height > 0
            && size.is_finite()
            && size.cmpne(Vec2::ZERO).all()
        {
            let b = borders.nonnegative();
            let x = SliceAxis::new([b.left, b.right], extent.width, size.x, [start.x, span.x]);
            let y = SliceAxis::new([b.top, b.bottom], extent.height, size.y, [start.y, span.y]);
            return Vec2::new(x.sample(point.x), y.sample(point.y));
        }
        start + (point + Vec2::ONE) * 0.5 * span
    }
}
