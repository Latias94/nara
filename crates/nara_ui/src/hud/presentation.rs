use std::collections::HashMap;

use nara_ecs::{DetectChangesMut, Entity, World};
use nara_render_core::gpu::WgpuRenderError;
use nara_window::{CursorIcon, Window, WindowCursorHint, WindowId, WindowImeRect, WindowImeState};

use crate::{
    UiSurfaceId,
    presentation::{
        UiCursorHint, clear_presented_ui_frame, publish_presented_frame, ui_surface_window_input,
        withdraw_presented_ui_frame,
    },
};

use super::{DesktopHudPresentation, HudDrawError, HudPresentation, PresentedHudFrame};

#[derive(Default)]
pub(super) struct WindowHud {
    attached: HashMap<WindowId, UiSurfaceId>,
}

impl WindowHud {
    pub(super) fn publish(
        &mut self,
        world: &mut World,
        window: WindowId,
        frame_index: u64,
        outcome: Result<Option<HudPresentation>, HudDrawError>,
    ) -> Result<(), WgpuRenderError> {
        let (latest, last_error) = match outcome {
            Ok(Some(hud)) => {
                let surface = hud.frame.environment().surface_id();
                if let Some(previous) = self.attached.iter().find_map(|(&owner, &attached)| {
                    (owner != window && attached == surface).then_some(owner)
                }) {
                    self.detach_window(world, previous);
                }
                if self.attached.get(&window) != Some(&surface) {
                    self.detach_window(world, window);
                }
                publish_presented_frame(world, &hud.frame, frame_index)
                    .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
                self.attached.insert(window, surface);
                (
                    Some(PresentedHudFrame {
                        window,
                        frame_index,
                        glyph_count: hud.glyph_count,
                    }),
                    None,
                )
            }
            rejected => {
                self.detach_window(world, window);
                (None, rejected.err())
            }
        };
        world.insert_resource(DesktopHudPresentation { latest, last_error });
        Ok(())
    }

    pub(super) fn invalidate(&self, world: &mut World, window: WindowId) {
        if let Some(&surface) = self.attached.get(&window) {
            clear_presented_ui_frame(world, surface);
        }
    }

    pub(super) fn detach(&mut self, world: &mut World) {
        for (window, surface) in self.attached.drain() {
            withdraw_window(world, window, surface);
        }
    }

    fn detach_window(&mut self, world: &mut World, window: WindowId) {
        if let Some(surface) = self.attached.remove(&window) {
            withdraw_window(world, window, surface);
        }
    }

    pub(super) fn sync_input(&self, world: &mut World) {
        for (&window, &surface) in &self.attached {
            sync_window_input(world, window, Some(surface));
        }
    }
}

fn withdraw_window(world: &mut World, window: WindowId, surface: UiSurfaceId) {
    withdraw_presented_ui_frame(world, surface);
    sync_window_input(world, window, None);
}

fn sync_window_input(world: &mut World, id: WindowId, surface: Option<UiSurfaceId>) {
    let entity = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .find_map(|(entity, window)| (window.id == id).then_some(entity));
    let Some(entity) = entity else { return };
    let intent = surface
        .and_then(|surface| ui_surface_window_input(world, surface))
        .unwrap_or_default();
    let mut window = world.entity_mut(entity);
    if let Some(mut hint) = window.get_mut::<WindowCursorHint>() {
        hint.set_if_neq(match intent.cursor {
            UiCursorHint::Default => WindowCursorHint::Inherit,
            UiCursorHint::Pointer => WindowCursorHint::Fallback(CursorIcon::Pointer),
            UiCursorHint::Text => WindowCursorHint::Override(CursorIcon::Text),
        });
    }
    if let Some(mut ime) = window.get_mut::<WindowImeState>() {
        let candidate_rect = intent.ime_candidate_rect.map(|rect| {
            WindowImeRect::new(
                [rect.origin().x(), rect.origin().y()],
                [rect.size().width(), rect.size().height()],
            )
        });
        ime.set_if_neq(WindowImeState {
            enabled: intent.ime_enabled,
            candidate_rect,
        });
    }
}

#[cfg(test)]
mod tests;
