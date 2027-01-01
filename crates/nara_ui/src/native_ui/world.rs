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

mod keyboard;
use keyboard::KeyboardBatch;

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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pointer {
    Mouse,
    Touch(u64),
}

impl Pointer {
    fn id(self) -> PointerId {
        match self {
            Self::Mouse => PointerId::Mouse,
            Self::Touch(id) => PointerId::Touch(id),
        }
    }
}

#[derive(Clone, Copy)]
struct Route {
    ui: UiId,
    view: RenderViewId,
    source_generation: RenderFrameSourceGeneration,
    point: Vec2,
    captured: bool,
}

#[derive(Clone, Copy)]
struct Candidate {
    order: PanelOrder,
    ray_distance: f32,
    point: Vec2,
}

enum Intent {
    Move,
    Down(PointerButton),
    Up(PointerButton),
    Wheel([f32; 2], Modifiers),
    Cancel,
}

impl Intent {
    fn event(&self, id: PointerId, point: Vec2, previous: Vec2) -> InputEvent {
        let point_array = point.to_array();
        match *self {
            Self::Move => InputEvent::PointerMove {
                id,
                point: point_array,
                delta: (point - previous).to_array(),
            },
            Self::Down(button) => InputEvent::PointerDown {
                id,
                point: point_array,
                button,
            },
            Self::Up(button) => InputEvent::PointerUp {
                id,
                point: point_array,
                button,
            },
            Self::Wheel(delta, modifiers) => InputEvent::Wheel {
                id,
                point: point_array,
                delta,
                modifiers,
            },
            Self::Cancel => InputEvent::PointerCancel { id },
        }
    }
}

