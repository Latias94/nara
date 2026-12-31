use super::{FontFace, FontFaceError};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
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
    let mut atlas = FontAtlas2d::new(
        nara_asset::allocate_anonymous_handle().map_err(|_| FontFaceError::AtlasHandle)?,
        px_size,
        (metrics.ascent - metrics.descent + metrics.leading).max(1.),
        metrics.ascent,
    )
    .with_raster_lane(nara_render_data::GlyphRasterLane::UnhintedCoverage);
    atlas.dynamic = true;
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
                page: 0,
                channel_mask: nara_render_data::GlyphChannelMask::RGBA,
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
    let instance = nara_asset_formats::font::FontInstance::new(face.clone(), []).unwrap();
    let key: nara_render_data::GlyphFontInstanceKey = instance.id().into();
    assert_eq!(key.0, *instance.id().as_bytes());
    assert_eq!(
        atlas.lane,
        nara_render_data::GlyphRasterLane::UnhintedCoverage
    );
    use nara_asset::image::SamplerDescriptor;
    use nara_render_data::GlyphRasterLane as Lane;
    let (small, bitmap) = build_font_atlas_2d(&face, 9., ['H']).unwrap();
    assert_eq!(small.lane, Lane::UnhintedCoverage);
    let h = small.glyphs[&'H'];
    let stride = bitmap.extent().width as usize;
    let start = (h.region.min.y * bitmap.extent().height as f32).round() as usize * stride
        + (h.region.min.x * stride as f32).round() as usize;
    let alpha = |x: usize, y: usize| bitmap.pixels()[4 * (start + y * stride + x) + 3];
    let rows: Vec<Vec<u8>> = (0..h.size.y as usize)
        .map(|y| (0..h.size.x as usize).map(|x| alpha(x, y)).collect())
        .collect();
    assert!(rows.iter().any(|r| r.iter().all(|&a| a > 0)), "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r[r.len() / 2] == 0 && r.iter().filter(|&&a| a > 0).count() >= 2),
        "{rows:?}"
    );
    assert!(rows.iter().flatten().any(|v| (1..255).contains(v)));
    for lane in [
        Lane::HintedCoverage,
        Lane::sdf(4., 1.).unwrap(),
        Lane::UnhintedCoverage,
    ] {
        let mut crisp = small.clone().with_raster_lane(Lane::PixelCrisp);
        assert_eq!(crisp.sampler(), SamplerDescriptor::NEAREST_CLAMP);
        assert_eq!(
            crisp.clone().with_raster_lane(lane).sampler(),
            SamplerDescriptor::LINEAR_CLAMP
        );
        crisp.sampler_override = Some(SamplerDescriptor::NEAREST_CLAMP);
        assert_eq!(
            crisp.with_raster_lane(lane).sampler(),
            SamplerDescriptor::NEAREST_CLAMP
        );
    }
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

#[cfg(test)]
mod bitmap_tests {
    use super::*;
    use nara_asset::image::SamplerDescriptor;
    use nara_asset_formats::bmfont::parse_bmfont;
    use nara_render_data::{
        BitmapFontAdapterError, GlyphChannelMask as Mask, GlyphRasterLane, Text2d, layout_text_2d,
        layout_text_2d_with_fallbacks,
    };

