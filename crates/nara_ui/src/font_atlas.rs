use super::{FontFace, FontFaceError};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor};
use nara_core::Vec2;
use nara_render_data::{FontAtlas2d, GlyphMetrics2d, TextureRegion};
use skrifa::{
    FontRef, MetadataProvider,
    instance::{LocationRef, Size},
    outline::{DrawSettings, OutlinePen},
};

const LIMIT: usize = 4096;

/// Rasterize unhinted outlines at the face's default variation coordinates.
/// Insert the image with `images.insert(atlas.image, image)` before adding the atlas asset.
/// Missing characters use the replacement character, question mark or the face's .notdef.
pub fn build_font_atlas_2d(
    face: &FontFace,
    px_size: f32,
    chars: impl IntoIterator<Item = char>,
) -> Result<(FontAtlas2d, ImageAsset), FontFaceError> {
    use FontFaceError::{InvalidAtlasSize, Malformed};
    if !px_size.is_finite() || !(1.0..=LIMIT as f32).contains(&px_size) {
        return Err(InvalidAtlasSize);
    }
    let font = FontRef::from_index(&face.bytes, face.face_index).map_err(|_| Malformed)?;
    let size = Size::new(px_size);
    let loc = LocationRef::default();
    let metrics = font.metrics(size, loc);
    let glyphs = font.glyph_metrics(size, loc);
    let map = font.charmap();
    let outlines = font.outline_glyphs();
    let mut atlas = FontAtlas2d {
        image: nara_asset::allocate_anonymous_handle().map_err(|_| FontFaceError::AtlasHandle)?,
        px_size,
        ascent: metrics.ascent,
        line_height: (metrics.ascent - metrics.descent + metrics.leading).max(1.),
        sampler: SamplerDescriptor::LINEAR_CLAMP,
        glyphs: Default::default(),
    };
    let mut pixels = Vec::new();
    let (mut x, mut y, mut bottom) = (1, 1, 1);
    let stride = (px_size.ceil() as usize * 16)
        .next_power_of_two()
        .clamp(64, LIMIT);
    let mut pen = Pen::default();
    for ch in ['\u{fffd}', ' '].into_iter().chain(chars) {
        if atlas.glyphs.contains_key(&ch) || ch.is_control() {
            continue;
        }
        let id = if ch == '\u{fffd}' {
            map.map(ch).or_else(|| map.map('?')).unwrap_or_default()
        } else if let Some(id) = map.map(ch) {
            id
        } else {
            continue;
        };
        pen.edges.clear();
        outlines
            .get(id)
            .ok_or(Malformed)?
            .draw(DrawSettings::unhinted(size, loc), &mut pen)
            .map_err(|_| Malformed)?;
        let (mut min, mut max) = (Vec2::splat(f32::INFINITY), Vec2::splat(f32::NEG_INFINITY));
        for &[a, b] in &pen.edges {
            min = min.min(a).min(b);
            max = max.max(a).max(b);
        }
        if pen.edges.is_empty() {
            min = Vec2::ZERO;
            max = Vec2::ZERO;
        }
        min = min.floor();
        max = max.ceil();
        let extent = max - min;
        if !extent.is_finite() || extent.max_element() > (LIMIT - 2) as f32 {
            return Err(InvalidAtlasSize);
        }
        let (w, h) = (extent.x as usize, extent.y as usize);
        if w + 2 > stride {
            return Err(InvalidAtlasSize);
        }
        if x + w + 1 > stride {
            x = 1;
            y = bottom + 1;
        }
        bottom = bottom.max(y + h + 1);
        if bottom > LIMIT {
            return Err(InvalidAtlasSize);
        }
        let old = pixels.len();
        pixels.resize(stride * bottom * 4, 255);
        for p in pixels[old..].as_chunks_mut::<4>().0 {
            p[3] = 0;
        }
        pen.rasterize(
            Vec2::new(min.x, max.y),
            w,
            h,
            &mut pixels[(y * stride + x) * 4..],
            stride,
        );
        atlas.glyphs.insert(
            ch,
            GlyphMetrics2d {
                advance: glyphs.advance_width(id).ok_or(Malformed)?,
                bearing: Vec2::new(min.x, max.y),
                size: extent,
                region: TextureRegion::new(Vec2::new(x as f32, y as f32), extent),
            },
        );
        x += w + 2;
    }
    let dimensions = Vec2::new(stride as f32, bottom as f32);
    for g in atlas.glyphs.values_mut() {
        g.region.min /= dimensions;
        g.region.size /= dimensions;
    }
    let image = ImageAsset::new(
        ImageExtent::new(stride as u32, bottom as u32),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )
    .map_err(|_| InvalidAtlasSize)?;
    Ok((atlas, image))
}

