use super::{Entity, FontAtlas2d, SpriteAssets, Text2d, bevy_ecs};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageContentHash, ImageFormat};
use nara_core::MemoryPressureLevel;
use nara_render_core::image::PreparedImageSnapshot;
use nara_render_data::{GlyphChannelMask, GlyphRasterLane, PositionedGlyph2d, TextLayout2d};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Text2dLayoutStats {
    pub cache_hits: usize,
    pub cache_misses: usize,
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
        assets
            .residency
            .as_ref()
            .map(|cache| cache.generation())
            .hash(&mut hash);
        let key = hash.finish();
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
        let page_revisions = std::iter::once(font)
            .chain(text.fallback_fonts.iter().filter_map(|&h| assets.font(h)))
            .flat_map(|atlas| {
                if atlas.pages.is_empty() {
                    std::slice::from_ref(&atlas.image)
                } else {
                    &atlas.pages[..]
                }
            })
            .map(|&h| assets.images.as_ref().map(|images| images.slot_revision(h)));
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
            cached.layout.layout_with_fallbacks(text, font, &fallbacks);
            cached.key = key;
            cached.revisions.clear();
            cached.revisions.extend(revisions);
        }
        &cached.layout
    }
}

// Keep the stock sprite ABI. Unpack the raw coverage byte before sRGB decoding,
// then share the immutable white/alpha image across every glyph using this plane.
type CoverageKey = (ImageContentHash, GlyphChannelMask, Option<u32>);
#[derive(Debug, Default)]
pub(super) struct CoveragePages {
    pages: HashMap<CoverageKey, (Arc<ImageAsset>, bool)>,
}

#[derive(Debug, thiserror::Error)]
#[error("packed glyphs require a resident RGBA8 page and a valid distance range")]
pub(super) struct InvalidGlyphPage;

impl CoveragePages {
    pub(super) fn resolve(
        &mut self,
        page: &PreparedImageSnapshot,
        glyph: &PositionedGlyph2d,
    ) -> Result<Option<Arc<ImageAsset>>, InvalidGlyphPage> {
        let range = match glyph.lane {
            GlyphRasterLane::SignedDistanceField {
                distance_range_px, ..
            } if distance_range_px.is_finite() && distance_range_px > 0. => Some(distance_range_px),
            GlyphRasterLane::SignedDistanceField { .. } => return Err(InvalidGlyphPage),
            _ if !glyph.channel_mask.is_single_channel() => return Ok(None),
            _ => None,
        };
        let src = page.resource();
        let key = (
            src.content_hash(),
            glyph.channel_mask,
            range.map(f32::to_bits),
        );
        if let Some((image, used)) = self.pages.get_mut(&key) {
            *used = true;
            return Ok(Some(image.clone()));
        }
        if src.format() != ImageFormat::Rgba8 || src.is_streamable() {
            return Err(InvalidGlyphPage);
        }
        let plane = glyph
            .channel_mask
            .channel_weights()
            .iter()
            .position(|&weight| weight > 0.)
            .ok_or(InvalidGlyphPage)?;
        let mut pixels = src.image().resident_base_mip().bytes.to_vec();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let value = pixel[plane];
            let alpha = range.map_or(value, |r| {
                ((value as f32 - 127.5) * r + 127.5).round().clamp(0., 255.) as u8
            });
            *pixel = [255, 255, 255, alpha];
        }
        let image = Arc::new(
            ImageAsset::new(
                src.extent(),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                pixels,
            )
            .map_err(|_| InvalidGlyphPage)?,
        );
        self.pages.insert(key, (image.clone(), true));
        Ok(Some(image))
    }
    pub(super) fn finish_frame(&mut self, pressure: MemoryPressureLevel) {
        self.pages.retain(|_, (_, used)| {
            std::mem::take(used) && pressure != MemoryPressureLevel::Critical
        });
    }
}
