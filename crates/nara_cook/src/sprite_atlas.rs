//! Deterministic, non-rotating sprite packing in top-left pixel coordinates.

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageDecodeError, ImageEncodeError, encode_rgba8_png,
};
use nara_core::Vec2;
use nara_sprite_anim::{
    Clip, ClipError, Frame, MAX_CLIPS, MAX_FRAMES_PER_CLIP, PlaybackMode, SpriteAnimationSet,
    TextureRegion,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tex_packer_core as pack;
use tex_packer_layout::LayoutError;

// Matches WebGPU's guaranteed default `max_texture_dimension_2d` (8192 px) so cooked
// sprite atlas pages remain portable across desktop and WebGPU targets.
pub const MAX_ATLAS_PAGE_SIDE: u32 = 8192;
pub const MAX_SPRITES: usize = 16_384;
pub const MAX_OUTPUT_BYTES: u64 = 512 * 1024 * 1024;

/// Remaining RGBA8 input budget for one atlas, including every companion channel.
#[derive(Debug)]
pub struct SpriteDecodeBudget {
    remaining: usize,
}

impl Default for SpriteDecodeBudget {
    fn default() -> Self {
        Self {
            remaining: MAX_OUTPUT_BYTES as usize,
        }
    }
}

impl SpriteDecodeBudget {
    /// Pass this limit to the bounded RGBA decoder before allocating any pixels.
    pub fn remaining_bytes(&self) -> usize {
        self.remaining
    }

    /// Account for one layer. A rejected layer leaves the budget unchanged.
    pub fn reserve(
        &mut self,
        extent: nara_asset::image::ImageExtent,
    ) -> Result<(), ImageDecodeError> {
        let required = extent
            .pixel_count()
            .checked_mul(4)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .unwrap_or(usize::MAX);
        self.charge(required)
    }

    fn charge(&mut self, required: usize) -> Result<(), ImageDecodeError> {
        self.remaining =
            self.remaining
                .checked_sub(required)
                .ok_or(ImageDecodeError::DecodedTooLarge {
                    required,
                    limit: self.remaining,
                })?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpriteAtlasError {
    #[error("atlas packing failed: {0}")]
    Packing(String),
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
    #[error("sprite group {0} cannot fit on a single page")]
    GroupTooLarge(u32),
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
            || !(1..=MAX_ATLAS_PAGE_SIDE).contains(&self.width)
            || !(1..=MAX_ATLAS_PAGE_SIDE).contains(&self.height)
            || self.rgba.len() != (self.width * self.height * 4) as usize
            || !self.pivot.is_finite()
            || self.pivot.min_element() < 0.
            || self.pivot.max_element() > 1.
        {
            return Err(SpriteAtlasError::InvalidSprite(self.name.clone()));
        }
        Ok(())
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
                let offset = Vec2::from_array(entry.trimmed_offset.map(|v| v as f32));
                let extent = Vec2::from_array(entry.trimmed_size.map(|v| v as f32));
                frames.push(Frame::new(entry.uv_region, *duration)?.with_layout(
                    nara_sprite_anim::FrameLayout {
                        source_size: entry.original_size,
                        sprite_source_offset: entry.trimmed_offset,
                        trimmed_size: entry.trimmed_size,
                        pivot: Some((offset + entry.pivot * extent).to_array()),
                        ..Default::default()
                    },
                )?);
            }
            result.push((clip.name.clone(), Clip::new(clip.mode, frames)?));
        }
        Ok(SpriteAnimationSet::new(result)?)
    }
}

