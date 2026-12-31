//! AngelCode BMFont metrics. Page images are resolved separately by the asset owner.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

#[path = "bmfont/binary.rs"]
mod binary;
#[path = "bmfont/text.rs"]
mod text;

pub const MAX_PAGES: usize = 64;
pub const MAX_GLYPHS: usize = 131_072;
pub const MAX_KERNINGS: usize = 1_048_576;
pub const MAX_BMFONT_BYTES: usize = 96 * 1024 * 1024;
const MAX_STRING: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BmFontError {
    Malformed,
    UnsupportedEncoding,
    Field(&'static str),
    Limit(&'static str),
    Duplicate(&'static str),
    Count,
    InvalidScalar(u32),
    Bounds(u32),
}

impl std::error::Error for BmFontError {}

impl std::fmt::Display for BmFontError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed => f.write_str("invalid BMFont structure or encoding"),
            Self::UnsupportedEncoding => f.write_str("BMFont requires Unicode character IDs"),
            Self::Field(key) => write!(f, "missing or invalid BMFont field {key}"),
            Self::Limit(key) => write!(f, "BMFont limit exceeded for {key}"),
            Self::Duplicate(key) => write!(f, "duplicate BMFont {key}"),
            Self::Count => f.write_str("BMFont record count mismatch"),
            Self::InvalidScalar(id) => write!(f, "invalid Unicode scalar {id:#x}"),
            Self::Bounds(id) => write!(f, "glyph {id} extends outside its bitmap page"),
        }
    }
}

use BmFontError as Error;
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BmFontChannel {
    Glyph,
    Outline,
    GlyphAndOutline,
    Zero,
    One,
}

impl TryFrom<u8> for BmFontChannel {
    type Error = BmFontError;
    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Glyph),
            1 => Ok(Self::Outline),
            2 => Ok(Self::GlyphAndOutline),
            3 => Ok(Self::Zero),
            4 => Ok(Self::One),
            _ => Err(Error::Field("channel")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BmFontPage {
    pub id: u8,
    pub file: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BmFontGlyph {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub xoffset: i16,
    pub yoffset: i16,
    pub xadvance: i16,
    pub page: u8,
    /// BMFont bitmask, blue = 1, green = 2, red = 4, alpha = 8.
    pub chnl: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapFontMetrics {
    pub face_name: String,
    pub nominal_size: u16,
    pub line_height: u16,
    pub baseline: u16,
    pub scale_w: u16,
    pub scale_h: u16,
    pub packed: bool,
    /// Alpha, red, green, blue in descriptor order.
    pub channels: [BmFontChannel; 4],
    /// Indexed by contiguous page ID.
    pub pages: Vec<BmFontPage>,
    /// AngelCode's default glyph (ID -1), separate from Unicode scalars.
    pub missing_glyph: Option<BmFontGlyph>,
    pub glyphs: BTreeMap<u32, BmFontGlyph>,
    pub kernings: BTreeMap<(u32, u32), i16>,
}

/// Parses UTF-8 text or XML (optional BOM), or a binary v3 descriptor.
pub fn parse_bmfont(bytes: &[u8]) -> Result<BitmapFontMetrics> {
    if bytes.len() > MAX_BMFONT_BYTES {
        return Err(Error::Limit("input bytes"));
    }
    if bytes.starts_with(b"BMF") {
        return binary::parse(bytes);
    }
    let input = std::str::from_utf8(bytes).map_err(|_| Error::Malformed)?;
    text::parse(input.strip_prefix('\u{feff}').unwrap_or(input))
}

impl BitmapFontMetrics {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        parse_bmfont(bytes)
    }

    pub fn glyph_bearing_y_up(&self, glyph: &BmFontGlyph) -> [f32; 2] {
        [
            f32::from(glyph.xoffset),
            f32::from(self.baseline) - f32::from(glyph.yoffset),
        ]
    }

    /// Normalized top-left and bottom-right corners, with V increasing downward.
    pub fn uv_rect(&self, glyph: &BmFontGlyph) -> [f32; 4] {
        let (w, h) = (f32::from(self.scale_w), f32::from(self.scale_h));
        let (x, y) = (f32::from(glyph.x), f32::from(glyph.y));
        [
            x / w,
            y / h,
            (x + f32::from(glyph.width)) / w,
            (y + f32::from(glyph.height)) / h,
        ]
    }
}

/// Borrowed page topology and normalized records for runtime atlas admission.
pub struct BitmapAtlasInput<'a> {
    pub pages: &'a [BmFontPage],
    pub dimensions: [u16; 2],
    pub nominal_size: u16,
    pub line_height: u16,
    pub baseline: u16,
    pub packed: bool,
    /// Alpha, red, green, blue, in descriptor order.
    pub channels: [u8; 4],
    pub glyphs: Box<dyn Iterator<Item = BitmapGlyphRecord> + 'a>,
    pub kernings: &'a BTreeMap<(u32, u32), i16>,
}
#[derive(Clone, Copy, Debug)]
pub struct BitmapGlyphRecord {
    pub scalar: Option<u32>,
    pub page: u8,
    pub mask: u8,
    pub uv: [f32; 4],
    pub bearing: [f32; 2],
    pub extent: [u16; 2],
    pub advance: i16,
}
impl<'a> From<&'a BitmapFontMetrics> for BitmapAtlasInput<'a> {
    fn from(m: &'a BitmapFontMetrics) -> Self {
        let records = m
            .glyphs
            .values()
            .map(|g| (Some(g.id), g))
            .chain(m.missing_glyph.iter().map(|g| (None, g)))
            .map(|(scalar, g)| BitmapGlyphRecord {
                scalar,
                page: g.page,
                mask: g.chnl,
                uv: m.uv_rect(g),
                bearing: m.glyph_bearing_y_up(g),
                extent: [g.width, g.height],
                advance: g.xadvance,
            });
        Self {
            pages: &m.pages,
            dimensions: [m.scale_w, m.scale_h],
            nominal_size: m.nominal_size,
            line_height: m.line_height,
            baseline: m.baseline,
            packed: m.packed,
            channels: m.channels.map(|c| c as u8),
            glyphs: Box::new(records),
            kernings: &m.kernings,
        }
    }
}

