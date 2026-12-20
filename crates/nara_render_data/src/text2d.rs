//! Axis-aligned glyph layout in local +Y-up scene coordinates.
use crate::TextureRegion;
use nara_asset::{
    Handle,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_core::{Color, Vec2};
use nara_scene::spatial::Transform2d;
use std::collections::BTreeMap;

/// Pixel metrics at the atlas's nominal font size. Bearing points from the pen to the top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphMetrics2d {
    pub region: TextureRegion,
    pub size: Vec2,
    pub advance: f32,
    pub bearing: Vec2,
}

/// Insert the accompanying image in Assets<ImageAsset> at the supplied image handle.
#[derive(Debug, Clone, PartialEq)]
pub struct FontAtlas2d {
    pub image: Handle<ImageAsset>,
    pub sampler: SamplerDescriptor,
    pub px_size: f32,
    pub line_height: f32,
    pub ascent: f32,
    pub glyphs: BTreeMap<char, GlyphMetrics2d>,
}

impl FontAtlas2d {
    pub fn glyph(&self, ch: char) -> Option<&GlyphMetrics2d> {
        self.glyphs
            .get(&ch)
            .or_else(|| self.glyphs.get(&'\u{fffd}'))
            .or_else(|| self.glyphs.get(&'?'))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Text2dAlign {
    #[default]
    Left,
    Center,
    Right,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Text2dAnchor {
    #[default]
    BaselineLeft,
    TopLeft,
    TopCenter,
    TopRight,
    Center,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Text2dDirection {
    #[default]
    Auto,
    Ltr,
    Rtl,
}

/// Layer and sort key follow sprite ordering. World Z comes from the entity's transform.
#[derive(Debug, Clone, PartialEq, nara_ecs::Component)]
#[require(Transform2d)]
pub struct Text2d {
    pub text: String,
    pub font: Option<Handle<FontAtlas2d>>,
    pub fallback_fonts: Vec<Handle<FontAtlas2d>>,
    pub direction: Text2dDirection,
    pub font_size: f32,
    pub color: Color,
    pub align: Text2dAlign,
    pub anchor: Text2dAnchor,
    /// Multiplier for the distance between consecutive baselines.
    pub line_spacing: f32,
    pub max_width: Option<f32>,
    pub layer: i32,
    pub sort_key: i32,
}
impl Text2d {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            font: None,
            fallback_fonts: Vec::new(),
            direction: Text2dDirection::Auto,
            font_size: 16.,
            color: Color::WHITE,
            align: Text2dAlign::Left,
            anchor: Text2dAnchor::BaselineLeft,
            line_spacing: 1.,
            max_width: None,
            layer: 0,
            sort_key: 0,
        }
    }
}
impl Default for Text2d {
    fn default() -> Self {
        Self::new(String::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionedGlyph2d {
    pub character: char,
    pub image: Handle<ImageAsset>,
    pub sampler: SamplerDescriptor,
    pub center: Vec2,
    pub size: Vec2,
    pub region: TextureRegion,
}

/// Logical line bounds include spaces and blank lines. Ink can overhang the line box.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TextLayout2d {
    pub min: Vec2,
    pub max: Vec2,
    pub glyphs: Vec<PositionedGlyph2d>,
}

pub fn layout_text_2d(text: &Text2d, font: &FontAtlas2d) -> TextLayout2d {
    layout_text_2d_with_fallbacks(text, font, &[])
}

/// Supply resident fallbacks in handle order. Missing scalars use replacement
/// glyphs only after every atlas has been checked for an exact match.
pub fn layout_text_2d_with_fallbacks(
    text: &Text2d,
    font: &FontAtlas2d,
    fallbacks: &[&FontAtlas2d],
) -> TextLayout2d {
    let mut layout = TextLayout2d::default();
    layout.layout_with_fallbacks(text, font, fallbacks);
    layout
}

impl TextLayout2d {
    /// Reuses the glyph allocation. Align each line about its own origin, then place the block.
    pub fn layout(&mut self, text: &Text2d, font: &FontAtlas2d) {
        self.layout_with_fallbacks(text, font, &[]);
    }

    pub fn layout_with_fallbacks(
        &mut self,
        text: &Text2d,
        font: &FontAtlas2d,
        fallbacks: &[&FontAtlas2d],
    ) {
        self.glyphs.clear();
        self.min = Vec2::ZERO;
        self.max = Vec2::ZERO;
        let scale = text.font_size / font.px_size;
        if text.text.is_empty() || !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let height = font.line_height * scale;
        let ascent = font.ascent * scale;
        let step = height
            * if text.line_spacing.is_finite() && text.line_spacing > 0. {
                text.line_spacing
            } else {
                1.
            };
        let limit = text.max_width.filter(|w| *w > 0.).unwrap_or(f32::INFINITY);
        let align = match text.align {
            Text2dAlign::Left => 0.,
            Text2dAlign::Center => 0.5,
            Text2dAlign::Right => 1.,
        };
        let mut width = 0f32;
        let mut y = 0.;
        let fonts = FontChain {
            primary: font,
            fallbacks,
            size: text.font_size,
        };
        let mut clusters = Vec::new();
        let mut visual = Vec::new();
        for (paragraph, line) in text.text.split('\n').enumerate() {
            if paragraph > 0 {
                y -= step;
            }
            clusters.clear();
            segment(line.trim_end_matches('\r'), &fonts, &mut clusters);
            let base = resolve_levels(&mut clusters, text.direction);
            let mut rest = clusters.as_slice();
            while !rest.is_empty() {
                let (end, next) = wrap(rest, limit);
                let row = &rest[..end];
                visual.clear();
                visual.extend(0..row.len());
                // UAX #9 L1/L2 for implicit runs. Restore trailing whitespace
                // to the paragraph level before reversing nested level ranges.
                let tail = row.iter().rposition(|c| !c.space).map_or(0, |i| i + 1);
                for level in [2, 1] {
                    let high = |i: usize| (if i >= tail { base } else { row[i].level }) >= level;
                    let mut i = 0;
                    while i < visual.len() {
                        if !high(visual[i]) {
                            i += 1;
                            continue;
                        }
                        let start = i;
                        while i < visual.len() && high(visual[i]) {
                            i += 1;
                        }
                        visual[start..i].reverse();
                    }
                }
                let start = self.glyphs.len();
                let mut x = 0.;
                for &index in &visual {
                    let cluster = &row[index];
                    if !cluster.space {
                        fonts.visit(cluster.text, |character, atlas, m, scale, offset| {
                            let size = m.size * scale;
                            if size.cmpgt(Vec2::ZERO).all() {
                                self.glyphs.push(PositionedGlyph2d {
                                    character,
                                    image: atlas.image,
                                    sampler: atlas.sampler,
                                    center: Vec2::new(x + offset, y)
                                        + m.bearing * scale
                                        + size * Vec2::new(0.5, -0.5),
                                    size,
                                    region: m.region,
                                });
                            }
                        });
                    }
                    x += cluster.width;
                }
                for glyph in &mut self.glyphs[start..] {
                    glyph.center.x -= align * x;
                }
                width = width.max(x);
                rest = &rest[next..];
                if !rest.is_empty() {
                    y -= step;
                }
            }
        }
        use Text2dAnchor::*;
        let h = height - y;
        let left = match text.anchor {
            TopCenter | Center | BottomCenter => -width * 0.5,
            TopRight | BottomRight => -width,
            _ => 0.,
        };
        let top = match text.anchor {
            BaselineLeft => ascent,
            Center => h * 0.5,
            BottomLeft | BottomCenter | BottomRight => h,
            _ => 0.,
        };
        self.min = Vec2::new(left, top - h);
        self.max = Vec2::new(left + width, top);
        let shift = Vec2::new(left + width * align, top - ascent);
        for g in &mut self.glyphs {
            g.center += shift;
        }
    }
}

struct FontChain<'a> {
    primary: &'a FontAtlas2d,
    fallbacks: &'a [&'a FontAtlas2d],
    size: f32,
}

impl FontChain<'_> {
    fn visit(
        &self,
        cluster: &str,
        mut emit: impl FnMut(char, &FontAtlas2d, &GlyphMetrics2d, f32, f32),
    ) -> f32 {
        let mut pen = 0.;
        let mut base = 0.;
        for ch in cluster.chars() {
            if matches!(ch as u32, 0x200d | 0xfe00..=0xfe0f | 0xe0100..=0xe01ef) {
                continue;
            }
            let mark = extending(ch);
            let lookup = |c: char| {
                std::iter::once(self.primary)
                    .chain(self.fallbacks.iter().copied())
                    .find_map(|atlas| {
                        let scale = self.size / atlas.px_size;
                        let glyph = atlas.glyphs.get(&c)?;
                        (scale.is_finite() && scale > 0.).then_some((atlas, glyph, scale))
                    })
            };
            let key = if ch.is_whitespace() { ' ' } else { ch };
            let Some((atlas, glyph, scale)) = lookup(key).or_else(|| {
                if mark {
                    None
                } else {
                    lookup('\u{fffd}').or_else(|| lookup('?'))
                }
            }) else {
                continue;
            };
            if !mark {
                base = pen;
                pen += glyph.advance * scale * if ch == '\t' { 4. } else { 1. };
            }
            emit(ch, atlas, glyph, scale, base);
        }
        pen
    }
}

fn extending(ch: char) -> bool {
    matches!(ch as u32, 0x300..=0x36f | 0x591..=0x5bd | 0x5bf | 0x5c1..=0x5c2
        | 0x610..=0x61a | 0x64b..=0x65f | 0x670 | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff
        | 0x20d0..=0x20ff | 0x3099..=0x309a | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f
        | 0x1f3fb..=0x1f3ff | 0xe0100..=0xe01ef)
}

struct Cluster<'a> {
    text: &'a str,
    width: f32,
    space: bool,
    cjk: bool,
    level: u8,
}