pub(super) fn route_world_ui(
    ui: NonSend<Ui>,
    mut settings: RoutingSettings<'_>,
    mut input: ResMut<InputFrame>,
    mut routes: ResMut<WorldUiRoutes>,
    mut windows: Query<(
        &Window,
        &mut WindowCursorHint,
        &mut WindowImeState,
        &mut WindowImeClient,
    )>,
    mut projection: Projection<'_, '_>,
    mut output: Output,
) {
    if input.is_resolved() {
        return;
    }
    let mut surfaces = ui.surfaces.borrow_mut();
    let WorldUiRoutes {
        seats: old_seats,
        active,
        stale,
        retired,
        dirty_cursors,
        navigation,
        ime_windows,
        window_focus,
    } = &mut *routes;
    let controls = &mut settings.controls;
    let seats = &settings.seats;
    let single = if seats.multiple.seats.is_none() {
        seats.single.0
    } else {
        InputSeatId::PRIMARY
    };
    let seat_changed = old_seats.0 != single || old_seats.1 != *seats.multiple;
    if seat_changed {
        *old_seats = (single, seats.multiple.clone());
        navigation.clear();
        blur_presented(&mut surfaces, &mut output, None);
    }
    navigation.retain(|&(_, seat), route| {
        route.begin_batch(settings.maps.evaluator().revision(seat));
        !settings.capture.is_active(seat)
    });
    stale.retain(|window, stamp| projection.pointer.presentation_stamp(*window) == Some(*stamp));
    active.retain(|&(window, _, pointer), route| {
        let valid = !seat_changed
            && projection.pointer.is_3d_view_presented(window, route.view)
            && projection
                .pointer
                .presentation_stamp(window)
                .is_some_and(|stamp| {
                    stamp.source_generation == route.source_generation
                        && surfaces.get(&route.ui).is_some_and(|surface| {
                            surface
                                .world_presentation(RenderTarget::Window(window), route.view, stamp)
                                .is_some()
                        })
                });
        if !valid {
            if !seat_changed {
                exit(&mut surfaces, &mut output, pointer, *route);
            }
            if pointer == Pointer::Mouse {
                dirty_cursors.insert(window);
            }
        }
        valid
    });
    let RouteScratch {
        seen_windows,
        candidates,
        keyboard_targets,
    } = &mut *projection.scratch;
    seen_windows.clear();
    for (window, ..) in &windows {
        seen_windows.insert(window.id);
        let native = window.focused;
        if retired.contains(&window.id)
            && !stale.contains_key(&window.id)
            && (projection.pointer.presentation_stamp(window.id).is_some()
                || surfaces.values().any(|s| {
                    s.screen_owner == Some(window.id)
                        && s.routing.endpoint_available()
                        && s.presented.is_some()
                }))
        {
            retired.remove(&window.id);
            window_focus.insert(window.id, (native, native));
        }
        window_focus
            .entry(window.id)
            .and_modify(|(effective, last_native)| {
                if *last_native != native {
                    *effective = native;
                    *last_native = native;
                }
            })
            .or_insert((native, native));
    }
    retired.retain(|id| seen_windows.contains(id));
    window_focus.retain(|id, _| seen_windows.contains(id));
    for index in 0..input.edges().len() {
        use nara_input::{TouchKey, TouchOwner, UiRouteToken};
        let edge = &input.edges()[index];
        let touch = TouchKey::from_edge(edge);
        let owner = touch.and_then(|key| controls.owner(key));
        let mut target = if let Some(TouchOwner::ScreenUi(token)) = owner {
            Some(token)
        } else {
            None
        };
        let offer_screen = touch.is_none()
            || target.is_some()
            || (owner.is_none()
                && matches!(
                    edge.kind,
                    InputEdgeKind::Touch {
                        phase: TouchPhase::Started,
                        ..
                    }
                ));
        let screen_continues = if offer_screen && index >= projection.screen.deferred_from {
            projection
                .screen
                .route_edge(&mut surfaces, &mut input, &mut output, index, &mut target)
        } else {
            projection
                .screen
                .continuations
                .binary_search(&index)
                .is_ok()
        };
        if !controls.after_screen(&mut input, index, &settings.maps, target) {
            continue;
        }
        if screen_continues {
            input.consume_by(index, nara_input::InputConsumptionOwner::Ui);
        }
        let edge = &input.edges()[index];
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if crate::input_route::retired_before_receipt(
                edge,
                projection
                    .handles
                    .as_ref()
                    .and_then(|h| h.current_presentation(window)),
            ) {
                active.retain(|&(owner, _, _), _| owner != window);
                navigation.retain(|&(owner, _), _| owner != window);
                dirty_cursors.insert(window);
                blur_presented(&mut surfaces, &mut output, Some(window));
                continue;
            }
            if event == InputWindowEvent::ApplicationSuspended {
                for (&id, (effective, _)) in window_focus.iter_mut() {
                    retired.insert(id);
                    *effective = false;
                    if let Some(stamp) = projection.pointer.presentation_stamp(id) {
                        stale.insert(id, stamp);
                    }
                    dirty_cursors.insert(id);
                }
                active.clear();
                navigation.clear();
                blur_presented(&mut surfaces, &mut output, None);
                continue;
            }
            if let InputWindowEvent::Focused(focused) = event {
                let native = windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                window_focus
                    .entry(window)
                    .and_modify(|(effective, _)| *effective = focused)
                    .or_insert((focused, native));
            } else if let Some(stamp) = projection.pointer.presentation_stamp(window) {
                stale.insert(window, stamp);
            }
            if !matches!(event, InputWindowEvent::Focused(true)) {
                for surface in surfaces.values_mut().filter(|s| {
                    s.routes_world_window(window) || s.presented.is_some_and(|p| p.window == window)
                }) {
                    let presentation = &mut surface.document.inner.observation.presentation;
                    presentation.geometry_valid = false;
                    if let InputWindowEvent::ViewportMetricsChanged {
                        geometry_revision, ..
                    } = event
                    {
                        presentation.geometry_revision = geometry_revision;
                    }
                }
            }
            let lost = matches!(
                event,
                InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired
            );
            if lost {
                if event == InputWindowEvent::SurfaceRetired {
                    retired.insert(window);
                }
                let native = windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                window_focus
                    .entry(window)
                    .and_modify(|(effective, _)| *effective = false)
                    .or_insert((false, native));
                navigation.retain(|&(owner, _), _| owner != window);
                blur_presented(&mut surfaces, &mut output, Some(window));
            }
            if event != InputWindowEvent::Focused(true) {
                if active
                    .keys()
                    .any(|&(owner, _, pointer)| owner == window && pointer == Pointer::Mouse)
                {
                    dirty_cursors.insert(window);
                }
                active.retain(|&(tracked_window, _, pointer), route| {
                    if tracked_window != window {
                        return true;
                    }
                    if !lost {
                        exit(&mut surfaces, &mut output, pointer, *route);
                    }
                    false
                });
            }
            continue;
        }
        let seat = edge.seat;
        if !seats.contains(seat) {
            controls.after_world(&mut input, index, None);
            continue;
        }
        let focused = !retired.contains(&window)
            && window_focus
                .entry(window)
                .or_insert_with(|| {
                    let native = windows
                        .iter()
                        .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                    (native, native)
                })
                .0;
        let world_stamp = projection
            .pointer
            .presentation_stamp(window)
            .filter(|_| !stale.contains_key(&window));
        let claimed = input.is_consumed(index);
        if navigation_edge(&edge.kind) {
            if focused {
                let route = navigation
                    .entry((window, seat))
                    .or_insert_with(|| NavigationRoute::new(window, seat));
                route.sync_revision(settings.maps.evaluator().revision(seat));
                let keyboard =
                    KeyboardBatch::new(window, seat, world_stamp, seats, &projection.screen.order);
                let gamepad = matches!(edge.kind, InputEdgeKind::Gamepad { .. });
                keyboard.find_targets(&surfaces, gamepad, keyboard_targets);
                if matches!(
                    edge.kind,
                    InputEdgeKind::Ime(_) | InputEdgeKind::Text(_) | InputEdgeKind::Key { .. }
                ) && !gamepad
                    && !keyboard_targets
                        .iter()
                        .any(|id| surfaces.get(id).is_some_and(Surface::has_interactive_modal))
                    && let Some((_, _, _, client)) = windows.iter().find(|(w, ..)| w.id == window)
                    && let Some((&id, _)) = surfaces.iter().find(|(id, s)| {
                        seats.pointer_seat(**id) == Some(seat)
                            && s.owns_world_ime(window, *client)
                            && world_stamp.is_none_or(|stamp| {
                                s.world_focus_presentation(window, stamp).is_none()
                            })
                    })
                {
                    keyboard_targets.clear();
                    keyboard_targets.push(id);
                }
                if let Some(menus) = &settings.menus {
                    keyboard_targets.retain(|id| menus.admits(window, seat, *id, true));
                }
                let editing = !gamepad
                    && matches!(edge.kind, InputEdgeKind::Key { .. })
                    && keyboard_targets.iter().any(|id| {
                        surfaces
                            .get_mut(id)
                            .is_some_and(|s| s.document.ime_query().is_some())
                    });
                let mut world_owner = false;
                if route.route_edge(
                    crate::input_route::NavigationInput {
                        edge,
                        consumed: claimed,
                        sample: input.navigation_sample(index),
                        editing,
                        now: settings.time.elapsed,
                        settings: *settings.repeat,
                    },
                    |event, gamepad| {
                        let result = keyboard.dispatch(
                            &mut surfaces,
                            &mut output,
                            keyboard_targets,
                            event,
                            gamepad,
                        );
                        world_owner = result
                            .1
                            .is_some_and(|id| !projection.screen.order.contains(&id));
                        result
                    },
                ) {
                    input.consume_by(
                        index,
                        if world_owner {
                            nara_input::InputConsumptionOwner::WorldUi
                        } else {
                            nara_input::InputConsumptionOwner::Ui
                        },
                    );
                }
            }
            continue;
        }
        let keys = navigation
            .get(&(window, seat))
            .map_or_else(Modifiers::default, NavigationRoute::modifiers);
        let Some((pointer, intent, position)) = pointer_intent(&edge.kind, keys) else {
            continue;
        };
        let key = (window, seat, pointer);
        let old = active.remove(&key).filter(|route| {
            settings
                .menus
                .as_ref()
                .is_none_or(|m| m.admits(window, seat, route.ui, false))
        });
        let available = focused && world_stamp.is_some() && !matches!(intent, Intent::Cancel);
        let captured = old.filter(|route| {
            route.captured
                || matches!(owner,Some(TouchOwner::WorldUi(token)) if token.0==route.ui.raw())
        });
        let continues = captured.is_some() && screen_continues;
        // UI layout already applies safe-area padding. Only clip fresh world hits to
        // the host's usable region, in unmodified window logical coordinates.
        let position = position.filter(|p| {
            available
                && (!claimed || continues)
                && (captured.is_some()
                    || settings
                        .metrics
                        .as_ref()
                        .and_then(|m| m.get(window))
                        .is_none_or(|m| {
                            m.usable_region(Default::default())
                                .contains([p.x as f64, p.y as f64])
                        }))
        });
        let query = position
            .and_then(|position| match &projection.queries {
                Some(queries) => queries
                    .get(index)
                    .map(|(ray, _)| (ray, queries.occluder_distance(index))),
                None => projection
                    .pointer
                    .topmost_ray_3d(window, position)
                    .map(|ray| (ray, None)),
            })
            .filter(|(ray, _)| {
                ray.window == window
                    && ray.target == RenderTarget::Window(window)
                    && world_stamp == Some(ray.presentation)
                    && projection.pointer.is_3d_view_presented(window, ray.view)
            });
        let mut batch = Batch {
            surfaces: &mut surfaces,
            output: &mut output,
            pointer,
            intent: &intent,
            accepts: &|ui| {
                seats.pointer_seat(ui) == Some(seat)
                    && settings
                        .menus
                        .as_ref()
                        .is_none_or(|m| m.admits(window, seat, ui, false))
                    && !matches!(owner,Some(TouchOwner::WorldUi(token)) if token.0!=ui.raw())
            },
        };
        let (next, consumed) = if !available {
            if let Some(route) = old {
                exit(batch.surfaces, batch.output, pointer, route);
            }
            (None, false)
        } else if let Some(route) = captured {
            let ray = position.and_then(|position| {
                projection
                    .pointer
                    .captured_ray_3d(window, route.view, position)
            });
            batch.captured(route, ray, query, continues)
        } else {
            batch.hover(old, query, candidates)
        };
        if available
            && (claimed || position.is_some())
            && matches!(intent, Intent::Down(PointerButton::Primary))
        {
            // A HUD claim or a press passed on to the scene has no world document owner.
            let owner = next.filter(|_| consumed);
            for (&id, surface) in surfaces.iter_mut() {
                if seats.pointer_seat(id) != Some(seat) {
                    continue;
                }
                if let Some(route) = owner.filter(|route| route.ui == id) {
                    surface.world_focus = surface
                        .document
                        .tree()
                        .focused()
                        .map(|_| (window, route.view));
                } else if surface.routes_world_window(window)
                    || owner.is_some()
                        && surface
                            .route_owner
                            .is_some_and(|(owner, _)| owner == window)
                {
                    surface.world_focus = None;
                    surface.document.set_focus(None);
                    surface.document.clear_seat_focus(SeatId(seat.get()));
                    output.drain(id, &mut surface.document, surface.binding_generation, None);
                }
            }
        }
        if let Some(next) = next {
            active.insert(key, next);
        }
        if touch.is_some() {
            controls.after_world(
                &mut input,
                index,
                next.filter(|_| consumed).map(|r| UiRouteToken(r.ui.raw())),
            );
        }
        if consumed {
            input.consume_by(index, nara_input::InputConsumptionOwner::WorldUi);
        }
        if pointer == Pointer::Mouse && (old.is_some() || next.is_some()) {
            dirty_cursors.insert(window);
        }
    }
    navigation.retain(|&(window, seat), route| {
        if !window_focus
            .entry(window)
            .or_insert_with(|| {
                let native = windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                (native, native)
            })
            .0
        {
            return false;
        }
        let world_stamp = projection
            .pointer
            .presentation_stamp(window)
            .filter(|_| !stale.contains_key(&window));
        let keyboard =
            KeyboardBatch::new(window, seat, world_stamp, seats, &projection.screen.order);
        let mut target_for_polarity: [Option<Option<UiId>>; 2] = [None, None];
        route.repeat(
            settings.time.elapsed,
            *settings.repeat,
            |owner, is_gamepad, event| {
                let slot = usize::from(is_gamepad);
                let target = *target_for_polarity[slot].get_or_insert_with(|| {
                    keyboard.find_targets(&surfaces, is_gamepad, keyboard_targets);
                    if let Some(menus) = &settings.menus {
                        keyboard_targets.retain(|id| menus.admits(window, seat, *id, true));
                    }
                    keyboard_targets.first().copied()
                });
                if target != Some(owner) {
                    return false;
                }
                if let Some((event, gamepad)) = event {
                    keyboard.dispatch(&mut surfaces, &mut output, &[owner], event, gamepad);
                    target_for_polarity = [None, None];
                }
                true
            },
        );
        true
    });

    let mut state = UiPointerState::default();
    let mut detached = ui.detached_routes.borrow_mut();
    ui.surfaces.drain_retired_routes(&mut detached);
    for (window, mut hint, mut ime, mut client) in &mut windows {
        let window_id = window.id;
        let focused = !retired.contains(&window_id)
            && window_focus
                .get(&window_id)
                .map_or(window.focused, |&(effective, _)| effective);
        let world_stamp = projection
            .pointer
            .presentation_stamp(window_id)
            .filter(|_| !stale.contains_key(&window_id));
        let mut screen_cursor = None;
        let mut has_screen_route = false;
        let cursor_invalidated =
            detached.contains(&window_id) || dirty_cursors.contains(&window_id);
        for &id in &projection.screen.order {
            let Some(surface) = surfaces.get_mut(&id).filter(|surface| {
                surface
                    .route_owner
                    .is_some_and(|(owner, _)| owner == window_id)
            }) else {
                continue;
            };
            has_screen_route = true;
            let mouse_updated = surface.routing.take_cursor().is_some();
            if focused {
                let hovered = surface.routing.hovered(&surface.document);
                let capturing = surface.routing.capturing(&surface.document);
                let pointer_seat = seats.pointer_seat(id).unwrap_or(InputSeatId::PRIMARY);
                if hovered {
                    state.hovered.get_or_insert(id);
                }
                state.pointer_capture |= capturing;
                if hovered || capturing {
                    let seat_state = state.seat_mut(window_id, pointer_seat);
                    if hovered {
                        seat_state.hovered.get_or_insert(id);
                    }
                    seat_state.pointer_capture |= capturing;
                }
                let cursor = if mouse_updated {
                    surface.routing.cursor()
                } else {
                    cursor_hint(surface.document.tree().cursor_icon(PointerId::Mouse))
                };
                if cursor != WindowCursorHint::Inherit {
                    screen_cursor.get_or_insert(cursor);
                }
                record_keyboard_state(&mut state, window_id, id, surface, seats);
            }
        }
        let world_mouse = active.iter().find_map(|(&(owner, _, pointer), route)| {
            if !focused || owner != window_id || pointer != Pointer::Mouse {
                return None;
            }
            let tree = surfaces.get(&route.ui)?.document.tree();
            let cursor = cursor_hint(tree.cursor_icon(PointerId::Mouse));
            Some((route.captured, cursor))
        });
        for (&(_, seat, _), route) in active
            .iter()
            .filter(|((owner, ..), _)| focused && *owner == window_id)
        {
            if let Some(surface) = surfaces.get(&route.ui) {
                let hovered = surface
                    .document
                    .tree()
                    .hit_test(surface.document.root(), route.point.to_array())
                    .is_some();
                if hovered {
                    state.hovered.get_or_insert(route.ui);
                }
                state.pointer_capture |= route.captured;
                if hovered || route.captured {
                    let seat_state = state.seat_mut(window_id, seat);
                    if hovered {
                        seat_state.hovered.get_or_insert(route.ui);
                    }
                    seat_state.pointer_capture |= route.captured;
                }
            }
        }
        if focused && let Some(stamp) = world_stamp {
            for (&id, surface) in surfaces
                .iter()
                .rev()
                .filter(|(_, surface)| surface.world_focus_presentation(window_id, stamp).is_some())
            {
                record_keyboard_state(&mut state, window_id, id, surface, seats);
            }
        }
        if focused
            && let Some((&id, surface)) = surfaces.iter().find(|(_, s)| {
                s.owns_world_ime(window_id, *client)
                    && world_stamp
                        .is_none_or(|stamp| s.world_focus_presentation(window_id, stamp).is_none())
            })
        {
            record_keyboard_state(&mut state, window_id, id, surface, seats);
        }
        if cursor_invalidated || has_screen_route || world_mouse.is_some() {
            let cursor = world_mouse
                .filter(|(captured, _)| *captured)
                .map(|(_, cursor)| cursor)
                .or(screen_cursor)
                .or_else(|| world_mouse.map(|(_, cursor)| cursor));
            hint.set_if_neq(cursor.unwrap_or_default());
        }
        let next_ime = if focused {
            window_ime(
                &mut surfaces,
                window_id,
                world_stamp,
                window.resolution.scale_factor as f32,
                *client,
            )
        } else {
            None
        };
        if !focused {
            for surface in surfaces
                .values_mut()
                .filter(|s| s.ime_client.is_some_and(|(_, _, id)| id == *client))
            {
                surface.ime_client = None;
                surface.document.inner.observation.ime = Default::default();
            }
        }
        if let Some((intent, owner)) = next_ime {
            ime_windows.insert(window_id);
            ime.set_if_neq(intent);
            client.set_if_neq(owner);
        } else if ime_windows.remove(&window_id) || detached.contains(&window_id) {
            ime.set_if_neq(WindowImeState::default());
            client.set_if_neq(WindowImeClient::default());
        }
    }
    if let Some(causal) = settings.causal.as_mut() {
        causal.update_pointer_capture(|w, s| {
            state
                .for_seat(WindowId::new(w.get()), s)
                .is_capturing_pointer()
        });
    }
    settings.state.set_if_neq(state);
    dirty_cursors.clear();
    detached.clear();
}