struct Header<'a> {
    face: &'a str,
    size: i16,
    line_height: u16,
    baseline: u16,
    width: u16,
    height: u16,
    pages: usize,
    packed: bool,
    channels: [u8; 4],
}

fn valid_name(value: &str) -> Result<String> {
    if value.len() > MAX_STRING || value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(Error::Field("name"));
    }
    Ok(value.to_owned())
}

fn scalar(id: u32) -> Result<()> {
    char::from_u32(id).ok_or(Error::InvalidScalar(id)).map(drop)
}

impl BitmapFontMetrics {
    fn new(h: Header<'_>) -> Result<Self> {
        if !(1..=MAX_PAGES).contains(&h.pages) {
            return Err(Error::Limit("pages"));
        }
        if h.line_height == 0 || h.width == 0 || h.height == 0 || h.size == 0 {
            return Err(Error::Field("dimensions"));
        }
        let [alpha, red, green, blue] = h.channels;
        Ok(Self {
            face_name: valid_name(h.face)?,
            nominal_size: h.size.unsigned_abs(),
            line_height: h.line_height,
            baseline: h.baseline,
            scale_w: h.width,
            scale_h: h.height,
            packed: h.packed,
            channels: [
                alpha.try_into()?,
                red.try_into()?,
                green.try_into()?,
                blue.try_into()?,
            ],
            pages: Vec::new(),
            missing_glyph: None,
            glyphs: BTreeMap::new(),
            kernings: BTreeMap::new(),
        })
    }

    fn page(&mut self, id: u8, file: &str, count: usize) -> Result<()> {
        if usize::from(id) >= count {
            return Err(Error::Field("page id"));
        }
        let pos = self
            .pages
            .binary_search_by_key(&id, |page| page.id)
            .err()
            .ok_or(Error::Duplicate("page"))?;
        self.pages.insert(
            pos,
            BmFontPage {
                id,
                file: valid_name(file)?,
            },
        );
        Ok(())
    }

    fn glyph(&mut self, glyph: BmFontGlyph) -> Result<()> {
        if glyph.id != u32::MAX {
            scalar(glyph.id)?;
        }
        if usize::from(glyph.page) >= self.pages.len() {
            return Err(Error::Field("page"));
        }
        if glyph.chnl > 15 {
            return Err(Error::Field("chnl"));
        }
        if glyph
            .x
            .checked_add(glyph.width)
            .is_none_or(|x| x > self.scale_w)
            || glyph
                .y
                .checked_add(glyph.height)
                .is_none_or(|y| y > self.scale_h)
        {
            return Err(Error::Bounds(glyph.id));
        }
        let previous = if glyph.id == u32::MAX {
            self.missing_glyph.replace(glyph)
        } else {
            self.glyphs.insert(glyph.id, glyph)
        };
        if previous.is_some() {
            return Err(Error::Duplicate("glyph"));
        }
        Ok(())
    }

    fn kerning(&mut self, first: u32, second: u32, amount: i16) -> Result<()> {
        scalar(first)?;
        scalar(second)?;
        if self.kernings.insert((first, second), amount).is_some() {
            return Err(Error::Duplicate("kerning"));
        }
        Ok(())
    }
}