fn segment<'a>(line: &'a str, fonts: &FontChain<'_>, out: &mut Vec<Cluster<'a>>) {
    let mut chars = line.char_indices().peekable();
    while let Some((start, first)) = chars.next() {
        let mut join = false;
        while let Some(&(_, ch)) = chars.peek() {
            if !join && ch != '\u{200d}' && !extending(ch) {
                break;
            }
            join = ch == '\u{200d}';
            chars.next();
        }
        let end = chars.peek().map_or(line.len(), |&(i, _)| i);
        let text = &line[start..end];
        out.push(Cluster {
            text,
            width: fonts.visit(text, |_, _, _, _, _| {}),
            space: first.is_whitespace(),
            cjk: matches!(first as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0xac00..=0xd7af
                | 0xf900..=0xfaff | 0x20000..=0x323af),
            level: 0,
        });
    }
}

// Strong L/R, decimal runs and intervening neutrals. This atlas layout does
// not implement explicit embeddings, isolates, or contextual Arabic shaping.
fn resolve_levels(row: &mut [Cluster<'_>], direction: Text2dDirection) -> u8 {
    let strong = |c: &Cluster<'_>| {
        let ch = c.text.chars().next()?;
        ch.is_alphabetic().then_some(u8::from(matches!(ch as u32,
            0x590..=0x8ff | 0xfb1d..=0xfdff | 0xfe70..=0xfefc)))
    };
    let base = match direction {
        Text2dDirection::Auto => row.iter().find_map(strong).unwrap_or(0),
        Text2dDirection::Ltr => 0,
        Text2dDirection::Rtl => 1,
    };
    let mut previous = base;
    let mut pending = 0;
    for i in 0..row.len() {
        let number = row[i].text.starts_with(char::is_numeric);
        let Some(dir) = strong(&row[i]).or_else(|| number.then_some(previous)) else {
            continue;
        };
        let neutral = if previous == dir { dir } else { base };
        for c in &mut row[pending..i] {
            c.level = if neutral == 0 && base == 1 {
                2
            } else {
                neutral
            };
        }
        row[i].level = if number && dir == 1 || dir == 0 && base == 1 {
            2
        } else {
            dir
        };
        previous = dir;
        pending = i + 1;
    }
    for c in &mut row[pending..] {
        c.level = base;
    }
    base
}