fn record_keyboard_state(
    state: &mut UiPointerState,
    window: WindowId,
    ui: UiId,
    surface: &Surface,
    seats: &ActiveUiSeats<'_>,
) {
    let document = &surface.document;
    let wants_keyboard = document.tree().wants_keyboard(document.root());
    let mut focused_any = false;
    for (seat, _) in document.tree().focused_seats() {
        let input_seat = if seat == SeatId::PRIMARY {
            seats.pointer_seat(ui)
        } else {
            let candidate = InputSeatId::new(seat.0);
            (seats.contains(candidate) && seats.target(candidate).is_none_or(|target| target == ui))
                .then_some(candidate)
        };
        if let Some(input_seat) = input_seat {
            focused_any = true;
            state.focused.get_or_insert(ui);
            let seat_state = state.seat_mut(window, input_seat);
            seat_state.focused.get_or_insert(ui);
            seat_state.keyboard_capture |= wants_keyboard;
        }
    }
    if wants_keyboard {
        state.keyboard_capture = true;
        if !focused_any && let Some(pointer_seat) = seats.pointer_seat(ui) {
            state.seat_mut(window, pointer_seat).keyboard_capture = true;
        }
    }
}

fn blur_presented(surfaces: &mut Surfaces, output: &mut Output, window: Option<WindowId>) {
    for (&id, surface) in surfaces.iter_mut() {
        if !surface.world_presented.is_empty()
            && window.is_none_or(|window| surface.routes_world_window(window))
        {
            surface.world_focus = None;
            surface.document.blur_world_input();
            output.drain(id, &mut surface.document, surface.binding_generation, None);
        }
    }
}

