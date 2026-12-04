use std::collections::{BTreeMap, BTreeSet, HashMap};

use fret_core::{InputEvent, PointerButton, PointerId, input::Modifiers};
use nara_core::Vec2;
use nara_ecs::{DetectChangesMut, Local, NonSend, Query, Res, ResMut, Resource, SystemParam};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, KeyboardContext, TouchPhase,
};
use nara_render_core::{
    PresentedRay3d, RenderViewId, WorldPointer, runtime_integration::WorldPointerHits3d,
};
use nara_window::{Window, WindowCursorHint, WindowId};

use crate::{
    Ui, UiId, UiSurfaceMode,
    input_route::{ModifierState, cursor_hint, mouse_button, wheel_delta},
    overlay::PanelOrder,
    surface::Surface,
};

use super::{Output, UiInputSeat, UncapturedScreenEdges};

#[derive(Default, Resource)]
pub(super) struct WorldUiRoutes {
    seat: InputSeatId,
    active: BTreeMap<(WindowId, Pointer), Route>,
    stale: BTreeMap<WindowId, u64>,
    dirty_cursors: BTreeSet<WindowId>,
    modifiers: HashMap<WindowId, ModifierState>,
}

#[derive(SystemParam)]
pub(super) struct Projection<'w, 's> {
    pointer: WorldPointer<'w, 's>,
    queries: Option<Res<'w, WorldPointerHits3d>>,
    screen: Res<'w, UncapturedScreenEdges>,
    scratch: Local<'s, RouteScratch>,
}

#[derive(Default)]
struct RouteScratch {
    focus: HashMap<WindowId, bool>,
    candidates: Vec<Candidate>,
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
    point: Vec2,
    captured: bool,
    cursor: WindowCursorHint,
}