// Return the visible prefix and the next line start. Break oversized words
// only at cluster boundaries, preserving the existing hard-wrap behavior.
fn wrap(row: &[Cluster<'_>], limit: f32) -> (usize, usize) {
    let mut width = 0.;
    let mut boundary = None;
    let mut ink = 0;
    for (i, c) in row.iter().enumerate() {
        if c.space {
            width += c.width;
            continue;
        }
        if ink > 0 && (ink < i || c.cjk || row[i - 1].cjk) {
            boundary = Some((ink, i));
        }
        if ink > 0 && width + c.width > limit {
            if let Some(boundary) = boundary {
                return boundary;
            }
            // A number wider than the measure overhangs as a unit.
            if !c.text.starts_with(char::is_numeric)
                || !row[i - 1].text.starts_with(char::is_numeric)
            {
                return (i, i);
            }
        }
        width += c.width;
        ink = i + 1;
    }
    (row.len(), row.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_precedes_replacement_and_wraps_cjk_by_cluster() {
        let (primary, _) = FontAtlas2d::bitmap_ascii().unwrap();
        let (mut fallback, _) = FontAtlas2d::bitmap_ascii().unwrap();
        let metrics = primary.glyphs[&'X'];
        fallback.glyphs.clear();
        for ch in "中文日本語\u{301}".chars() {
            fallback.glyphs.insert(ch, metrics);
        }
        let mut text = Text2d::new("A中文日本語e\u{301}Z");
        text.font_size = 8.;
        text.max_width = Some(12.);
        let mut layout = TextLayout2d::default();
        layout.layout_with_fallbacks(&text, &primary, &[&fallback]);
        let g = &layout.glyphs;
        assert_eq!(g.len(), 9);
        assert_eq!(g[0].image, primary.image);
        assert!(g[1..6].iter().all(|glyph| glyph.image == fallback.image));
        assert_eq!(g[6].image, primary.image);
        assert_eq!(g[7].image, fallback.image);
        assert_eq!(g[6].center, g[7].center);
        assert_eq!(g[0].center.y, g[1].center.y);
        assert_eq!(g[2].center.y, g[1].center.y - 8.);
        assert_eq!(g[8].center.y, g[6].center.y);
        assert_eq!(layout.max.x, 12.);
    }

    #[test]
    fn bidi_levels_preserve_latin_and_decimal_subruns() {
        let (mut font, _) = FontAtlas2d::bitmap_ascii().unwrap();
        let metrics = font.glyphs[&'X'];
        for ch in "中文日本語שלוםمرحبا٢٠٢٦\u{301}".chars() {
            font.glyphs.insert(ch, metrics);
        }
        let visual = |input: &str, direction| {
            let mut text = Text2d::new(input);
            text.direction = direction;
            layout_text_2d(&text, &font)
                .glyphs
                .iter()
                .map(|g| g.character)
                .collect::<String>()
        };
        use Text2dDirection::*;
        assert_eq!(
            visual("中文日本語 e\u{301} שלום 2026", Auto),
            "中文日本語e\u{301}2026םולש"
        );
        assert_eq!(visual("שלום Rust 2026", Auto), "Rust2026םולש");
        assert_eq!(visual("مرحبا ٢٠٢٦", Rtl), "٢٠٢٦ابحرم");
        assert_eq!(visual("שלום 2026 Rust", Ltr), "2026םולשRust");
    }

    #[test]
    fn selectors_and_joiners_stay_inside_their_cluster() {
        let (font, _) = FontAtlas2d::bitmap_ascii().unwrap();
        let mut text = Text2d::new("日A\u{fe0f}\u{200d}B 文2026");
        text.font_size = 8.;
        text.max_width = Some(24.);
        let glyphs = layout_text_2d(&text, &font).glyphs;
        assert_eq!(glyphs.len(), 8);
        assert_eq!(glyphs[1].center.y, glyphs[2].center.y);
        assert!(glyphs[4..].iter().all(|g| g.center.y == glyphs[4].center.y));
        assert!(glyphs[4].center.y < glyphs[3].center.y);
    }

    #[test]
    fn multiline_wrapping_anchors_and_missing_scalars() {
        let (font, _) = FontAtlas2d::bitmap_ascii().unwrap();
        assert_eq!(font.glyphs.len(), 95);
        let mut text = Text2d::new("AB C\r\n\n🦀");
        text.font_size = 8.;
        text.max_width = Some(18.);
        text.anchor = Text2dAnchor::TopLeft;
        for (align, x) in [
            (Text2dAlign::Left, 2.5),
            (Text2dAlign::Center, 5.5),
            (Text2dAlign::Right, 8.5),
        ] {
            text.align = align;
            let l = layout_text_2d(&text, &font);
            assert_eq!(l.glyphs.len(), 4);
            assert_eq!(l.min, Vec2::new(0., -32.));
            assert_eq!(l.max, Vec2::new(12., 0.));
            assert_eq!(l.glyphs[2].center, Vec2::new(x, -11.5));
            assert_eq!(l.glyphs[3].center.y, -27.5);
            assert_eq!(l.glyphs[3].region, font.glyphs[&'?'].region);
        }
        text.text = "abcd".into();
        text.anchor = Text2dAnchor::Center;
        text.line_spacing = 1.5;
        let l = layout_text_2d(&text, &font);
        assert_eq!(l.min, Vec2::new(-9., -10.));
        assert_eq!(l.max, -l.min);
        text.anchor = Text2dAnchor::BaselineLeft;
        assert_eq!(layout_text_2d(&text, &font).max.y, 7.);
        text.text.clear();
        assert!(layout_text_2d(&text, &font).glyphs.is_empty());
    }
}
