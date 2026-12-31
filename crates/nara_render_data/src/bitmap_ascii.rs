use crate::{FontAtlas2d, GlyphMetrics2d, TextureRegion};
use nara_asset::{
    allocate_anonymous_handle,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::Vec2;

// Five columns per printable ASCII character, low bit at the top.
const COLUMNS: [[u8; 5]; 95] = [
    [0; 5],
    [0, 0, 95, 0, 0],
    [0, 7, 0, 7, 0],
    [20, 127, 20, 127, 20],
    [36, 42, 127, 42, 18],
    [35, 19, 8, 100, 98],
    [54, 73, 85, 34, 80],
    [0, 0, 7, 0, 0],
    [0, 28, 34, 65, 0],
    [0, 65, 34, 28, 0],
    [20, 8, 62, 8, 20],
    [8, 8, 62, 8, 8],
    [0, 64, 48, 0, 0],
    [8; 5],
    [0, 96, 96, 0, 0],
    [32, 16, 8, 4, 2],
    [62, 81, 73, 69, 62],
    [0, 66, 127, 64, 0],
    [98, 81, 73, 73, 70],
    [34, 65, 73, 73, 54],
    [24, 20, 18, 127, 16],
    [39, 69, 69, 69, 57],
    [60, 74, 73, 73, 48],
    [1, 113, 9, 5, 3],
    [54, 73, 73, 73, 54],
    [6, 73, 73, 41, 30],
    [0, 54, 54, 0, 0],
    [0, 64, 54, 0, 0],
    [8, 20, 34, 65, 0],
    [20; 5],
    [0, 65, 34, 20, 8],
    [2, 1, 81, 9, 6],
    [62, 65, 93, 85, 30],
    [126, 9, 9, 9, 126],
    [127, 73, 73, 73, 54],
    [62, 65, 65, 65, 34],
    [127, 65, 65, 34, 28],
    [127, 73, 73, 73, 65],
    [127, 9, 9, 9, 1],
    [62, 65, 73, 73, 122],
    [127, 8, 8, 8, 127],
    [0, 65, 127, 65, 0],
    [32, 64, 65, 63, 1],
    [127, 8, 20, 34, 65],
    [127, 64, 64, 64, 64],
    [127, 2, 12, 2, 127],
    [127, 4, 8, 16, 127],
    [62, 65, 65, 65, 62],
    [127, 9, 9, 9, 6],
    [62, 65, 81, 33, 94],
    [127, 9, 25, 41, 70],
    [38, 73, 73, 73, 50],
    [1, 1, 127, 1, 1],
    [63, 64, 64, 64, 63],
    [31, 32, 64, 32, 31],
    [63, 64, 56, 64, 63],
    [99, 20, 8, 20, 99],
    [3, 4, 120, 4, 3],
    [97, 81, 73, 69, 67],
    [0, 127, 65, 65, 0],
    [2, 4, 8, 16, 32],
    [0, 65, 65, 127, 0],
    [4, 2, 1, 2, 4],
    [64; 5],
    [0, 1, 2, 0, 0],
    [32, 84, 84, 84, 120],
    [127, 72, 68, 68, 56],
    [56, 68, 68, 68, 40],
    [56, 68, 68, 72, 127],
    [56, 84, 84, 84, 24],
    [8, 126, 9, 1, 2],
    [12, 82, 82, 82, 62],
    [127, 8, 4, 4, 120],
    [0, 68, 125, 64, 0],
    [32, 64, 68, 61, 0],
    [127, 16, 40, 68, 0],
    [0, 65, 127, 64, 0],
    [124, 4, 24, 4, 120],
    [124, 8, 4, 4, 120],
    [56, 68, 68, 68, 56],
    [124, 20, 20, 20, 8],
    [8, 20, 20, 24, 124],
    [124, 8, 4, 4, 8],
    [72, 84, 84, 84, 36],
    [4, 63, 68, 64, 32],
    [60, 64, 64, 32, 124],
    [28, 32, 64, 32, 28],
    [60, 64, 48, 64, 60],
    [68, 40, 16, 40, 68],
    [12, 80, 80, 80, 60],
    [68, 100, 84, 76, 68],
    [0, 8, 54, 65, 0],
    [0, 0, 127, 0, 0],
    [0, 65, 54, 8, 0],
    [8, 4, 8, 16, 8],
];

impl FontAtlas2d {
    /// The built-in 5 by 7 pixel font, including one pixel of advance and line padding.
    pub fn bitmap_ascii() -> Result<(Self, ImageAsset), nara_asset::AssetError> {
        let mut pixels = vec![0; 128 * 64 * 4];
        let mut glyphs = std::collections::BTreeMap::new();
        for (i, columns) in COLUMNS.iter().enumerate() {
            let (x, y) = ((i % 16) * 8, (i / 16) * 8);
            for (dx, bits) in columns.iter().enumerate() {
                for dy in 0..7 {
                    let index = ((y + dy) * 128 + x + dx) * 4;
                    if bits & (1 << dy) != 0 {
                        pixels[index..index + 4].fill(255);
                    }
                }
            }
            let size = Vec2::new(5., 7.);
            let region = TextureRegion::new(
                Vec2::new(x as f32 / 128., y as f32 / 64.),
                size / Vec2::new(128., 64.),
            );
            glyphs.insert(
                (32 + i as u8) as char,
                GlyphMetrics2d {
                    page: 0,
                    channel_mask: crate::GlyphChannelMask::RGBA,
                    region,
                    size: if i == 0 { Vec2::ZERO } else { size },
                    advance: 6.,
                    bearing: Vec2::new(0., 7.),
                },
            );
        }
        let image = ImageAsset::new(
            ImageExtent::new(128, 64),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels,
        )
        .expect("fixed RGBA bitmap dimensions");
        Ok((
            Self {
                glyphs,
                ..Self::new(allocate_anonymous_handle()?, 8., 8., 7.)
                    .with_raster_lane(crate::GlyphRasterLane::PixelCrisp)
            },
            image,
        ))
    }
}