#[derive(Default)]
struct Pen {
    start: Vec2,
    last: Vec2,
    edges: Vec<[Vec2; 2]>,
}
impl Pen {
    // Subdivide until the control polygon is within a fraction of a pixel of the chord.
    fn cubic(&mut self, b: Vec2, c: Vec2, d: Vec2, depth: u8) {
        let a = self.last;
        let error = (a - 2. * b + c).abs().max((b - 2. * c + d).abs());
        if depth == 10 || error.max_element() <= 0.125 {
            self.line_to(d.x, d.y);
            return;
        }
        let ab = (a + b) * 0.5;
        let bc = (b + c) * 0.5;
        let cd = (c + d) * 0.5;
        let abc = (ab + bc) * 0.5;
        let bcd = (bc + cd) * 0.5;
        self.cubic(ab, abc, (abc + bcd) * 0.5, depth + 1);
        self.cubic(bcd, cd, d, depth + 1);
    }
    // Four vertical samples per row with analytic horizontal coverage and nonzero winding.
    fn rasterize(&self, origin: Vec2, w: usize, h: usize, pixels: &mut [u8], stride: usize) {
        let mut hits = Vec::new();
        let mut coverage = vec![0f32; w];
        for row in 0..h {
            coverage.fill(0.);
            for sample in 0..4 {
                let y = origin.y - row as f32 - (sample as f32 + 0.5) * 0.25;
                hits.clear();
                for &[a, b] in &self.edges {
                    if (a.y > y) != (b.y > y) {
                        let x = a.x + (b.x - a.x) * ((y - a.y) / (b.y - a.y)) - origin.x;
                        hits.push((x.clamp(0., w as f32), if a.y > b.y { 1 } else { -1 }));
                    }
                }
                hits.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                let mut winding = 0;
                let mut left = 0f32;
                for &(right, dir) in &hits {
                    if winding != 0 {
                        for (i, amount) in coverage
                            .iter_mut()
                            .enumerate()
                            .take(right.ceil() as usize)
                            .skip(left as usize)
                        {
                            *amount += right.min(i as f32 + 1.) - left.max(i as f32);
                        }
                    }
                    winding += dir;
                    left = right;
                }
            }
            for (i, &alpha) in coverage.iter().enumerate() {
                pixels[(row * stride + i) * 4 + 3] = (alpha * 63.75).round() as u8;
            }
        }
    }
}
impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.start = Vec2::new(x, y);
        self.last = self.start;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let next = Vec2::new(x, y);
        self.edges.push([self.last, next]);
        self.last = next;
    }
    fn quad_to(&mut self, x: f32, y: f32, u: f32, v: f32) {
        let c = Vec2::new(x, y);
        let end = Vec2::new(u, v);
        self.cubic(self.last.lerp(c, 2. / 3.), end.lerp(c, 2. / 3.), end, 0);
    }
    fn curve_to(&mut self, x: f32, y: f32, u: f32, v: f32, s: f32, t: f32) {
        self.cubic(Vec2::new(x, y), Vec2::new(u, v), Vec2::new(s, t), 0);
    }
    fn close(&mut self) {
        self.line_to(self.start.x, self.start.y);
    }
}

#[test]
fn rasterizes_embedded_face_with_coverage_and_padding() {
    let face =
        FontFace::from_bytes(include_bytes!("../assets/FiraSans-Regular.ttf").to_vec(), 0).unwrap();
    let (atlas, image) = build_font_atlas_2d(&face, 24., "Hello O".chars()).unwrap();
    let h = atlas.glyphs[&'H'];
    assert!(h.advance > 0. && h.size.y > 10. && h.region.is_valid_uv());
    assert!(atlas.glyphs[&' '].advance > 0.);
    let pixels = image.pixels();
    assert_eq!(pixels[3], 0);
    assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && p[3] < 255)
    );
    assert!(build_font_atlas_2d(&face, f32::NAN, ['x']).is_err());
}

#[test]
fn rasterizes_cff_outlines_and_reuses_missing_glyph() {
    let face = FontFace::from_bytes(
        include_bytes!("../tests/fixtures/NotoSansSC-Callsign.otf").to_vec(),
        0,
    )
    .unwrap();
    let (font, image) = build_font_atlas_2d(&face, 32., "航路航".chars()).unwrap();
    assert_ne!(font.glyphs[&'航'].region, font.glyphs[&'路'].region);
    assert!(image.pixels().as_chunks::<4>().0.iter().any(|p| p[3] > 128));
    assert_eq!(font.glyph('🦀'), font.glyph('�'));
}
