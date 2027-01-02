use std::collections::{BTreeMap, BTreeSet, HashMap};

use fret_core::{InputEvent, PointerButton, PointerId, SeatId, input::Modifiers};
use nara_app::RealTime;
use nara_core::Vec2;
use nara_ecs::{DetectChangesMut, Local, NonSend, Query, Res, ResMut, Resource, SystemParam};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, TouchPhase,
};
use nara_render_core::{
    PresentedRay3d, RenderFrameSourceGeneration, RenderPresentationStamp, RenderTarget,
    RenderViewId, WorldPointer, runtime_integration::WorldPointerHits3d,
};
use nara_window::{Window, WindowCursorHint, WindowId, WindowImeClient, WindowImeState};

use crate::{
    Ui, UiId, UiSurfaceMode,
    input_route::{
        NavigationRoute, UiNavigationRepeatSettings, cursor_hint, mouse_button, wheel_delta,
    },
    overlay::{PanelOrder, window_ime},
    surface::Surface,
};

use super::{ActiveUiSeats, Output, ScreenRoutes, UiInputSeats, UiPointerState, navigation_edge};

mod candidates;
mod keyboard;
mod pointer;
mod routing;

use candidates::{Batch, Candidate};
use keyboard::KeyboardBatch;
use pointer::{Intent, Pointer, exit, pointer_intent};
pub(super) use routing::route_world_ui;

#[derive(Default, Resource)]
pub(crate) struct WorldUiRoutes {
    seats: (InputSeatId, UiInputSeats),
    active: BTreeMap<(WindowId, InputSeatId, Pointer), Route>,
    stale: BTreeMap<WindowId, RenderPresentationStamp>,
    retired: BTreeSet<WindowId>,
    dirty_cursors: BTreeSet<WindowId>,
    navigation: BTreeMap<(WindowId, InputSeatId), NavigationRoute>,
    ime_windows: BTreeSet<WindowId>,
    /// Tracks `(effective_focused, last_native_focused)` per window so synthetic
    /// `InputWindowEvent::Focused` edges stay consistent with `FretOverlay::on_frame_presented`
    /// even when a headless/Xvfb window never receives native WM focus, while any native
    /// `Window.focused` transition immediately resynchronizes the effective state.
    window_focus: HashMap<WindowId, (bool, bool)>,
}

impl WorldUiRoutes {
    #[cfg(test)]
    pub(crate) fn navigation_for_test(
        &mut self,
    ) -> &mut BTreeMap<(WindowId, InputSeatId), NavigationRoute> {
        &mut self.navigation
    }
    pub(crate) fn revoke_occluded(
        &mut self,
        ui: &crate::Ui,
        menus: &crate::navigation::MenuScopes,
        window: WindowId,
        seat: InputSeatId,
    ) {
        let mut surfaces = ui.surfaces.borrow_mut();
        for (&id, surface) in surfaces.iter_mut() {
            if surface.route_owner == Some((window, seat)) && !menus.admits(window, seat, id, false)
            {
                surface.routing.invalidate_geometry(window, |event| {
                    surface.document.dispatch(event);
                });
            }
        }
        self.active.retain(|&(w, s, pointer), route| {
            if (w, s) != (window, seat) || menus.admits(window, seat, route.ui, false) {
                return true;
            }
            if let Some(surface) = surfaces.get_mut(&route.ui) {
                surface
                    .document
                    .dispatch(InputEvent::PointerCancel { id: pointer.id() });
            }
            self.dirty_cursors.insert(window);
            false
        });
    }
    pub(crate) fn reset_navigation(&mut self, window: WindowId, seat: InputSeatId) {
        self.navigation.remove(&(window, seat));
    }
    pub(crate) fn window_focused(&self, window: WindowId, native_focused: bool) -> bool {
        !self.retired.contains(&window)
            && self
                .window_focus
                .get(&window)
                .map_or(native_focused, |&(effective, last_native)| {
                    if last_native != native_focused {
                        native_focused
                    } else {
                        effective
                    }
                })
    }

    #[cfg(test)]
    pub(crate) fn record_synthetic_focus(&mut self, window: WindowId, focused: bool, native: bool) {
        self.window_focus.insert(window, (focused, native));
    }
}

#[derive(SystemParam)]
pub(super) struct RoutingSettings<'w> {
    metrics: Option<Res<'w, nara_window::WindowViewportRegistry>>,
    causal: Option<ResMut<'w, nara_input::InputCausalState>>,
    controls: ResMut<'w, nara_input::VirtualControls>,
    seats: ActiveUiSeats<'w>,
    state: ResMut<'w, UiPointerState>,
    time: Res<'w, RealTime>,
    repeat: Res<'w, UiNavigationRepeatSettings>,
    maps: Res<'w, nara_input::ActionMaps>,
    menus: Option<Res<'w, crate::navigation::MenuScopes>>,
    tooltips: Option<Res<'w, crate::TooltipStackState>>,
    capture: Res<'w, nara_input::InputCapture>,
}

#[derive(SystemParam)]
pub(super) struct Projection<'w, 's> {
    handles: Option<Res<'w, nara_window::backend::BackendWindowHandles>>,
    pointer: WorldPointer<'w, 's>,
    queries: Option<Res<'w, WorldPointerHits3d>>,
    screen: Res<'w, ScreenRoutes>,
    scratch: Local<'s, RouteScratch>,
}

#[derive(Default)]
struct RouteScratch {
    seen_windows: BTreeSet<WindowId>,
    candidates: Vec<Candidate>,
    keyboard_targets: Vec<UiId>,
}

type Surfaces = BTreeMap<UiId, Surface>;

#[derive(Clone, Copy)]
struct Route {
    ui: UiId,
    view: RenderViewId,
    source_generation: RenderFrameSourceGeneration,
    point: Vec2,
    captured: bool,
}

#[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
#[path = "../../tests/unit/world_input.rs"]
mod tests;
