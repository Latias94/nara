use super::{Entity, FontAtlas2d, SpriteAssets, Text2d, bevy_ecs};
use nara_render_data::TextLayout2d;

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
