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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Text2dAlign {
    #[default]
    Left,
    Center,
    Right,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

/// Layer and sort key follow sprite ordering. World Z comes from the entity's transform.
#[derive(Debug, Clone, PartialEq, nara_ecs::Component)]
#[require(Transform2d)]
pub struct Text2d {
    pub text: String,
    pub font: Option<Handle<FontAtlas2d>>,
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
    let mut layout = TextLayout2d::default();
    layout.layout(text, font);
    layout
}

impl TextLayout2d {
    /// Reuses the glyph allocation. Align each line about its own origin, then place the block.
    pub fn layout(&mut self, text: &Text2d, font: &FontAtlas2d) {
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
        let mut start = 0;
        let mut finish = |glyphs: &mut Vec<PositionedGlyph2d>, x: f32| {
            for g in &mut glyphs[start..] {
                g.center.x -= align * x;
            }
            start = glyphs.len();
            width = width.max(x);
        };
        let advance = |c| font.glyph(c).map_or(0., |m| m.advance * scale);
        for (line_idx, line) in text.text.split('\n').enumerate() {
            if line_idx > 0 {
                y -= step;
            }
            let mut x = 0.;
            let mut space = 0.;
            let mut rest = line.trim_end_matches('\r');
            while let Some(ch) = rest.chars().next() {
                if ch.is_whitespace() {
                    space += advance(' ') * if ch == '\t' { 4. } else { 1. };
                    rest = &rest[ch.len_utf8()..];
                    continue;
                }
                let (word, tail) =
                    rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len()));
                rest = tail;
                if limit.is_finite() && x + space + word.chars().map(advance).sum::<f32>() > limit {
                    if x > 0. {
                        finish(&mut self.glyphs, x);
                        y -= step;
                        x = 0.;
                    }
                    space = 0.;
                }
                x += space;
                space = 0.;
                for c in word.chars() {
                    let Some(m) = font.glyph(c) else { continue };
                    let dx = m.advance * scale;
                    if x > 0. && x + dx > limit {
                        finish(&mut self.glyphs, x);
                        x = 0.;
                        y -= step;
                    }
                    let size = m.size * scale;
                    if size.cmpgt(Vec2::ZERO).all() {
                        self.glyphs.push(PositionedGlyph2d {
                            center: Vec2::new(x, y)
                                + m.bearing * scale
                                + size * Vec2::new(0.5, -0.5),
                            size,
                            region: m.region,
                        });
                    }
                    x += dx;
                }
            }
            finish(&mut self.glyphs, (x + space).min(limit).max(x));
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

#[cfg(test)]
mod tests {
    use super::*;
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
