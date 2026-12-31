//! Axis-aligned glyph layout in local +Y-up scene coordinates.
use crate::{GlyphRasterLane, TextureRegion};
use nara_asset::{
    Handle,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_core::{Color, Vec2};
use nara_scene::spatial::Transform;
use std::collections::BTreeMap;

use nara_asset::bmfont::{BitmapAtlasInput, BitmapGlyphRecord, MAX_PAGES};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphChannelMask(u8);

impl GlyphChannelMask {
    pub const BLUE: Self = Self(1);
    pub const GREEN: Self = Self(2);
    pub const RED: Self = Self(4);
    pub const ALPHA: Self = Self(8);
    pub const RGBA: Self = Self(15);
    pub const fn from_bmfont_bits(bits: u8) -> Option<Self> {
        if matches!(bits, 1 | 2 | 4 | 8 | 15) {
            Some(Self(bits))
        } else {
            None
        }
    }
    pub const fn bits(self) -> u8 {
        self.0
    }
    pub const fn is_single_channel(self) -> bool {
        self.0.is_power_of_two()
    }
}

/// Pixel metrics at the atlas's nominal font size. Bearing points from the pen to the top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphMetrics2d {
    pub page: u8,
    pub channel_mask: GlyphChannelMask,
    pub region: TextureRegion,
    pub size: Vec2,
    pub advance: f32,
    pub bearing: Vec2,
}

/// Insert the accompanying image in `Assets<ImageAsset>` at the supplied image handle.
#[derive(Debug, Clone, PartialEq)]
pub struct FontAtlas2d {
    /// An empty list uses image as page zero.
    pub pages: Vec<Handle<ImageAsset>>,
    pub lane: GlyphRasterLane,
    pub missing_glyph: Option<GlyphMetrics2d>,
    pub kernings: BTreeMap<(char, char), f32>,
    pub image: Handle<ImageAsset>,
    /// PixelCrisp temporarily forces nearest. Other lanes honor this value.
    pub sampler_override: Option<SamplerDescriptor>,
    /// Descriptor dimensions, checked against each resident BMFont page.
    pub bitmap_dimensions: Option<[u16; 2]>,
    /// Runtime-generated pages are subject to the dynamic residency budget.
    pub dynamic: bool,
    pub px_size: f32,
    pub line_height: f32,
    pub ascent: f32,
    pub glyphs: BTreeMap<char, GlyphMetrics2d>,
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum BitmapFontAdapterError {
    #[error("expected {expected} bitmap pages, received {actual}")]
    PageCount { expected: usize, actual: usize },
    #[error("invalid bitmap font dimensions or empty page list")]
    Dimensions,
    #[error("glyph {id:?} references absent page {page}")]
    Page { id: Option<u32>, page: u8 },
    #[error("invalid rectangle or channel mask for glyph {0:?}")]
    Glyph(Option<u32>),
    #[error("invalid Unicode scalar {0}")]
    Scalar(u32),
    #[error("non-contiguous or duplicate bitmap page ID")]
    PageOrder,
    #[error("duplicate glyph {0:?}")]
    Duplicate(Option<u32>),
    #[error("unsupported bitmap channel selection {mask} for glyph {id:?}")]
    Channel { id: Option<u32>, mask: u8 },
}

impl FontAtlas2d {
    pub fn new(image: Handle<ImageAsset>, px_size: f32, line_height: f32, ascent: f32) -> Self {
        Self {
            image,
            pages: Vec::new(),
            px_size,
            line_height,
            ascent,
            sampler_override: None,
            bitmap_dimensions: None,
            dynamic: false,
            glyphs: BTreeMap::new(),
            missing_glyph: None,
            kernings: BTreeMap::new(),
            lane: GlyphRasterLane::UnhintedCoverage,
        }
    }

    #[must_use]
    pub fn with_raster_lane(mut self, lane: GlyphRasterLane) -> Self {
        self.lane = lane;
        self
    }
    pub fn sampler(&self) -> SamplerDescriptor {
        if self.lane == GlyphRasterLane::PixelCrisp {
            SamplerDescriptor::NEAREST_CLAMP
        } else {
            self.sampler_override
                .unwrap_or(SamplerDescriptor::LINEAR_CLAMP)
        }
    }

    pub fn page_image(&self, page: u8) -> Option<Handle<ImageAsset>> {
        if page == 0 {
            Some(self.pages.first().copied().unwrap_or(self.image))
        } else {
            self.pages.get(usize::from(page)).copied()
        }
    }