/// Secondary maps are linear RGBA8 for normal and ORM, sRGB RGBA8 for emissive.
/// All maps use the dimensions of the albedo canvas.
#[derive(Debug, Clone)]
pub struct PbrSpriteAtlasInput {
    pub albedo: SpriteAtlasInput,
    pub normal: Option<Vec<u8>>,
    pub orm: Option<Vec<u8>>,
    pub emissive: Option<Vec<u8>>,
    pub page_group: Option<u32>,
}
impl PbrSpriteAtlasInput {
    pub fn new(albedo: SpriteAtlasInput) -> Self {
        Self {
            albedo,
            normal: None,
            orm: None,
            emissive: None,
            page_group: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PbrSpriteAtlasConfig {
    pub packing: SpriteAtlasPackConfig,
    pub alpha_bleed: bool,
    pub bleed_threshold: Option<u8>,
    pub block_align_4: bool,
    /// Enable tight convex hulls with a vertex budget of 4 to 64.
    pub polygon_vertices: Option<usize>,
}
impl Default for PbrSpriteAtlasConfig {
    fn default() -> Self {
        Self {
            packing: Default::default(),
            alpha_bleed: true,
            bleed_threshold: None,
            block_align_4: false,
            polygon_vertices: None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct PackedPbrSpriteAtlas {
    pub albedo: PackedSpriteAtlas,
    pub normal: Vec<PackedAtlasPage>,
    pub orm: Vec<PackedAtlasPage>,
    pub emissive: Vec<PackedAtlasPage>,
    pub geometry: BTreeMap<String, SpriteGeometry>,
}
#[derive(Debug, PartialEq)]
pub struct SpriteGeometry {
    /// Upright top-left, top-right, bottom-right and bottom-left UVs.
    pub uv_quad: [[f32; 2]; 4],
    /// Hull in crop-local pixels, with positive Y down.
    pub polygon: Option<Vec<[f32; 2]>>,
    pub polygon_mesh: Option<SpritePolygonMesh>,
}
#[derive(Debug, PartialEq)]
pub struct SpritePolygonMesh {
    /// Pivot-relative source pixels (Y down) and top-left UV pairs.
    pub vertices: Vec<([f32; 2], [f32; 2])>,
    pub indices: Vec<u16>,
}

/// Packs without rotation or aliasing, with at most 512 MiB across all pages.
pub fn pack_sprite_atlas(
    inputs: &[SpriteAtlasInput],
    config: SpriteAtlasPackConfig,
) -> Result<PackedSpriteAtlas, SpriteAtlasError> {
    pack_grouped_sprite_atlas(inputs, config, &BTreeMap::new())
}

/// Sprites assigned the same group must fit on one page.
pub fn pack_grouped_sprite_atlas(
    inputs: &[SpriteAtlasInput],
    config: SpriteAtlasPackConfig,
    groups: &BTreeMap<String, u32>,
) -> Result<PackedSpriteAtlas, SpriteAtlasError> {
    let items = inputs
        .iter()
        .map(|a| (a, None, groups.get(&a.name).copied()));
    Ok(pack_channels(items, config, None, None)?.albedo)
}

/// Packs synchronized albedo, normal, ORM and emissive pages with joint deduplication.
pub fn pack_pbr_sprite_atlas(
    inputs: &[PbrSpriteAtlasInput],
    config: PbrSpriteAtlasConfig,
) -> Result<PackedPbrSpriteAtlas, SpriteAtlasError> {
    pack_channels(
        inputs.iter().map(|a| (&a.albedo, Some(a), a.page_group)),
        config.packing,
        Some(config),
        None,
    )
}

/// File tools retain source pixels and distinct sprite placements on every channel.
#[cfg(feature = "delivery")]
pub(crate) fn pack_source_pages(
    inputs: &[PbrSpriteAtlasInput],
    config: SpriteAtlasPackConfig,
    allow_rotation: bool,
) -> Result<PackedPbrSpriteAtlas, SpriteAtlasError> {
    pack_channels(
        inputs.iter().map(|a| (&a.albedo, Some(a), a.page_group)),
        config,
        Some(PbrSpriteAtlasConfig {
            packing: config,
            alpha_bleed: false,
            ..Default::default()
        }),
        Some(allow_rotation),
    )
}

fn packing_error(error: pack::TexPackerError) -> SpriteAtlasError {
    match error {
        pack::TexPackerError::AllocationLimitExceeded { .. } => SpriteAtlasError::OutputLimit,
        other => SpriteAtlasError::Packing(other.to_string()),
    }
}

fn pack_channels<'a>(
    inputs: impl ExactSizeIterator<
        Item = (
            &'a SpriteAtlasInput,
            Option<&'a PbrSpriteAtlasInput>,
            Option<u32>,
        ),
    >,
    config: SpriteAtlasPackConfig,
    pbr: Option<PbrSpriteAtlasConfig>,
    source_rotation: Option<bool>,
) -> Result<PackedPbrSpriteAtlas, SpriteAtlasError> {
    if inputs.len() > MAX_SPRITES {
        return Err(SpriteAtlasError::TooManySprites);
    }
    if !(1..=MAX_ATLAS_PAGE_SIDE).contains(&config.max_page_width)
        || !(1..=MAX_ATLAS_PAGE_SIDE).contains(&config.max_page_height)
        || !(1..=MAX_SPRITES).contains(&config.max_pages)
        || config.padding > MAX_ATLAS_PAGE_SIDE
        || config.extrude > MAX_ATLAS_PAGE_SIDE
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

    let width = limit(config.max_page_width);
    let height = limit(config.max_page_height);
    let border = config.padding + config.extrude;
    if border * 2 >= width.min(height) {
        return Err(SpriteAtlasError::InvalidConfig);
    }
    let extent = pack::Extent::new(width, height).map_err(|_| SpriteAtlasError::InvalidConfig)?;
    let page = pack::PageConstraint::fit_within(extent);
    let mut options = pack::Options {
        page: if config.power_of_two {
            page.power_of_two()
        } else {
            page
        },
        spacing: pack::Spacing {
            border: 0,
            gap: 2 * config.padding,
            extrude: config.extrude,
            align: 1,
        },
        rotation: if source_rotation == Some(true) {
            pack::RotationPolicy::Allowed
        } else {
            pack::RotationPolicy::Disallowed
        },
        trim: if config.trim_alpha {
            pack::TrimMode::Alpha {
                threshold: config.alpha_threshold,
                empty: pack::EmptySpritePolicy::TransparentPixel,
            }
        } else {
            pack::TrimMode::None
        },
        max_pages: Some(config.max_pages as u32),
        max_buffer_bytes: MAX_OUTPUT_BYTES as usize,
        deduplicate: pbr.is_some() && source_rotation.is_none(),
        ..Default::default()
    };
    if let Some(settings) = pbr {
        options.channels.extend([
            pack::ChannelSpec::normal(if source_rotation == Some(true) {
                pack::NormalRotation::Preserve
            } else {
                pack::NormalRotation::Disallow
            }),
            pack::ChannelSpec::orm(),
            pack::ChannelSpec::emissive(),
        ]);
        options.sampling = pack::SamplingOptions {
            alpha_bleed: settings.alpha_bleed,
            bleed_threshold: settings.bleed_threshold,
            mask_secondary_channels: source_rotation.is_none(),
            block_align: if settings.block_align_4 { 4 } else { 1 },
            ..Default::default()
        };
        if let Some(max_vertices) = settings.polygon_vertices {
            if !(4..=64).contains(&max_vertices) {
                return Err(SpriteAtlasError::InvalidConfig);
            }
            options.extract_polygons = Some(pack::PolygonOptions {
                max_vertices,
                alpha_threshold: config.alpha_threshold,
                inflate_px: 0.,
            });
        }
    }
    let mut result = PackedPbrSpriteAtlas {
        albedo: PackedSpriteAtlas {
            pages: vec![],
            entries: BTreeMap::new(),
        },
        normal: vec![],
        orm: vec![],
        emissive: vec![],
        geometry: BTreeMap::new(),
    };
    if inputs.len() == 0 {
        return Ok(result);
    }
    let mut names = BTreeSet::new();
    let mut sprites = Vec::with_capacity(inputs.len());
    let mut ordered: Vec<_> = inputs.collect();
    ordered.sort_unstable_by_key(|(a, _, _)| {
        (
            std::cmp::Reverse(a.height),
            std::cmp::Reverse(a.width),
            &a.name,
        )
    });
    // The single-channel contract places full-height strips first, left to right.
    // Singleton groups give those strips priority without restricting page choice.
    let prioritize_strips =
        pbr.is_none() && !config.trim_alpha && ordered.iter().all(|(_, _, group)| group.is_none());
    let mut budget = SpriteDecodeBudget::default();
    for (a, maps, group) in ordered {
        budget.charge(a.rgba.len())?;
        if let Some(maps) = maps {
            for channel in [&maps.normal, &maps.emissive, &maps.orm]
                .into_iter()
                .flatten()
            {
                budget.charge(channel.len())?;
            }
        }
        a.validate()?;
        if !names.insert(&a.name) {
            return Err(SpriteAtlasError::DuplicateName(a.name.clone()));
        }
        if !config.trim_alpha && (a.width + 2 * border > width || a.height + 2 * border > height) {
            return Err(SpriteAtlasError::TooLarge(a.name.clone()));
        }
        let view = |rgba: &'a [u8]| {
            pack::PixelView::from_rgba8(a.width, a.height, rgba)
                .map_err(|_| SpriteAtlasError::InvalidSprite(a.name.clone()))
        };
        let mut input =
            pack::SpriteInput::single(&a.name, view(&a.rgba)?).pivot(a.pivot.x, a.pivot.y);
        if let Some(m) = maps {
            for (name, pixels) in [
                ("normal", &m.normal),
                ("orm", &m.orm),
                ("emissive", &m.emissive),
            ] {
                if let Some(pixels) = pixels {
                    if pixels.len() != a.rgba.len() {
                        return Err(SpriteAtlasError::InvalidSprite(a.name.clone()));
                    }
                    input = input.channel(name, view(pixels)?);
                }
            }
        }
        if let Some(group) = group {
            input = input.page_group(group);
        } else if prioritize_strips && a.height + 2 * border == height {
            input = input.page_group(sprites.len() as u32);
        }
        sprites.push(input);
    }

    let prepared = pack::Atlas::prepare(&sprites, &options).map_err(packing_error)?;
    let atlas = prepared.layout().map_err(|error| match error {
        pack::TexPackerError::Layout(LayoutError::ItemTooLarge { id, .. }) => {
            // Physical item IDs index deduplicated groups. On this error path only,
            // repeat layout without deduplication to recover the logical sprite name.
            let index = if options.deduplicate {
                let mut logical = options.clone();
                logical.deduplicate = false;
                match pack::Atlas::prepare(&sprites, &logical).and_then(|p| p.layout()) {
                    Err(pack::TexPackerError::Layout(LayoutError::ItemTooLarge { id, .. })) => id,
                    _ => return packing_error(error),
                }
            } else {
                id
            };
            SpriteAtlasError::TooLarge(sprites[index as usize].key.clone())
        }
        pack::TexPackerError::Layout(LayoutError::PageLimitExceeded { .. }) => {
            SpriteAtlasError::PageLimit
        }
        pack::TexPackerError::Layout(LayoutError::GroupTooLarge { group, .. }) => {
            SpriteAtlasError::GroupTooLarge(group)
        }
        other => packing_error(other),
    })?;
    if atlas.stats().estimated_gpu_bytes > u128::from(MAX_OUTPUT_BYTES) {
        return Err(SpriteAtlasError::OutputLimit);
    }
    for sprite in atlas.sprites() {
        let r = sprite.content();
        let source = sprite.source();
        let crop = source.crop;
        let vec = |x: u32, y: u32| Vec2::new(x as f32, y as f32);
        let size = sprite.page_size();
        let entry = PackedSpriteEntry {
            page_index: sprite.page_index() as usize,
            pixel_rect: [r.x, r.y, r.w, r.h],
            original_size: [source.original.width(), source.original.height()],
            trimmed_offset: [crop.x, crop.y],
            trimmed_size: [crop.w, crop.h],
            pivot: Vec2::from_array(sprite.trimmed_pivot([0.5; 2])),
            uv_region: TextureRegion::from_pixels(
                vec(r.x, r.y),
                vec(r.w, r.h),
                vec(size.width(), size.height()),
            )
            .ok_or(ClipError::InvalidRegion)?,
        };
        result.albedo.entries.insert(sprite.key().into(), entry);
        if pbr.is_some() {
            let polygon_mesh = options.extract_polygons.map(|_| {
                let mesh = sprite.polygon_mesh(pack::UvOrigin::TopLeft, [0.5; 2]);
                SpritePolygonMesh {
                    vertices: mesh
                        .vertices
                        .into_iter()
                        .map(|v| (v.pos_px, v.uv))
                        .collect(),
                    indices: mesh.indices,
                }
            });
            if let Some(budget) = &options.extract_polygons
                && (sprite
                    .polygon()
                    .is_some_and(|p| p.vertices.len() > budget.max_vertices)
                    || polygon_mesh
                        .as_ref()
                        .is_some_and(|m| m.vertices.len() > budget.max_vertices))
            {
                return Err(SpriteAtlasError::Packing(format!(
                    "polygon for {:?} exceeds its vertex budget",
                    sprite.key()
                )));
            }
            result.geometry.insert(
                sprite.key().into(),
                SpriteGeometry {
                    uv_quad: sprite.uv_quad(pack::UvOrigin::TopLeft),
                    polygon: sprite.polygon().map(|p| p.vertices.clone()),
                    polygon_mesh,
                },
            );
        }
    }
    let plan = prepared.bind(&atlas).map_err(packing_error)?;
    for page in atlas.pages() {
        for (channel, pages) in [
            &mut result.albedo.pages,
            &mut result.normal,
            &mut result.orm,
            &mut result.emissive,
        ]
        .into_iter()
        .take(options.channels.len())
        .enumerate()
        {
            let rendered = plan
                .render_page(page.index, channel)
                .map_err(packing_error)?;
            let rgba = rendered
                .mips
                .into_iter()
                .next()
                .expect("base mip")
                .into_bytes();
            pages.push(PackedAtlasPage {
                width: page.size.width(),
                height: page.size.height(),
                rgba,
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
#[path = "../tests/unit/sprite_atlas.rs"]
mod tests;
