//! Transactional `UiLivePreviewMode::LivePreview` Fret HUD (`hud.fret` / `hud.fretb`) for
//! continuous season scrubbing (`0.0..4.0`), target seasons, transition speed, time-of-day,
//! camera shots, painterly/ink raw-PBR toggles, plus keyboard shortcuts.
//!
//! Owned by Wave 21D Track 2.

#![allow(dead_code)]

use nara::prelude::*;

use crate::DemoResult;

pub fn install_hud(_app: &mut App) -> DemoResult<()> {
    Ok(())
}