    fn descriptors() -> [Vec<u8>; 3] {
        let mut text = String::from(
            r#"info face="Test" size=16 unicode=1
common lineHeight=20 base=15 scaleW=64 scaleH=32 pages=2 packed=1 alphaChnl=0 redChnl=0 greenChnl=0 blueChnl=0
page id=0 file="a.png"
page id=1 file="b.png"
chars count=5
"#,
        );
        let mut xml = String::from(
            r#"<font><info face="Test" size="16" unicode="1"/>
<common lineHeight="20" base="15" scaleW="64" scaleH="32" pages="2" packed="1" alphaChnl="0" redChnl="0" greenChnl="0" blueChnl="0"/>
<pages><page id="0" file="a.png"/><page id="1" file="b.png"/></pages><chars count="5">"#,
        );
        let mut binary = b"BMF\x03".to_vec();
        let mut block = |kind: u8, data: &[u8]| {
            binary.push(kind);
            binary.extend((data.len() as u32).to_le_bytes());
            binary.extend(data);
        };
        let mut info = [0; 14].to_vec();
        info[0] = 16;
        info[2] = 4;
        info.extend(b"Test\0");
        block(1, &info);
        block(2, &[20, 0, 15, 0, 64, 0, 32, 0, 2, 0, 128, 0, 0, 0, 0]);
        block(3, b"a.png\0b.png\0");
        let mut records = Vec::new();
        for (id, page, mask) in [
            (65i32, 0, 4),
            (86, 1, 2),
            (66, 0, 1),
            (67, 1, 8),
            (-1, 1, 4),
        ] {
            text.push_str(&format!("char id={id} x=8 y=4 width=8 height=8 xoffset=-2 yoffset=3 xadvance=12 page={page} chnl={mask}\n"));
            xml.push_str(&format!(r#"<char id="{id}" x="8" y="4" width="8" height="8" xoffset="-2" yoffset="3" xadvance="12" page="{page}" chnl="{mask}"/>"#));
            records.extend(id.to_le_bytes());
            records.extend([8, 0, 4, 0, 8, 0, 8, 0, 254, 255, 3, 0, 12, 0, page, mask]);
        }
        block(4, &records);
        block(5, &[65, 0, 0, 0, 86, 0, 0, 0, 253, 255]);
        text.push_str("kernings count=1\nkerning first=65 second=86 amount=-3\n");
        xml.push_str(r#"</chars><kernings count="1"><kerning first="65" second="86" amount="-3"/></kernings></font>"#);
        [text.into_bytes(), xml.into_bytes(), binary]
    }

    #[test]
    fn bitmap_font_fidelity_across_text_xml_and_binary_v3() {
        let pages = [(); 2].map(|_| nara_asset::allocate_anonymous_handle().unwrap());
        let sampler = SamplerDescriptor::LINEAR_CLAMP;
        let atlases = descriptors().map(|bytes| {
            let mut metrics = parse_bmfont(&bytes).unwrap();
            let atlas = FontAtlas2d::from_bmfont(&metrics, &pages, sampler).unwrap();
            assert!(matches!(
                FontAtlas2d::from_bmfont(&metrics, &pages[..1], sampler),
                Err(BitmapFontAdapterError::PageCount { .. })
            ));
            use nara_asset::bmfont::{BitmapAtlasInput, BmFontChannel};
            let admit = |m: &nara_asset::bmfont::BitmapFontMetrics| {
                FontAtlas2d::from_bmfont(m, &pages, sampler)
            };
            for mask in [0, 6, 15] {
                let mut bad = metrics.clone();
                bad.glyphs.get_mut(&65).unwrap().chnl = mask;
                assert!(matches!(
                    admit(&bad),
                    Err(BitmapFontAdapterError::Channel { .. })
                ));
            }
            let mut bad = metrics.clone();
            bad.packed = false;
            bad.glyphs.get_mut(&65).unwrap().chnl = 15;
            assert_eq!(admit(&bad).unwrap().glyphs[&'A'].channel_mask, Mask::RGBA);
            bad = metrics.clone();
            bad.channels[1] = BmFontChannel::Outline;
            assert!(matches!(
                admit(&bad),
                Err(BitmapFontAdapterError::Channel { .. })
            ));
            bad = metrics.clone();
            bad.pages.swap(0, 1);
            assert_eq!(admit(&bad), Err(BitmapFontAdapterError::PageOrder));
            bad.pages[0].id = 0;
            assert_eq!(admit(&bad), Err(BitmapFontAdapterError::PageOrder));
            let first = BitmapAtlasInput::from(&metrics).glyphs.next().unwrap();
            for scalar in [Some(65), None] {
                let mut record = first;
                record.scalar = scalar;
                let mut view = BitmapAtlasInput::from(&metrics);
                view.glyphs = Box::new([record, record].into_iter());
                assert_eq!(
                    FontAtlas2d::from_bmfont(view, &pages, sampler),
                    Err(BitmapFontAdapterError::Duplicate(scalar))
                );
            }
            for zero in [true, false] {
                let mut record = first;
                if zero {
                    record.uv[2] = record.uv[0];
                } else {
                    record.bearing[1] = f32::NAN;
                }
                let mut view = BitmapAtlasInput::from(&metrics);
                view.glyphs = Box::new(std::iter::once(record));
                assert!(matches!(
                    FontAtlas2d::from_bmfont(view, &pages, sampler),
                    Err(BitmapFontAdapterError::Glyph(_))
                ));
            }
            metrics.missing_glyph.as_mut().unwrap().page = 2;
            assert!(matches!(
                FontAtlas2d::from_bmfont(&metrics, &pages, sampler),
                Err(BitmapFontAdapterError::Page { id: None, .. })
            ));
            metrics.missing_glyph = None;
            metrics.glyphs.get_mut(&65).unwrap().page = 2;
            assert!(matches!(
                FontAtlas2d::from_bmfont(&metrics, &pages, sampler),
                Err(BitmapFontAdapterError::Page { id: Some(65), .. })
            ));
            metrics.glyphs.get_mut(&65).unwrap().page = 0;
            metrics.scale_w = 0;
            assert!(matches!(
                FontAtlas2d::from_bmfont(&metrics, &pages, sampler),
                Err(BitmapFontAdapterError::Dimensions)
            ));
            atlas
        });
        assert_eq!(atlases[0], atlases[1]);
        assert_eq!(atlases[1], atlases[2]);
        let font = &atlases[0];
        assert_eq!(font.pages, pages);
        assert_eq!(font.kernings[&('A', 'V')], -3.);
        assert_eq!(font.glyphs[&'A'].bearing, Vec2::new(-2., 12.));
        let layout = layout_text_2d(&Text2d::new("AVBC!"), font);
        for (i, (mask, page, x)) in [
            (Mask::RED, 0, 2.),
            (Mask::GREEN, 1, 11.),
            (Mask::BLUE, 0, 23.),
            (Mask::ALPHA, 1, 35.),
            (Mask::RED, 1, 47.),
        ]
        .into_iter()
        .enumerate()
        {
            let g = layout.glyphs[i];
            assert_eq!(g.image, pages[page]);
            assert_eq!(g.channel_mask, mask);
            assert_eq!(g.center, Vec2::new(x, 8.));
            assert_eq!(g.lane, GlyphRasterLane::BitmapFont);
            assert_eq!(
                g.region,
                TextureRegion::new(Vec2::splat(0.125), Vec2::new(0.125, 0.25))
            );
        }
        let (fallback, _) = FontAtlas2d::bitmap_ascii().unwrap();
        assert_eq!(
            layout_text_2d_with_fallbacks(&Text2d::new("!"), font, &[&fallback]).glyphs[0].image,
            fallback.image
        );
        let crisp = font.clone().with_raster_lane(GlyphRasterLane::PixelCrisp);
        assert_eq!(
            layout_text_2d(&Text2d::new("A"), &crisp).glyphs[0].sampler,
            SamplerDescriptor::NEAREST_CLAMP
        );
    }
}