    /// Accepts a borrowed nara_asset_formats::bmfont::BitmapFontMetrics.
    pub fn from_bmfont<'a>(
        metrics: impl Into<BitmapAtlasInput<'a>>,
        page_images: &[Handle<ImageAsset>],
        sampler: SamplerDescriptor,
    ) -> Result<Self, BitmapFontAdapterError> {
        use BitmapFontAdapterError as Error;
        let BitmapAtlasInput {
            pages,
            dimensions,
            nominal_size: size,
            line_height: height,
            baseline,
            packed,
            channels,
            glyphs: records,
            kernings,
        } = metrics.into();
        let expected = pages.len();
        if expected > MAX_PAGES
            || pages
                .iter()
                .enumerate()
                .any(|(i, p)| usize::from(p.id) != i)
        {
            return Err(Error::PageOrder);
        }
        if expected != page_images.len() {
            return Err(Error::PageCount {
                expected,
                actual: page_images.len(),
            });
        }
        if size == 0 || height == 0 || expected == 0 || dimensions.contains(&0) {
            return Err(Error::Dimensions);
        }
        let scalar = |id| char::from_u32(id).ok_or(Error::Scalar(id));
        let mut atlas = Self::new(page_images[0], size.into(), height.into(), baseline.into())
            .with_raster_lane(GlyphRasterLane::BitmapFont);
        atlas.pages = page_images.to_vec();
        atlas.sampler_override = Some(sampler);
        atlas.bitmap_dimensions = Some(dimensions);
        for BitmapGlyphRecord {
            scalar: id,
            page,
            mask: bits,
            uv: [x, y, right, bottom],
            bearing,
            extent,
            advance,
        } in records
        {
            // Single planes must contain glyph data. RGBA is only unambiguous on
            // an unpacked page without separate or combined outline planes.
            let valid = match bits {
                15 => {
                    !packed
                        && channels.iter().all(|v| matches!(v, 0 | 3 | 4))
                        && channels.contains(&0)
                }
                1 | 2 | 4 | 8 => channels[3 - bits.trailing_zeros() as usize] == 0,
                _ => false,
            };
            if !valid || channels.iter().any(|v| *v > 4) {
                return Err(Error::Channel { id, mask: bits });
            }
            if atlas.page_image(page).is_none() {
                return Err(Error::Page { id, page });
            }
            if ![x, y, right, bottom]
                .into_iter()
                .all(|v| (0.0..=1.0).contains(&v))
                || !bearing.iter().all(|v| v.is_finite())
                || [(right - x), (bottom - y)]
                    .into_iter()
                    .zip(dimensions)
                    .zip(extent)
                    .any(|((uv, dim), px)| {
                        (uv * f32::from(dim) - f32::from(px)).abs() > 0.01
                            || (px == 0) != (uv == 0.)
                    })
                || right < x
                || bottom < y
            {
                return Err(Error::Glyph(id));
            }
            let metrics = GlyphMetrics2d {
                page,
                channel_mask: GlyphChannelMask::from_bmfont_bits(bits).ok_or(Error::Glyph(id))?,
                region: TextureRegion::new(Vec2::new(x, y), Vec2::new(right - x, bottom - y)),
                bearing: bearing.into(),
                size: extent.map(f32::from).into(),
                advance: advance.into(),
            };
            if let Some(id) = id {
                if atlas.glyphs.insert(scalar(id)?, metrics).is_some() {
                    return Err(Error::Duplicate(Some(id)));
                }
            } else if atlas.missing_glyph.replace(metrics).is_some() {
                return Err(Error::Duplicate(None));
            }
        }
        for (&(first, second), &amount) in kernings {
            atlas
                .kernings
                .insert((scalar(first)?, scalar(second)?), amount.into());
        }
        Ok(atlas)
    }

    pub fn glyph(&self, ch: char) -> Option<&GlyphMetrics2d> {
        self.glyphs
            .get(&ch)
            .or(self.missing_glyph.as_ref())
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
#[require(Transform)]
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
    pub lane: GlyphRasterLane,
    pub channel_mask: GlyphChannelMask,
    pub character: char,
    /// Resolved atlas and glyph, including replacement and missing glyphs.
    pub atlas_index: usize,
    pub glyph_id: u32,
    pub page: u8,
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
    layout.layout_with_fallbacks(text, font, fallbacks, |_| true);
    layout
}

impl TextLayout2d {
    /// Reuses the glyph allocation. Align each line about its own origin, then place the block.
    pub fn layout(&mut self, text: &Text2d, font: &FontAtlas2d) {
        self.layout_with_fallbacks(text, font, &[], |_| true);
    }