struct Batch<'a, 'w> {
    surfaces: &'a mut Surfaces,
    output: &'a mut Output<'w>,
    pointer: Pointer,
    intent: &'a Intent,
    accepts: &'a dyn Fn(UiId) -> bool,
}

impl Batch<'_, '_> {
    fn captured(
        &mut self,
        route: Route,
        ray: Option<PresentedRay3d>,
        query: Option<(PresentedRay3d, Option<f32>)>,
        screen_claimed: bool,
    ) -> (Option<Route>, bool) {
        let Some(surface) = self.surfaces.get(&route.ui) else {
            return (None, false);
        };
        if self.pointer == Pointer::Mouse
            && let Intent::Down(button) | Intent::Up(button) = self.intent
            && surface
                .document
                .mouse_capture_button()
                .is_some_and(|held| held != *button)
        {
            return (Some(route), false);
        }
        let Some((capture_ray, hit)) = ray.and_then(|ray| {
            Candidate::project(route.ui, surface, ray, false).map(|hit| (ray, hit))
        }) else {
            if matches!(self.intent, Intent::Wheel(..)) {
                return (Some(route), false);
            }
            if ray.is_some() && matches!(self.intent, Intent::Move) {
                return (Some(route), true);
            }
            exit(self.surfaces, self.output, self.pointer, route);
            return (None, true);
        };
        // Capture extends across the panel's XY bounds, never past the far plane.
        if !hit.within_depth(capture_ray) {
            exit(self.surfaces, self.output, self.pointer, route);
            return (None, true);
        }
        let mut released_outside = false;
        if matches!(self.intent, Intent::Up(_)) {
            // The capture ray extends beyond its viewport. Only the topmost view can receive a click.
            let in_bounds = Candidate::project(route.ui, surface, capture_ray, true).is_some();
            let in_view = query.is_some_and(|(ray, _)| ray.view == route.view);
            released_outside = !in_view || !in_bounds;
            if (in_bounds && (screen_claimed || !in_view))
                || query.is_some_and(|(ray, occluder)| {
                    (ray.view == route.view && hit.occluded(occluder))
                        || self.surfaces.iter().any(|(&id, surface)| {
                            (self.accepts)(id)
                                && (id != route.ui || ray.view != route.view)
                                && Candidate::visible(id, surface, ray, occluder).is_some_and(
                                    |other| {
                                        ray.view != route.view
                                            || other.order.front_to_back(&hit.order).is_lt()
                                    },
                                )
                        })
                })
            {
                exit(self.surfaces, self.output, self.pointer, route);
                return (None, true);
            }
        }
        let next = self.dispatch(route.ui, capture_ray, hit.point, Some(route));
        (
            next.filter(|next| !self.touch_ended() && (next.captured || !released_outside)),
            true,
        )
    }

