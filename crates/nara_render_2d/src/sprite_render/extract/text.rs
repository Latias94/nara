use super::{Entity, FontAtlas2d, SpriteAssets, Text2d, bevy_ecs};
use crate::sprite_render::types::{GlyphDraw, GlyphShading};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageFormat};
use nara_asset::{AssetSlotRevision, Handle};
use nara_core::MemoryPressureLevel;
use nara_render_core::image::PreparedImageSnapshot;
use nara_render_data::{
    GlyphCacheKey, GlyphFontInstanceKey, GlyphPageRef, GlyphPageStore, GlyphResidencyCache,
    GlyphResidencyError,
};
use nara_render_data::{GlyphChannelMask, GlyphRasterLane, PositionedGlyph2d, TextLayout2d};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Text2dLayoutStats {
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub skipped_texts: usize,
    pub last_error: Option<GlyphDiagnostic>,
}

#[derive(Debug, Default)]
pub struct Text2dLayoutCache {
    entries: bevy_ecs::entity::EntityHashMap<CachedText>,
}

#[derive(Debug)]
struct CachedText {
    key: u64,
    revisions: Vec<Option<nara_asset::AssetSlotRevision>>,
    layout: TextLayout2d,
}

impl Text2dLayoutCache {
    pub fn apply_memory_pressure(&mut self, pressure: MemoryPressureLevel) {
        match pressure {
            MemoryPressureLevel::Nominal => return,
            MemoryPressureLevel::Elevated => {
                // Keep the smallest half. Entity order breaks ties deterministically.
                let mut costs: Vec<_> = self
                    .entries
                    .iter()
                    .map(|(&id, entry)| (entry.layout.glyphs.capacity(), id))
                    .collect();
                costs.sort_unstable();
                for &(_, id) in &costs[costs.len() / 2..] {
                    self.entries.remove(&id);
                }
            }
            MemoryPressureLevel::Critical => self.entries.clear(),
        }
        self.entries.shrink_to_fit();
    }
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(Entity) -> bool) {
        self.entries.retain(|&entity, _| keep(entity));
    }

    pub(super) fn resolve(
        &mut self,
        entity: Entity,
        text: &Text2d,
        font: &FontAtlas2d,
        assets: &SpriteAssets,
        stats: &mut Text2dLayoutStats,
    ) -> &TextLayout2d {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        (
            &text.text,
            text.font,
            font.image,
            &text.fallback_fonts,
            text.font_size.to_bits(),
            text.align,
            text.anchor,
            text.line_spacing.to_bits(),
            text.max_width.map(f32::to_bits),
            text.direction,
        )
            .hash(&mut hash);
        assets.residency.generation().hash(&mut hash);
        let available = |h| assets.available(h);
        let revisions = text
            .font
            .into_iter()
            .chain(text.fallback_fonts.iter().copied())
            .map(|h| {
                assets
                    .font(h)
                    .and_then(|_| assets.fonts.as_ref().map(|a| a.slot_revision(h)))
            });
        // Include page slots, even if an image reload kept the font handle
        // and metrics intact. The built-in atlas has no font asset slot.
        let pages = std::iter::once(font)
            .chain(text.fallback_fonts.iter().filter_map(|&h| assets.font(h)))
            .flat_map(|atlas| {
                if atlas.pages.is_empty() {
                    std::slice::from_ref(&atlas.image)
                } else {
                    &atlas.pages[..]
                }
            });
        for &image in pages.clone() {
            available(image).hash(&mut hash);
        }
        let page_revisions =
            pages.map(|&h| assets.images.as_ref().map(|images| images.slot_revision(h)));
        let key = hash.finish();
        let revisions = revisions.chain(page_revisions);
        let cached = self.entries.entry(entity).or_insert_with(|| CachedText {
            key: !key,
            revisions: Vec::new(),
            layout: TextLayout2d::default(),
        });
        if cached.key == key && cached.revisions.iter().copied().eq(revisions.clone()) {
            stats.cache_hits += 1;
        } else {
            stats.cache_misses += 1;
            let fallbacks: Vec<_> = text
                .fallback_fonts
                .iter()
                .filter_map(|&h| assets.font(h))
                .collect();
            cached
                .layout
                .layout_with_fallbacks(text, font, &fallbacks, available);
            cached.key = key;
            cached.revisions.clear();
            cached.revisions.extend(revisions);
        }
        &cached.layout
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphDiagnostic {
    pub entity: Entity,
    pub image: Handle<ImageAsset>,
    pub format: Option<ImageFormat>,
    pub reason: GlyphResidencyError,
}

impl SpriteAssets<'_> {
    fn available(&self, h: Handle<ImageAsset>) -> bool {
        self.images.as_deref().is_some_and(|images| {
            crate::published_asset(images, self.states.as_deref(), h).is_some()
        })
    }
    pub(super) fn capture(&self, h: Handle<ImageAsset>) -> Option<PreparedImageSnapshot> {
        PreparedImageSnapshot::capture(h, self.images.as_deref()?, self.states.as_deref()?)
    }
    pub(super) fn pressure(&self, cursor: &mut u64) -> MemoryPressureLevel {
        use nara_core::MemoryDomainClass::{CpuLinear, GpuResident};
        use nara_window::{ApplicationPhase, MemoryPressureLevel as Platform};
        let map = |level| match level {
            Platform::Normal => MemoryPressureLevel::Nominal,
            Platform::Warning => MemoryPressureLevel::Elevated,
            Platform::Critical => MemoryPressureLevel::Critical,
        };
        let mut level = self
            .ledger
            .as_ref()
            .map_or(MemoryPressureLevel::Nominal, |l| {
                l.0.pressure(CpuLinear).max(l.0.pressure(GpuResident))
            });
        #[cfg(feature = "wgpu")]
        if let Some(p) = &self.pressure {
            level = level.max(p.0);
        }
        if let Some(state) = &self.platform {
            if !state.is_foreground {
                return MemoryPressureLevel::Critical;
            }
            level = level.max(map(state.memory_pressure));
        }
        if let Some(machine) = &self.lifecycle {
            if matches!(
                machine.application(),
                ApplicationPhase::Background | ApplicationPhase::Suspended
            ) {
                return MemoryPressureLevel::Critical;
            }
            let (serial, current, peak) = machine.cache_trims_since(*cursor);
            *cursor = serial;
            level = level.max(map(current.unwrap_or_default())).max(map(peak));
        }
        level
    }
}

