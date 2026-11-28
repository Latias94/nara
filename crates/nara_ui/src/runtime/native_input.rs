use crate::{
    UiImeCaret, UiSurfaceId,
    interaction::live_target,
    kernel::{UiFrame, UiRect},
};
use nara_ecs::World;

use super::{UiTarget, UiTargetKind, state};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UiCursorHint {
    #[default]
    Default,
    Pointer,
    Text,
}

/// Native input intent for a game UI surface. Candidate geometry uses logical client pixels.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct UiWindowInput {
    pub cursor: UiCursorHint,
    /// A live text focus can keep IME enabled while the surface awaits its next presentation.
    pub ime_enabled: bool,
    /// Geometry from the currently presented frame, when available.
    pub ime_candidate_rect: Option<UiRect>,
}

/// Reads live text focus and native geometry from the current presentation.
/// A window without a UI surface has no UI-owned native input intent.
pub fn ui_surface_window_input(world: &World, surface: UiSurfaceId) -> Option<UiWindowInput> {
    let surface = state(world).ok()?.surfaces.get(&surface)?;
    let mut intent = UiWindowInput::default();
    let Some(accepted) = surface.presentation.last_frame() else {
        return Some(intent);
    };
    let Some(bindings) = &accepted.bindings else {
        return Some(intent);
    };
    let geometry = surface
        .presentation
        .frame()
        .filter(|_| surface.interaction.geometry_is_current());
    let text_target = |target: &UiTarget| {
        target.binding.kind == UiTargetKind::TextInput
            || (world.get::<UiImeCaret>(target.binding.entity).is_some()
                && bindings.projected.ime_carets.contains_key(&target.key))
    };
    if let Some(frame) = geometry
        && let Some(target) = surface
            .interaction
            .captured_target()
            .into_iter()
            .chain(surface.interaction.hovered.as_ref())
            .find(|target| live_target(world, frame, target))
    {
        intent.cursor = if text_target(target) {
            UiCursorHint::Text
        } else {
            UiCursorHint::Pointer
        };
    }
    if let Some(target) = &surface.interaction.focused
        && live_target(world, accepted, target)
        && text_target(target)
    {
        intent.ime_enabled = true;
        intent.ime_candidate_rect = geometry.and_then(|frame| {
            let caret = *bindings.projected.ime_carets.get(&target.key)?;
            client_caret_rect(frame, target, caret)
        });
    }
    Some(intent)
}

fn client_caret_rect(frame: &UiFrame, target: &UiTarget, local: UiRect) -> Option<UiRect> {
    let layout = frame
        .layouts()
        .iter()
        .find(|fact| fact.key() == Some(&target.key))?;
    let node = layout.rect().origin();
    let caret = UiRect::from_origin_size(
        node.x() + local.origin().x(),
        node.y() + local.origin().y(),
        local.size().width(),
        local.size().height(),
    )?;
    let transform = frame.environment().content_transform();
    let caret = caret.intersect(transform.authored_bounds())?;
    let caret = match layout.clip_rect() {
        Some(clip) => caret.intersect(clip)?,
        None => caret,
    };
    let origin = transform.authored_to_physical(caret.origin())?;
    let dpi = transform.platform_scale_factor();
    let scale = transform.content_scale_factor() / dpi;
    UiRect::from_origin_size(
        origin.x() / dpi,
        origin.y() / dpi,
        caret.size().width() * scale,
        caret.size().height() * scale,
    )
}