    fn hover(
        &mut self,
        old: Option<Route>,
        query: Option<(PresentedRay3d, Option<f32>)>,
        candidates: &mut Vec<Candidate>,
    ) -> (Option<Route>, bool) {
        if let Some((ray, occluder)) = query {
            candidates.clear();
            candidates.extend(
                self.surfaces
                    .iter()
                    .filter(|(ui, _)| (self.accepts)(**ui))
                    .filter_map(|(&ui, surface)| Candidate::visible(ui, surface, ray, occluder)),
            );
            candidates.sort_unstable_by(|lhs, rhs| lhs.order.front_to_back(&rhs.order));
            for &candidate in candidates.iter() {
                let ui = candidate.order.ui;
                let previous = old.filter(|old| old.ui == ui && old.view == ray.view);
                if let Some(route) = self.dispatch(ui, ray, candidate.point, previous) {
                    if let Some(old) = old.filter(|old| old.ui != route.ui) {
                        exit(self.surfaces, self.output, self.pointer, old);
                    }
                    return ((!self.touch_ended()).then_some(route), true);
                }
            }
        }
        if let Some(old) = old {
            exit(self.surfaces, self.output, self.pointer, old);
        }
        (None, false)
    }

    fn dispatch(
        &mut self,
        ui: UiId,
        ray: PresentedRay3d,
        point: Vec2,
        previous: Option<Route>,
    ) -> Option<Route> {
        let surface = self.surfaces.get_mut(&ui)?;
        keyboard::restore_window_focus(self.output, ui, surface);
        let id = self.pointer.id();
        let from = previous.map_or(point, |route| route.point);
        let binding_generation = surface.binding_generation;
        let response = self.output.dispatch(
            ui,
            &mut surface.document,
            binding_generation,
            self.intent.event(id, point, from),
            None,
        );
        let captured = surface.document.captures_pointer(id);
        if !captured && !response.consumed {
            if previous.is_none_or(|route| !route.captured) {
                self.output.dispatch(
                    ui,
                    &mut surface.document,
                    binding_generation,
                    InputEvent::PointerLeave { id },
                    None,
                );
            }
            return None;
        }
        Some(Route {
            ui,
            view: ray.view,
            source_generation: ray.presentation.source_generation,
            point,
            captured,
        })
    }

