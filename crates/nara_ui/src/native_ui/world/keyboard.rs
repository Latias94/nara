use fret_core::{InputEvent, InputResponse, SeatId, input::KeyCode};
use nara_input::InputSeatId;
use nara_render_core::RenderPresentationStamp;
use nara_window::WindowId;

use crate::{UiId, surface::Surface};

use super::{ActiveUiSeats, Output, Surfaces};

pub(super) struct KeyboardBatch<'a, 'w> {
    window: WindowId,
    seat: InputSeatId,
    world_stamp: Option<RenderPresentationStamp>,
    seats: &'a ActiveUiSeats<'w>,
    menus: Option<&'a crate::navigation::MenuScopes>,
    screens: &'a [UiId],
}

impl<'a, 'w> KeyboardBatch<'a, 'w> {
    pub(super) fn new(
        window: WindowId,
        seat: InputSeatId,
        world_stamp: Option<RenderPresentationStamp>,
        seats: &'a ActiveUiSeats<'w>,
        menus: Option<&'a crate::navigation::MenuScopes>,
        screens: &'a [UiId],
    ) -> Self {
        Self {
            window,
            seat,
            world_stamp,
            seats,
            menus,
            screens,
        }
    }

    pub(super) fn find_targets(&self, surfaces: &Surfaces, gamepad: bool, targets: &mut Vec<UiId>) {
        targets.clear();
        let assigned = self.seats.target(self.seat);
        let eligible = |id| {
            assigned.is_none_or(|assigned| assigned == id)
                && (gamepad || self.seats.pointer_seat(id) == Some(self.seat))
                && self
                    .menus
                    .is_none_or(|menus| menus.admits(self.window, self.seat, id, true))
        };
        let focused = |id, surface: &Surface| {
            let tree = surface.document.tree();
            (gamepad && tree.focused_for_seat(SeatId(self.seat.get())).is_some())
                || (self.seats.pointer_seat(id) == Some(self.seat) && tree.focused().is_some())
        };
        let screen_eligible = |id: UiId| {
            eligible(id)
                && surfaces.get(&id).is_some_and(|surface| {
                    surface.routing.endpoint_available()
                        && surface
                            .route_owner
                            .is_some_and(|(owner, _)| owner == self.window)
                })
        };
        if let Some(modal_screen) = self.screens.iter().copied().find(|&id| {
            screen_eligible(id)
                && surfaces
                    .get(&id)
                    .is_some_and(Surface::has_interactive_modal)
        }) {
            targets.push(modal_screen);
            return;
        }
        if let Some(stamp) = self.world_stamp
            && let Some(id) = surfaces.iter().rev().find_map(|(&id, surface)| {
                (eligible(id)
                    && (focused(id, surface) || assigned == Some(id))
                    && surface
                        .world_focus_presentation(self.window, stamp)
                        .is_some())
                .then_some(id)
            })
        {
            targets.push(id);
            return;
        }
        targets.extend(
            self.screens
                .iter()
                .copied()
                .filter(|&id| screen_eligible(id)),
        );
        if let Some(index) = targets.iter().position(|&id| {
            surfaces
                .get(&id)
                .is_some_and(|surface| focused(id, surface))
        }) {
            targets[..=index].rotate_right(1);
        }
    }

    pub(super) fn dispatch(
        &self,
        surfaces: &mut Surfaces,
        output: &mut Output,
        targets: &[UiId],
        event: InputEvent,
        gamepad: Option<u64>,
    ) -> (InputResponse, Option<UiId>) {
        let mut response = InputResponse::default();
        for &id in targets {
            let Some(surface) = surfaces.get_mut(&id) else {
                continue;
            };
            let world_view = self
                .world_stamp
                .and_then(|stamp| surface.world_focus_presentation(self.window, stamp))
                .map(|presented| presented.view.id);
            if world_view.is_some() {
                restore_window_focus(output, id, surface);
            }
            let seat = SeatId(self.seat.get());
            let binding_generation = surface.binding_generation;
            let result = if let InputEvent::KeyDown { stroke, .. } = &event
                && stroke.key == KeyCode::Tab
                && !stroke.modifiers.ctrl
                && !stroke.modifiers.alt
                && !stroke.modifiers.meta
            {
                let result = surface
                    .document
                    .tab_focus_for_seat(seat, stroke.modifiers.shift);
                output.drain(id, &mut surface.document, binding_generation, gamepad);
                result
            } else {
                let mut routed = event.clone();
                // A native keyboard can own the primary text/pointer cursor while a
                // controller for the same input seat navigates another surface.
                if gamepad.is_none()
                    && surface.document.tree().focused().is_some()
                    && let InputEvent::Navigate { seat, .. }
                    | InputEvent::Confirm { seat, .. }
                    | InputEvent::Cancel { seat, .. } = &mut routed
                {
                    *seat = SeatId::PRIMARY;
                }
                output.dispatch(
                    id,
                    &mut surface.document,
                    binding_generation,
                    routed,
                    gamepad,
                )
            };
            if let Some(view) = world_view
                && surface.document.tree().focused().is_some()
            {
                surface.world_focus = Some((self.window, view));
            }
            if result.consumed {
                return (result, Some(id));
            }
            response.accepts_text |= result.accepts_text;
        }
        (response, None)
    }
}

pub(super) fn restore_window_focus(output: &mut Output, id: UiId, surface: &mut Surface) {
    if !surface
        .document
        .tree()
        .window_has_focus(surface.document.root())
    {
        let binding_generation = surface.binding_generation;
        output.dispatch(
            id,
            &mut surface.document,
            binding_generation,
            InputEvent::WindowFocus(true),
            None,
        );
    }
}