    /// Resolve exact matches on available pages before trying replacements.
    /// Pure-data callers can use the free layout functions to accept every indexed page.
    pub fn layout_with_fallbacks(
        &mut self,
        text: &Text2d,
        font: &FontAtlas2d,
        fallbacks: &[&FontAtlas2d],
        available: impl Fn(Handle<ImageAsset>) -> bool,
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
            available: &available,
            fallbacks,
            size: text.font_size,
        };
        let mut clusters = Vec::new();
        let mut resolved = Vec::new();
        let mut visual = Vec::new();
        for (paragraph, line) in text.text.split('\n').enumerate() {
            if paragraph > 0 {
                y -= step;
            }
            clusters.clear();
            resolved.clear();
            segment(
                line.trim_end_matches('\r'),
                &fonts,
                &mut clusters,
                &mut resolved,
            );
            let base = resolve_levels(&mut clusters, text.direction);
            resolve_pairs(&mut clusters, &resolved);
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
                let mut previous: Option<usize> = None;
                for &index in &visual {
                    let cluster = &row[index];
                    if let Some(prev) = previous
                        && prev.abs_diff(index) == 1
                    {
                        x += row[prev.max(index)].kern_before;
                    }
                    previous = Some(index);
                    if !cluster.space {
                        for g in &resolved[cluster.range.clone()] {
                            let m = g.metrics;
                            let size = m.size * g.scale;
                            if size.cmpgt(Vec2::ZERO).all()
                                && let Some(image) = g.atlas.page_image(m.page)
                            {
                                self.glyphs.push(PositionedGlyph2d {
                                    character: g.character,
                                    atlas_index: g.atlas_index,
                                    glyph_id: g.key.map_or(u32::MAX, u32::from),
                                    page: m.page,
                                    image,
                                    lane: g.atlas.lane,
                                    channel_mask: m.channel_mask,
                                    sampler: g.atlas.sampler(),
                                    center: Vec2::new(x + g.offset, y)
                                        + m.bearing * g.scale
                                        + size * Vec2::new(0.5, -0.5),
                                    size,
                                    region: m.region,
                                });
                            }
                        }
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
    available: &'a dyn Fn(Handle<ImageAsset>) -> bool,
    fallbacks: &'a [&'a FontAtlas2d],
    size: f32,
}

#[derive(Clone, Copy)]
struct ResolvedGlyph<'a> {
    character: char,
    key: Option<char>,
    atlas_index: usize,
    atlas: &'a FontAtlas2d,
    metrics: &'a GlyphMetrics2d,
    scale: f32,
    offset: f32,
}

impl ResolvedGlyph<'_> {
    fn kern(self, next: Self) -> f32 {
        if std::ptr::eq(self.atlas, next.atlas)
            && let Some(chars) = self.key.zip(next.key)
        {
            self.atlas.kernings.get(&chars).copied().unwrap_or_default() * self.scale
        } else {
            0.
        }
    }
}

impl<'a> FontChain<'a> {
    fn resolve(&self, ch: char) -> Option<ResolvedGlyph<'a>> {
        let lookup = |key: Option<char>| {
            std::iter::once(self.primary)
                .chain(self.fallbacks.iter().copied())
                .enumerate()
                .find_map(|(atlas_index, atlas)| {
                    let scale = self.size / atlas.px_size;
                    let metrics = match key {
                        Some(c) => atlas.glyphs.get(&c),
                        None => atlas.missing_glyph.as_ref(),
                    }?;
                    atlas
                        .page_image(metrics.page)
                        .filter(|&image| (self.available)(image))?;
                    (scale.is_finite() && scale > 0.).then_some(ResolvedGlyph {
                        character: ch,
                        atlas_index,
                        key,
                        atlas,
                        metrics,
                        scale,
                        offset: 0.,
                    })
                })
        };
        let key = if ch.is_whitespace() { ' ' } else { ch };
        lookup(Some(key)).or_else(|| {
            if extending(ch) {
                None
            } else {
                lookup(None)
                    .or_else(|| lookup(Some('\u{fffd}')))
                    .or_else(|| lookup(Some('?')))
            }
        })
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
    range: std::ops::Range<usize>,
    /// Pair adjustment at this logical boundary in visual order.
    kern_before: f32,
    width: f32,
    space: bool,
    cjk: bool,
    level: u8,
}

// Resolve each boundary once. Wrapping and placement use the same value even
// when the visual order of the two adjacent clusters is reversed.
fn resolve_pairs(clusters: &mut [Cluster<'_>], glyphs: &[ResolvedGlyph<'_>]) {
    for i in 1..clusters.len() {
        let (prev, current) = (&clusters[i - 1], &clusters[i]);
        if prev.level != current.level {
            continue;
        }
        let (left, right) = if current.level % 2 == 1 {
            (current, prev)
        } else {
            (prev, current)
        };
        let base = |g: &&ResolvedGlyph<'_>| !extending(g.character);
        let last = glyphs[left.range.clone()].iter().rfind(base);
        let first = glyphs[right.range.clone()].iter().find(base);
        if let Some((a, b)) = last.zip(first) {
            clusters[i].kern_before = a.kern(*b);
        }
    }
}

fn segment<'a>(
    line: &'a str,
    fonts: &FontChain<'a>,
    out: &mut Vec<Cluster<'a>>,
    resolved: &mut Vec<ResolvedGlyph<'a>>,
) {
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
        let begin = resolved.len();
        let (mut width, mut base) = (0., 0.);

        let mut last: Option<ResolvedGlyph> = None;
        for ch in text.chars() {
            if matches!(ch as u32, 0x200d | 0xfe00..=0xfe0f | 0xe0100..=0xe01ef) {
                continue;
            }
            let Some(mut g) = fonts.resolve(ch) else {
                continue;
            };
            if !extending(ch) {
                if let Some(prev) = last {
                    width += prev.kern(g);
                }
                base = width;
                width += g.metrics.advance * g.scale * if ch == '\t' { 4. } else { 1. };

                last = Some(g);
            }
            g.offset = base;
            resolved.push(g);
        }
        out.push(Cluster {
            text,
            range: begin..resolved.len(),
            kern_before: 0.,
            width,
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
            width += c.width + if i > 0 { c.kern_before } else { 0. };
            continue;
        }
        if ink > 0 && (ink < i || c.cjk || row[i - 1].cjk) {
            boundary = Some((ink, i));
        }
        if i > 0 {
            width += c.kern_before;
        }
        if ink > 0 && width + c.width > limit {
            if let Some(boundary) = boundary {
                return boundary;
            }
            return (i, i);
        }
        width += c.width;
        ink = i + 1;
    }
    if width > limit && ink > 0 {
        (ink, row.len())
    } else {
        (row.len(), row.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn space_and_digit_pairs_obey_the_measure() {
        let (mut f, _) = FontAtlas2d::bitmap_ascii().unwrap();
        f.kernings
            .extend([(('A', ' '), 3.), ((' ', 'V'), -1.), (('1', '2'), 3.)]);
        let mut text = Text2d {
            font_size: 8.,
            ..Text2d::new("A V")
        };
        let layout = layout_text_2d(&text, &f);
        assert_eq!(layout.max.x, 20.);
        assert_eq!(layout.glyphs[1].center.x - layout.glyphs[0].center.x, 14.);
        text.max_width = Some(12.);
        for input in ["A V", "A ", "12"] {
            text.text = input.into();
            assert_eq!(layout_text_2d(&text, &f).max.x, 6.);
        }
    }
    #[test]
    fn kerning_tracks_visual_pairs_inside_runs_and_resets_at_wraps_and_fallbacks() {
        let (mut font, _) = FontAtlas2d::bitmap_ascii().unwrap();
        let (mut fallback, _) = FontAtlas2d::bitmap_ascii().unwrap();
        let metrics = font.glyphs[&'A'];
        for ch in ['א', 'ב'] {
            font.glyphs.insert(ch, metrics);
        }
        for pair in [('A', 'V'), ('ב', 'א')] {
            font.kernings.insert(pair, -3.);
        }
        for input in ["AV", "אב", "A\u{200d}V"] {
            let text = Text2d {
                font_size: 8.,
                max_width: Some(9.),
                ..Text2d::new(input)
            };
            let layout = layout_text_2d(&text, &font);
            assert_eq!(layout.max.x, 9.);
            assert_eq!(
                layout.glyphs[1].center - layout.glyphs[0].center,
                Vec2::new(3., 0.)
            );
        }
        let mut text = Text2d {
            font_size: 8.,
            max_width: Some(8.),
            ..Text2d::new("AV")
        };
        let l = layout_text_2d(&text, &font);
        assert_eq!(l.max.x, 6.);
        assert_eq!(l.glyphs[1].center - l.glyphs[0].center, Vec2::new(0., -8.));
        text.max_width = None;
        font.glyphs.remove(&'V');
        fallback.kernings.insert(('A', 'V'), -1.);
        let l = layout_text_2d_with_fallbacks(&text, &font, &[&fallback]);
        assert_eq!(l.max.x, 12.);
        font.kernings.insert(('A', '?'), 2.);
        assert_eq!(layout_text_2d(&text, &font).max.x, 14.);
    }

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
        layout.layout_with_fallbacks(&text, &primary, &[&fallback], |_| true);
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