    fn touch_ended(&self) -> bool {
        matches!(
            (self.pointer, self.intent),
            (Pointer::Touch(_), Intent::Up(_))
        )
    }
}

impl Candidate {
    fn project(ui: UiId, surface: &Surface, ray: PresentedRay3d, clipped: bool) -> Option<Self> {
        let presented = surface.world_presentation(ray.target, ray.view, ray.presentation)?;
        let mode = presented.mode;
        let UiSurfaceMode::WorldSpace3d { depth_test, .. } = mode else {
            return None;
        };
        let hit = mode.project_world_ray(ray.ray, clipped)?;
        let candidate = Self {
            ray_distance: hit.distance,
            order: PanelOrder {
                ui,
                depth_test,
                distance: if depth_test {
                    f64::from(hit.distance)
                } else {
                    presented.painter_depth
                },
            },
            point: Vec2::new(hit.x, hit.y),
        };
        (!clipped || candidate.within_depth(ray)).then_some(candidate)
    }

    fn within_depth(self, ray: PresentedRay3d) -> bool {
        self.ray_distance.is_finite()
            && self.ray_distance >= 0.
            && ray.far_distance.is_none_or(|far| self.ray_distance <= far)
    }

    fn visible(
        ui: UiId,
        surface: &Surface,
        ray: PresentedRay3d,
        occluder: Option<f32>,
    ) -> Option<Self> {
        Self::project(ui, surface, ray, true).filter(|hit| !hit.occluded(occluder))
    }