#[derive(Clone, Copy)]
struct Candidate {
    order: PanelOrder,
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
    seat: Res<UiInputSeat>,
    mut input: ResMut<InputFrame>,
    mut routes: ResMut<WorldUiRoutes>,
    mut windows: Query<(&Window, &mut WindowCursorHint)>,
    mut projection: Projection<'_, '_>,
    mut output: Output,
) {
    if input.is_resolved() {
        return;
    }
    for &index in &projection.screen.0 {
        input.consume(index);
    }
    let mut surfaces = ui.surfaces.borrow_mut();
    let route_pointers = !routes.active.is_empty()
        || surfaces
            .values()
            .any(|surface| !surface.world_presented.is_empty());
    if !route_pointers && input.edges().is_empty() && routes.seat == seat.0 {
        return;
    }
    let WorldUiRoutes {
        seat: old_seat,
        active,
        stale,
        dirty_cursors,
        modifiers,
    } = &mut *routes;
    let seat_changed = std::mem::replace(old_seat, seat.0) != seat.0;
    if seat_changed {
        modifiers.clear();
        blur_presented(&mut surfaces, &mut output, None);
    }
    stale.retain(|window, frame| projection.pointer.frame_index(*window) == Some(*frame));
    active.retain(|&(window, pointer), route| {
        let valid = !seat_changed
            && projection.pointer.is_3d_view_presented(window, route.view)
            && projection.pointer.frame_index(window).is_some_and(|frame| {
                surfaces.get(&route.ui).is_some_and(|surface| {
                    surface.world_mode_for(window, frame, route.view).is_some()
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
    let RouteScratch { focus, candidates } = &mut *projection.scratch;
    focus.clear();
    for index in 0..input.edges().len() {
        let edge = &input.edges()[index];
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if let InputWindowEvent::Focused(focused) = event {
                focus.insert(window, focused);
            } else if let Some(frame) = projection.pointer.frame_index(window) {
                stale.insert(window, frame);
            }
            let lost = matches!(
                event,
                InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired
            );
            if lost {
                focus.insert(window, false);
                modifiers.remove(&window);
                blur_presented(&mut surfaces, &mut output, Some(window));
            }
            if event != InputWindowEvent::Focused(true) {
                if active.contains_key(&(window, Pointer::Mouse)) {
                    dirty_cursors.insert(window);
                }
                active.retain(|&(tracked_window, pointer), route| {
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
        if edge.seat != seat.0 {
            continue;
        }
        if let InputEdgeKind::Key { key, phase } = edge.kind {
            modifiers.entry(window).or_default().update(
                key,
                phase,
                matches!(edge.keyboard_context, Some(KeyboardContext::AltGraph)),
                input.is_consumed(index),
            );
            continue;
        }
        if !route_pointers {
            continue;
        }
        let keys = modifiers
            .get(&window)
            .map_or_else(Modifiers::default, ModifierState::current);
        let Some((pointer, intent, position)) = pointer_intent(&edge.kind, keys) else {
            continue;
        };
        let key = (window, pointer);
        let old = active.remove(&key);
        let available = !stale.contains_key(&window)
            && !matches!(intent, Intent::Cancel)
            && *focus.entry(window).or_insert_with(|| {
                windows
                    .iter()
                    .any(|(candidate, _)| candidate.id == window && candidate.focused)
            });
        let claimed = input.is_consumed(index);
        let captured = old.filter(|route| route.captured);
        let continues = captured.is_some() && projection.screen.0.binary_search(&index).is_ok();
        let position = position.filter(|_| available && (!claimed || continues));
        let query = position
            .and_then(|position| match &projection.queries {
                Some(queries) => queries
                    .get(index)
                    .map(|(ray, _)| (ray, queries.occluder_distance(index))),
                None => projection
                    .pointer
                    .ray_3d(window, position)
                    .map(|ray| (ray, None)),
            })
            .filter(|(ray, _)| {
                ray.window == window
                    && projection.pointer.frame_index(window) == Some(ray.frame_index)
                    && projection.pointer.is_3d_view_presented(window, ray.view)
            });
        let mut batch = Batch {
            surfaces: &mut surfaces,
            output: &mut output,
            pointer,
            intent: &intent,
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
            let owner = next.filter(|_| consumed).map(|route| route.ui);
            for (&id, surface) in surfaces.iter_mut() {
                if Some(id) != owner
                    && surface.world_presented.contains_key(&window)
                    && surface.document.tree().focused().is_some()
                {
                    surface.document.set_focus(None);
                    output.drain(id, &mut surface.document, None);
                }
            }
        }
        if let Some(next) = next {
            active.insert(key, next);
        }
        if consumed {
            input.consume(index);
        }
        if pointer == Pointer::Mouse && (old.is_some() || next.is_some()) {
            dirty_cursors.insert(window);
        }
    }
    for (window, mut hint) in &mut windows {
        if !dirty_cursors.contains(&window.id) && !active.contains_key(&(window.id, Pointer::Mouse))
        {
            continue;
        }
        let screen_cursor = surfaces.values().rev().find_map(|surface| {
            let owned = surface
                .route_owner
                .is_some_and(|(owner, _)| owner == window.id);
            let cursor = surface.routing.cursor();
            (owned && cursor != WindowCursorHint::Inherit).then_some(cursor)
        });
        let route = active.get(&(window.id, Pointer::Mouse));
        let cursor = route
            .filter(|route| route.captured)
            .map(|route| route.cursor)
            .or(screen_cursor)
            .or_else(|| route.map(|route| route.cursor));
        hint.set_if_neq(cursor.unwrap_or_default());
    }
    dirty_cursors.clear();
}

fn blur_presented(surfaces: &mut Surfaces, output: &mut Output, window: Option<WindowId>) {
    for (&id, surface) in surfaces.iter_mut() {
        if !surface.world_presented.is_empty()
            && window.is_none_or(|window| surface.world_presented.contains_key(&window))
        {
            surface.document.blur_world_input();
            output.drain(id, &mut surface.document, None);
        }
    }
}

struct Batch<'a, 'w> {
    surfaces: &'a mut Surfaces,
    output: &'a mut Output<'w>,
    pointer: Pointer,
    intent: &'a Intent,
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
                            (id != route.ui || ray.view != route.view)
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
        let next = self.dispatch(route.ui, route.view, hit.point, Some(route));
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
                    .filter_map(|(&ui, surface)| Candidate::visible(ui, surface, ray, occluder)),
            );
            candidates.sort_unstable_by(|lhs, rhs| lhs.order.front_to_back(&rhs.order));
            for &candidate in candidates.iter() {
                let ui = candidate.order.ui;
                let previous = old.filter(|old| old.ui == ui && old.view == ray.view);
                if let Some(route) = self.dispatch(ui, ray.view, candidate.point, previous) {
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
        view: RenderViewId,
        point: Vec2,
        previous: Option<Route>,
    ) -> Option<Route> {
        let surface = self.surfaces.get_mut(&ui)?;
        let id = self.pointer.id();
        let from = previous.map_or(point, |route| route.point);
        let response = self.output.dispatch(
            ui,
            &mut surface.document,
            self.intent.event(id, point, from),
            None,
        );
        let captured = surface.document.captures_pointer(id);
        if !captured && !response.consumed {
            if previous.is_none_or(|route| !route.captured) {
                self.output.dispatch(
                    ui,
                    &mut surface.document,
                    InputEvent::PointerLeave { id },
                    None,
                );
            }
            return None;
        }
        Some(Route {
            ui,
            view,
            point,
            captured,
            cursor: cursor_hint(surface.document.tree().cursor_icon(id)),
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
        let mode = surface.presented_world_mode(ray)?;
        let UiSurfaceMode::WorldSpace3d { depth_test, .. } = mode else {
            return None;
        };
        let hit = mode.project_world_ray(ray.ray, clipped)?;
        if clipped && ray.far_distance.is_some_and(|far| hit.distance > far) {
            return None;
        }
        Some(Self {
            order: PanelOrder {
                ui,
                depth_test,
                distance: f64::from(hit.distance),
            },
            point: Vec2::new(hit.x, hit.y),
        })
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
        let distance = self.order.distance;
        let tolerance = f64::from(8.0 * f32::EPSILON) * distance.max(1.0);
        self.order.depth_test && occluder.is_some_and(|t| distance + tolerance >= f64::from(t))
    }
}

fn exit(surfaces: &mut Surfaces, output: &mut Output, pointer: Pointer, route: Route) {
    if let Some(surface) = surfaces.get_mut(&route.ui) {
        output.dispatch(
            route.ui,
            &mut surface.document,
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

#[cfg(test)]
mod tests;
