//! Deterministic, non-rotating MaxRects sprite packing in top-left pixel coordinates.

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageDecodeError, ImageEncodeError, encode_rgba8_png,
};
use nara_core::Vec2;
use nara_render_data::{
    TextureRegion,
    animation::{
        Clip, ClipError, Frame, MAX_CLIPS, MAX_FRAMES_PER_CLIP, PlaybackMode, SpriteAnimationSet,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const MAX_SIDE: u32 = 8192;
const MAX_SPRITES: usize = 16_384;
const MAX_OUTPUT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SpriteAtlasError {
    #[error("invalid page dimensions, page count, padding or extrusion")]
    InvalidConfig,
    #[error("atlas exceeds {MAX_SPRITES} sprites")]
    TooManySprites,
    #[error("invalid sprite name, dimensions, RGBA8 data or normalized pivot for {0:?}")]
    InvalidSprite(String),
    #[error("duplicate sprite {0:?}")]
    DuplicateName(String),
    #[error("sprite {0:?} with border exceeds page dimensions")]
    TooLarge(String),
    #[error("atlas would exceed the page limit")]
    PageLimit,
    #[error("atlas pages exceed the {MAX_OUTPUT_BYTES}-byte RGBA budget")]
    OutputLimit,
    #[error("unknown sprite {0:?}")]
    UnknownSprite(String),
    #[error("a flipbook must use a single texture page")]
    MixedPages,
    #[error(transparent)]
    Decode(#[from] ImageDecodeError),
    #[error(transparent)]
    Animation(#[from] ClipError),
}

#[derive(Debug, Clone)]
pub struct SpriteAtlasInput {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub pivot: Vec2,
}

impl SpriteAtlasInput {
    /// Creates a centered sprite. Packing validates the supplied pixels and dimensions.
    pub fn new(name: impl Into<String>, width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            width,
            height,
            rgba,
            pivot: Vec2::splat(0.5),
        }
    }

    pub fn from_png_bytes(
        name: impl Into<String>,
        bytes: &[u8],
        pivot: Vec2,
    ) -> Result<Self, SpriteAtlasError> {
        let image = ImageAsset::from_png(bytes, ImageColorSpace::Srgb)?;
        let size = image.extent();
        let input = Self {
            name: name.into(),
            width: size.width,
            height: size.height,
            rgba: image.pixels().to_vec(),
            pivot,
        };
        input.validate()?;
        Ok(input)
    }

    fn validate(&self) -> Result<(), SpriteAtlasError> {
        if self.name.trim().is_empty()
            || !(1..=MAX_SIDE).contains(&self.width)
            || !(1..=MAX_SIDE).contains(&self.height)
            || self.rgba.len() != (self.width * self.height * 4) as usize
            || !self.pivot.is_finite()
            || self.pivot.min_element() < 0.
            || self.pivot.max_element() > 1.
        {
            return Err(SpriteAtlasError::InvalidSprite(self.name.clone()));
        }
        Ok(())
    }

    fn bounds(&self, config: SpriteAtlasPackConfig) -> Option<Rect> {
        if !config.trim_alpha {
            return Some(Rect::new(0, 0, self.width, self.height));
        }
        let (mut left, mut top, mut right, mut bottom) = (self.width, self.height, 0, 0);
        for (i, pixel) in self.rgba.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] > config.alpha_threshold {
                let (x, y) = (i as u32 % self.width, i as u32 / self.width);
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        (right > 0).then(|| Rect::new(left, top, right - left, bottom - top))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SpriteAtlasPackConfig {
    pub max_page_width: u32,
    pub max_page_height: u32,
    pub max_pages: usize,
    /// Transparent space on each side, outside the extruded pixels.
    pub padding: u32,
    pub extrude: u32,
    pub trim_alpha: bool,
    pub alpha_threshold: u8,
    /// Round each used extent up, staying within the configured maxima.
    pub power_of_two: bool,
}

impl Default for SpriteAtlasPackConfig {
    fn default() -> Self {
        Self {
            max_page_width: 2048,
            max_page_height: 2048,
            max_pages: 16,
            padding: 2,
            extrude: 1,
            trim_alpha: false,
            alpha_threshold: 0,
            power_of_two: true,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct PackedSpriteAtlas {
    pub pages: Vec<PackedAtlasPage>,
    pub entries: BTreeMap<String, PackedSpriteEntry>,
}

#[derive(Debug, PartialEq)]
pub struct PackedAtlasPage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl PackedAtlasPage {
    pub fn to_png(&self) -> Result<Vec<u8>, ImageEncodeError> {
        encode_rgba8_png(self.width, self.height, &self.rgba)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackedSpriteEntry {
    pub page_index: usize,
    /// Inner [x, y, width, height] without padding or extrusion.
    pub pixel_rect: [u32; 4],
    pub uv_region: TextureRegion,
    pub original_size: [u32; 2],
    pub trimmed_offset: [u32; 2],
    pub trimmed_size: [u32; 2],
    /// Normalized in the trimmed rectangle. May lie outside it after cropping.
    pub pivot: Vec2,
}

#[derive(Debug, Clone)]
pub struct AtlasClipSpec {
    pub name: String,
    pub mode: PlaybackMode,
    pub frames: Vec<(String, Duration)>,
}

impl PackedSpriteAtlas {
    /// All clips share the image bound to the animated sprite.
    pub fn build_flipbook(
        &self,
        clips: &[AtlasClipSpec],
    ) -> Result<SpriteAnimationSet, SpriteAtlasError> {
        if clips.len() > MAX_CLIPS {
            return Err(ClipError::TooManyClips.into());
        }
        let mut page = None;
        let mut result = Vec::new();
        for clip in clips {
            if clip.frames.len() > MAX_FRAMES_PER_CLIP {
                return Err(ClipError::TooManyFrames.into());
            }
            let mut frames = Vec::new();
            for (name, duration) in &clip.frames {
                let entry = self
                    .entries
                    .get(name)
                    .ok_or_else(|| SpriteAtlasError::UnknownSprite(name.clone()))?;
                if *page.get_or_insert(entry.page_index) != entry.page_index {
                    return Err(SpriteAtlasError::MixedPages);
                }
                frames.push(Frame::new(entry.uv_region, *duration)?);
            }
            result.push((clip.name.clone(), Clip::new(clip.mode, frames)?));
        }
        Ok(SpriteAnimationSet::new(result)?)
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Rect {
    fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }
    fn right(self) -> u32 {
        self.x + self.w
    }
    fn bottom(self) -> u32 {
        self.y + self.h
    }
    fn contains(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }
}

struct Layout {
    free: Vec<Rect>,
    width: u32,
    height: u32,
}

impl Layout {
    // Free rectangles may overlap. Split every intersection and retain only maximal rectangles.
    fn occupy(&mut self, used: Rect) {
        self.width = self.width.max(used.right());
        self.height = self.height.max(used.bottom());
        let mut splits = Vec::new();
        self.free.retain(|&r| {
            if used.x >= r.right()
                || used.y >= r.bottom()
                || used.right() <= r.x
                || used.bottom() <= r.y
            {
                return true;
            }
            if used.x > r.x {
                splits.push(Rect {
                    w: used.x - r.x,
                    ..r
                })
            }
            if used.y > r.y {
                splits.push(Rect {
                    h: used.y - r.y,
                    ..r
                })
            }
            if used.right() < r.right() {
                splits.push(Rect {
                    x: used.right(),
                    w: r.right() - used.right(),
                    ..r
                })
            }
            if used.bottom() < r.bottom() {
                splits.push(Rect {
                    y: used.bottom(),
                    h: r.bottom() - used.bottom(),
                    ..r
                })
            }
            false
        });
        for candidate in splits {
            if !self.free.iter().any(|r| r.contains(candidate)) {
                self.free.retain(|&r| !candidate.contains(r));
                self.free.push(candidate);
            }
        }
    }
}

fn place(
    layouts: &mut Vec<Layout>,
    page: Rect,
    max_pages: usize,
    w: u32,
    h: u32,
) -> Result<(usize, Rect), SpriteAtlasError> {
    // Best short side fit, then long side, page and reading order for stable ties.
    let best = layouts
        .iter()
        .enumerate()
        .flat_map(|(i, layout)| {
            layout.free.iter().filter_map(move |r| {
                let dx = r.w.checked_sub(w)?;
                let dy = r.h.checked_sub(h)?;
                Some((dx.min(dy), dx.max(dy), i, r.y, r.x))
            })
        })
        .min();
    let (index, x, y) = if let Some((_, _, i, y, x)) = best {
        (i, x, y)
    } else {
        if layouts.len() == max_pages {
            return Err(SpriteAtlasError::PageLimit);
        }
        layouts.push(Layout {
            free: vec![page],
            width: 0,
            height: 0,
        });
        (layouts.len() - 1, 0, 0)
    };
    let used = Rect::new(x, y, w, h);
    layouts[index].occupy(used);
    Ok((index, used))
}

fn blit(
    page: &mut PackedAtlasPage,
    input: &SpriteAtlasInput,
    src: Rect,
    x: u32,
    y: u32,
    extrude: u32,
) {
    for row in 0..src.h + 2 * extrude {
        let sy = src.y + row.saturating_sub(extrude).min(src.h - 1);
        let dest = ((y - extrude + row) * page.width + x - extrude) as usize * 4;
        for col in 0..src.w + 2 * extrude {
            let sx = src.x + col.saturating_sub(extrude).min(src.w - 1);
            let from = ((sy * input.width + sx) * 4) as usize;
            let to = dest + col as usize * 4;
            page.rgba[to..to + 4].copy_from_slice(&input.rgba[from..from + 4]);
        }
    }
}

/// Packs sprites without rotation. Pages are cropped to their used extents and limited
/// to 512 MiB of RGBA8 data in total. Empty input produces no pages.
pub fn pack_sprite_atlas(
    inputs: &[SpriteAtlasInput],
    config: SpriteAtlasPackConfig,
) -> Result<PackedSpriteAtlas, SpriteAtlasError> {
    if inputs.len() > MAX_SPRITES {
        return Err(SpriteAtlasError::TooManySprites);
    }
    if !(1..=MAX_SIDE).contains(&config.max_page_width)
        || !(1..=MAX_SIDE).contains(&config.max_page_height)
        || !(1..=MAX_SPRITES).contains(&config.max_pages)
        || config.padding > MAX_SIDE
        || config.extrude > MAX_SIDE
    {
        return Err(SpriteAtlasError::InvalidConfig);
    }
    let limit = |v: u32| {
        if config.power_of_two {
            1 << v.ilog2()
        } else {
            v
        }
    };
    let page = Rect::new(
        0,
        0,
        limit(config.max_page_width),
        limit(config.max_page_height),
    );
    let border = config.padding + config.extrude;
    if border * 2 >= page.w.min(page.h) {
        return Err(SpriteAtlasError::InvalidConfig);
    }
    let mut names = BTreeSet::new();
    let mut sprites = Vec::new();
    for input in inputs {
        input.validate()?;
        if !names.insert(&input.name) {
            return Err(SpriteAtlasError::DuplicateName(input.name.clone()));
        }
        let bounds = input.bounds(config);
        let rect = bounds.unwrap_or(Rect::new(0, 0, 1, 1));
        if rect.w + 2 * border > page.w || rect.h + 2 * border > page.h {
            return Err(SpriteAtlasError::TooLarge(input.name.clone()));
        }
        sprites.push((input, rect, bounds.is_some()));
    }
    sprites.sort_unstable_by_key(|(input, r, _)| {
        (std::cmp::Reverse(r.h), std::cmp::Reverse(r.w), &input.name)
    });
    let mut layouts = Vec::new();
    let mut placements = Vec::new();
    for (input, src, visible) in sprites {
        let (index, used) = place(
            &mut layouts,
            page,
            config.max_pages,
            src.w + 2 * border,
            src.h + 2 * border,
        )?;
        placements.push((input, src, visible, index, used.x + border, used.y + border));
    }
    let extent = |v: u32| {
        if config.power_of_two {
            v.next_power_of_two()
        } else {
            v
        }
    };
    let bytes: u64 = layouts
        .iter()
        .map(|p| u64::from(extent(p.width) * extent(p.height) * 4))
        .sum();
    if bytes > MAX_OUTPUT_BYTES {
        return Err(SpriteAtlasError::OutputLimit);
    }
    let mut pages: Vec<_> = layouts
        .into_iter()
        .map(|layout| {
            let width = extent(layout.width);
            let height = extent(layout.height);
            PackedAtlasPage {
                width,
                height,
                rgba: vec![0; (width * height * 4) as usize],
            }
        })
        .collect();
    let mut entries = BTreeMap::new();
    for (input, src, visible, page_index, x, y) in placements {
        let page = &mut pages[page_index];
        if visible {
            blit(page, input, src, x, y, config.extrude);
        }
        let vec = |x: u32, y: u32| Vec2::new(x as f32, y as f32);
        let size = vec(src.w, src.h);
        let uv_region = TextureRegion::from_pixels(vec(x, y), size, vec(page.width, page.height))
            .ok_or(ClipError::InvalidRegion)?;
        entries.insert(
            input.name.clone(),
            PackedSpriteEntry {
                page_index,
                pixel_rect: [x, y, src.w, src.h],
                uv_region,
                original_size: [input.width, input.height],
                trimmed_offset: [src.x, src.y],
                trimmed_size: [src.w, src.h],
                pivot: (input.pivot * vec(input.width, input.height) - vec(src.x, src.y)) / size,
            },
        );
    }
    Ok(PackedSpriteAtlas { pages, entries })
}

#[cfg(test)]
#[path = "../tests/unit/sprite_atlas.rs"]
mod tests;
