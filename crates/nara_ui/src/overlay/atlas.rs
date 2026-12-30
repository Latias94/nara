use super::{DrawCmd, DrawList, DrawListCacheKey, Surface, UiTextRenderSettings};
use nara_render_core::gpu::MIN_GLYPH_ATLAS_BYTES;

impl Surface {
    pub(super) fn render_settings(&self) -> UiTextRenderSettings {
        UiTextRenderSettings {
            atlas_budget: self.effective_atlas_budget,
            ..self.text_settings
        }
    }
}

pub(super) fn drawable(settings: UiTextRenderSettings) -> bool {
    settings.atlas_budget.max_pages > 0 && settings.atlas_budget.max_bytes >= MIN_GLYPH_ATLAS_BYTES
}

/// Keep command indices and side tables intact for clips, layers and non-text draws.
#[derive(Default)]
pub(super) struct DeferredGlyphs(Option<(DrawListCacheKey, DrawList)>);
impl DeferredGlyphs {
    pub(super) fn without_text(&mut self, source: &DrawList) -> &DrawList {
        let key = source.cache_key();
        if self.0.as_ref().is_none_or(|(previous, _)| *previous != key) {
            let mut list = source.clone();
            for cmd in list.commands_mut() {
                if let DrawCmd::GlyphRun { source, color, .. } = cmd {
                    *source = fret_render::GlyphRunSource::Text { start: 0, count: 0 };
                    color.a = 0.;
                }
            }
            self.0 = Some((key, list));
        }
        &self.0.as_ref().unwrap().1
    }
}