    fn occluded(self, occluder: Option<f32>) -> bool {
        let distance = f64::from(self.ray_distance);
        let tolerance = f64::from(8.0 * f32::EPSILON) * distance.max(1.0);
        self.order.depth_test && occluder.is_some_and(|t| distance + tolerance >= f64::from(t))
    }
}

fn exit(surfaces: &mut Surfaces, output: &mut Output, pointer: Pointer, route: Route) {
    if let Some(surface) = surfaces.get_mut(&route.ui) {
        let binding_generation = surface.binding_generation;
        output.dispatch(
            route.ui,
            &mut surface.document,
            binding_generation,
            if route.captured {
                InputEvent::PointerCancel { id: pointer.id() }
            } else {
                InputEvent::PointerLeave { id: pointer.id() }
            },
            None,
        );
    }
}

fn pointer_intent(
    kind: &InputEdgeKind,
    modifiers: Modifiers,
) -> Option<(Pointer, Intent, Option<Vec2>)> {
    let mouse = InputPointerId::PRIMARY;
    let (pointer, intent, position) = match *kind {
        InputEdgeKind::PointerMoved { pointer, position } if pointer == mouse => {
            (Pointer::Mouse, Intent::Move, Some(position))
        }
        InputEdgeKind::PointerLeft { pointer } | InputEdgeKind::PointerCaptureLost { pointer }
            if pointer == mouse =>
        {
            (Pointer::Mouse, Intent::Cancel, None)
        }
        InputEdgeKind::PointerButton {
            pointer,
            button,
            phase,
            position,
        } if pointer == mouse => {
            let button = mouse_button(button);
            let intent = match phase {
                ButtonTransitionPhase::Pressed => Intent::Down(button),
                ButtonTransitionPhase::Released => Intent::Up(button),
            };
            (Pointer::Mouse, intent, position)
        }
        InputEdgeKind::Wheel {
            pointer,
            delta,
            unit,
            phase,
            position,
        } if pointer == mouse
            && phase != TouchPhase::Cancelled
            && delta.is_finite()
            && delta != Vec2::ZERO =>
        {
            (
                Pointer::Mouse,
                Intent::Wheel(wheel_delta(delta, unit), modifiers),
                position,
            )
        }
        InputEdgeKind::Touch {
            id,
            phase,
            position,
            ..
        } => {
            let intent = match phase {
                TouchPhase::Started => Intent::Down(PointerButton::Primary),
                TouchPhase::Moved => Intent::Move,
                TouchPhase::Ended => Intent::Up(PointerButton::Primary),
                TouchPhase::Cancelled => Intent::Cancel,
            };
            (Pointer::Touch(id), intent, Some(position))
        }
        _ => return None,
    };
    Some((pointer, intent, position.filter(|point| point.is_finite())))
}

#[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
#[path = "../../tests/unit/world_input.rs"]
mod tests;