/// Metadata only. The ordinary prepared image is the only owner of the pixels.
#[derive(Debug)]
pub(crate) struct AtlasPage {
    keys: Vec<GlyphCacheKey>,
    retired: std::sync::atomic::AtomicBool,
    digest: Option<[u8; 32]>,
    bytes: u64,
    revision: Option<AssetSlotRevision>,
    image: Handle<ImageAsset>,
    image_revision: AssetSlotRevision,
}
impl AtlasPage {
    fn admit(&self, store: &mut GlyphPageStore) -> Result<GlyphPageRef, GlyphResidencyError> {
        match self.digest {
            Some(d) => store.register_static_page(&self.keys, self.bytes, d),
            None => store.insert_dynamic_page(&self.keys, self.bytes),
        }
    }
    #[cfg(feature = "wgpu")]
    pub(crate) fn pin(
        &self,
        store: &mut GlyphPageStore,
        id: nara_render_data::GlyphSubmissionId,
    ) -> Result<(), GlyphResidencyError> {
        let key = &self.keys[0];
        let reference = store.reference(key).map_or_else(|| self.admit(store), Ok)?;
        store.pin_page_for_submission(reference, id)?;
        // An old retained packet may outlive the asset slot. Keep just its
        // submission lease and never republish that revision to later lookups.
        if self.retired.load(std::sync::atomic::Ordering::Relaxed) {
            store.invalidate_font(key.instance);
        }
        Ok(())
    }
}
#[derive(Default, Debug, Clone)]
pub(crate) struct GlyphFrame {
    pub(crate) cache: Option<GlyphResidencyCache>,
    pub(crate) pages: Vec<Arc<AtlasPage>>,
}
impl GlyphFrame {
    #[cfg(all(test, feature = "wgpu", panic = "unwind"))]
    pub(crate) fn dynamic_pages(budget: u64, sizes: &[u64]) -> Self {
        let images = nara_asset::Assets::<ImageAsset>::default();
        let pages = sizes
            .iter()
            .enumerate()
            .map(|(index, &bytes)| {
                let image = nara_asset::allocate_anonymous_handle().unwrap();
                let key = GlyphCacheKey::new(
                    GlyphFontInstanceKey([0; 32]),
                    index as u32,
                    GlyphRasterLane::PixelCrisp,
                    16.,
                    0,
                )
                .unwrap();
                Arc::new(AtlasPage {
                    keys: vec![key],
                    retired: Default::default(),
                    digest: None,
                    bytes,
                    revision: None,
                    image,
                    image_revision: images.slot_revision(image),
                })
            })
            .collect();
        Self {
            cache: Some(GlyphResidencyCache::new(budget)),
            pages,
        }
    }
    pub(in crate::sprite_render) fn clear(&mut self) {
        self.cache = None;
        self.pages.clear();
    }
}
#[derive(Debug, Default)]
pub(super) struct GlyphRegistry {
    pages: HashMap<(Option<Handle<FontAtlas2d>>, u8), Arc<AtlasPage>>,
    indices: HashMap<GlyphFontInstanceKey, usize>,
    serial: u64,
    pub(super) draws: Vec<GlyphDraw>,
}
impl GlyphRegistry {
    pub(super) fn begin(&mut self, assets: &SpriteAssets, pressure: MemoryPressureLevel) {
        self.indices.clear();
        self.draws.clear();
        if pressure == MemoryPressureLevel::Critical {
            self.draws.shrink_to(256);
        }
        let mut store = assets.residency.lock();
        store.apply_memory_pressure(pressure);
        self.pages.retain(|&(handle, _), page| {
            let unchanged = handle.is_none_or(|h| {
                assets.font(h).is_some()
                    && assets.fonts.as_ref().map(|f| f.slot_revision(h)) == page.revision
            }) && assets
                .images
                .as_ref()
                .is_some_and(|i| i.slot_revision(page.image) == page.image_revision)
                && assets.available(page.image);
            if !unchanged {
                store.invalidate_font(page.keys[0].instance);
            }
            // Release the key table on eviction. Only already-frozen packets may
            // keep an old page alive, and only for their own submission.
            let keep = unchanged && store.reference(&page.keys[0]).is_some();
            if !keep {
                page.retired
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            keep
        });
    }
    pub(super) fn prepare(
        &mut self,
        entity: Entity,
        text: &Text2d,
        font: &FontAtlas2d,
        layout: &TextLayout2d,
        assets: &SpriteAssets,
        snapshot: &mut crate::sprite_render::types::SpriteSnapshot,
    ) -> Result<(), GlyphDiagnostic> {
        self.draws.clear();
        let primary = text.font.and_then(|h| {
            assets.font(h).map(|_| h).or_else(|| {
                text.fallback_fonts
                    .iter()
                    .copied()
                    .find(|&f| assets.font(f).is_some())
            })
        });
        if !font.px_size.is_finite()
            || font.px_size <= 0.
            || !font.line_height.is_finite()
            || font.line_height <= 0.
            || !font.ascent.is_finite()
        {
            let image = font.page_image(0).unwrap_or(font.image);
            return Err(GlyphDiagnostic {
                entity,
                image,
                format: assets.capture(image).map(|p| p.resource().format()),
                reason: GlyphResidencyError::InvalidRaster,
            });
        }
        let mut store = assets.residency.lock();
        for glyph in &layout.glyphs {
            let handle = if glyph.atlas_index == 0 {
                primary
            } else {
                text.fallback_fonts
                    .iter()
                    .copied()
                    .filter(|&h| assets.font(h).is_some())
                    .nth(glyph.atlas_index - 1)
            };
            let atlas = handle.and_then(|h| assets.font(h)).unwrap_or(font);
            let image = glyph.image;
            let page = snapshot.pin_image(image, |h| assets.capture(h));
            let error = |reason| GlyphDiagnostic {
                entity,
                image,
                format: page.map(|p| p.resource().format()),
                reason,
            };
            let src = page
                .ok_or_else(|| error(GlyphResidencyError::InvalidPage))?
                .resource();
            let shading = shading(glyph, atlas, src).map_err(error)?;
            let slot = (handle, glyph.page);
            let record = match self.pages.entry(slot) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    self.serial += 1;
                    // Runtime atlases can have different UVs and lanes on the
                    // same image. Namespace the page by slot and registration.
                    let mut id = src.content_hash().as_bytes();
                    id[..8].copy_from_slice(
                        &handle
                            .map_or(image.id().raw(), |h| h.id().raw())
                            .to_le_bytes(),
                    );
                    id[8..16].copy_from_slice(&self.serial.to_le_bytes());
                    let keys = atlas
                        .glyphs
                        .iter()
                        .map(|(&ch, m)| (u32::from(ch), m))
                        .chain(atlas.missing_glyph.iter().map(|m| (u32::MAX, m)))
                        .filter(|(_, m)| m.page == glyph.page)
                        .map(|(ch, _)| {
                            GlyphCacheKey::new(
                                GlyphFontInstanceKey(id),
                                ch,
                                atlas.lane,
                                atlas.px_size,
                                0,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(error)?;
                    entry.insert(Arc::new(AtlasPage {
                        retired: Default::default(),
                        keys,
                        digest: (!atlas.dynamic).then(|| src.content_hash().as_bytes()),
                        bytes: src.pixel_len() as u64,
                        revision: handle
                            .and_then(|h| assets.fonts.as_ref().map(|f| f.slot_revision(h))),
                        image,
                        image_revision: assets.images.as_ref().unwrap().slot_revision(image),
                    }))
                }
            };
            let key = GlyphCacheKey {
                glyph_id: glyph.glyph_id,
                ..record.keys[0]
            };
            if store.lookup(&key).is_none() {
                record.admit(&mut store).map_err(error)?;
            }
            let frame = &mut snapshot.glyphs;
            let page = *self.indices.entry(key.instance).or_insert_with(|| {
                frame
                    .cache
                    .get_or_insert_with(|| (*assets.residency).clone());
                frame.pages.push(record.clone());
                frame.pages.len() - 1
            });
            self.draws.push(GlyphDraw {
                page,
                shading,
                crisp: glyph.lane == GlyphRasterLane::PixelCrisp,
            });
        }
        Ok(())
    }
}
fn shading(
    glyph: &PositionedGlyph2d,
    atlas: &FontAtlas2d,
    src: &nara_render_core::image::PreparedImageResource,
) -> Result<Option<GlyphShading>, GlyphResidencyError> {
    use GlyphResidencyError::InvalidPage;
    let extent = src.extent();
    if atlas
        .bitmap_dimensions
        .is_some_and(|d| d.map(u32::from) != [extent.width, extent.height])
        || !glyph.region.is_valid_uv()
        || !glyph.center.is_finite()
        || !glyph.size.is_finite()
    {
        return Err(InvalidPage);
    }
    let range_q6 = match glyph.lane {
        GlyphRasterLane::SignedDistanceField(s) => s.distance_range_px_q6(),
        _ => 0,
    };
    let channel = match glyph.channel_mask {
        GlyphChannelMask::RED => 0,
        GlyphChannelMask::GREEN => 1,
        GlyphChannelMask::BLUE => 2,
        GlyphChannelMask::ALPHA => 3,
        GlyphChannelMask::RGBA if range_q6 == 0 => return Ok(None),
        _ => return Err(InvalidPage),
    };
    let components = match src.format() {
        ImageFormat::Bc4 => 1,
        ImageFormat::Bc5 => 2,
        ImageFormat::Etc2Rgb8Unorm | ImageFormat::Etc2Rgb8UnormSrgb => 3,
        _ => 4,
    };
    if channel >= components {
        return Err(InvalidPage);
    }
    Ok(Some(GlyphShading {
        channel,
        range_q6,
        srgb: channel != 3 && src.color_space() == ImageColorSpace::Srgb,
    }))
}
