use super::{BTreeMap, Surface, UiId, UiSurfaceMode, UiTextRenderSettings};
use nara_core::MemoryPressureLevel;

impl Surface {
    pub(super) fn render_settings(&self) -> UiTextRenderSettings {
        UiTextRenderSettings {
            atlas_budget: self.effective_atlas_budget,
            ..self.text_settings
        }
    }
}

/// Screen and world overlays have separate GPU caches but share this ordered mount table.
/// Fret grows pages within max_bytes, so a fractional full page remains usable.
pub(super) fn partition(
    surfaces: &mut BTreeMap<UiId, Surface>,
    cap: Option<u64>,
    pressure: MemoryPressureLevel,
) {
    let count = surfaces.len() as u64;
    if count == 0 {
        return;
    }
    let scale = |bytes: u64| match pressure {
        MemoryPressureLevel::Nominal => bytes,
        MemoryPressureLevel::Elevated => bytes.div_ceil(2),
        MemoryPressureLevel::Critical => bytes.div_ceil(4),
    };
    let screen = |s: &Surface| matches!(s.mode, UiSurfaceMode::ScreenOverlay { .. });
    let mut screen_rank = 0;
    let mut other_rank = surfaces.values().filter(|s| screen(s)).count() as u64;
    for surface in surfaces.values_mut() {
        let rank = if screen(surface) {
            &mut screen_rank
        } else {
            &mut other_rank
        };
        let mut budget = surface.text_settings.atlas_budget;
        let share = cap.map_or_else(
            || scale(budget.max_bytes),
            |total| {
                let total = scale(total);
                total / count + u64::from(*rank < total % count)
            },
        );
        *rank += 1;
        budget.max_bytes = budget.max_bytes.min(share);
        surface.effective_atlas_budget = budget;
    }
}
