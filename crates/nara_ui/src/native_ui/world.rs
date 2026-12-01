use std::collections::{BTreeMap, BTreeSet};

use fret_core::{InputEvent, PointerButton, PointerId};
use nara_core::Vec2;
use nara_ecs::{DetectChangesMut, NonSend, Query, Res, ResMut, Resource, SystemParam};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, TouchPhase,
};
use nara_render_core::{
    PresentedRay3d, RenderViewId, WorldPointer, WorldRayHit3d,
    runtime_integration::WorldPointerHits3d,
};
use nara_window::{Window, WindowCursorHint, WindowId};

use crate::{
    Ui, UiDocument, UiId, UiSurfaceMode,
    input_route::{cursor_hint, mouse_button, wheel_delta},
    surface::Surface,
};

use super::{Output, UiInputSeat};

#[derive(Default, Resource)]
pub(super) struct WorldUiRoutes {
    seat: InputSeatId,
    active: BTreeMap<(WindowId, Pointer), Route>,
    stale: BTreeMap<WindowId, u64>,
    dirty_cursors: BTreeSet<WindowId>,
    candidates: Vec<Candidate>,
}

#[derive(SystemParam)]
pub(super) struct Projection<'w, 's> {
    pointer: WorldPointer<'w, 's>,
    queries: Option<Res<'w, WorldPointerHits3d>>,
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
    ui: UiId,
    point: Vec2,
    distance: f32,
}

enum Intent {
    Move,
    Down(PointerButton),
    Up(PointerButton),
    Wheel([f32; 2]),
    Cancel,
}

impl Intent {
    fn event(&self, id: PointerId, point: Vec2, previous: Vec2) -> InputEvent {
        let [x, y] = point.to_array();
        match *self {
            Self::Move => InputEvent::PointerMove {
                id,
                x,
                y,
                delta: (point - previous).to_array(),
            },
            Self::Down(button) => InputEvent::PointerDown { id, x, y, button },
            Self::Up(button) => InputEvent::PointerUp { id, x, y, button },
            Self::Wheel(delta) => InputEvent::Wheel { id, x, y, delta },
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
    projection: Projection<'_, '_>,
    mut output: Output,
) {
    if input.is_resolved() {
        return;
    }
    let mut surfaces = ui.surfaces.borrow_mut();
    if routes.active.is_empty()
        && !surfaces
            .values()
            .any(|surface| !surface.world_presented.is_empty())
    {
        return;
    }
    let WorldUiRoutes {
        seat: old_seat,
        active,
        stale,
        dirty_cursors,
        candidates,
    } = &mut *routes;
    let seat_changed = std::mem::replace(old_seat, seat.0) != seat.0;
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
            exit(&mut surfaces, &mut output, pointer, *route);
            if pointer == Pointer::Mouse {
                dirty_cursors.insert(window);
            }
        }
        valid
    });
    let mut focus = BTreeMap::new();
    for index in 0..input.edges().len() {
        let edge = &input.edges()[index];
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if let InputWindowEvent::Focused(focused) = event {
                focus.insert(window, focused);
            } else if let Some(frame) = projection.pointer.frame_index(window) {
                stale.insert(window, frame);
            }
            if event != InputWindowEvent::Focused(true) {
                if active.contains_key(&(window, Pointer::Mouse)) {
                    dirty_cursors.insert(window);
                }
                active.retain(|&(tracked_window, pointer), route| {
                    if tracked_window != window {
                        return true;
                    }
                    exit(&mut surfaces, &mut output, pointer, *route);
                    false
                });
            }
            continue;
        }
        if edge.seat != seat.0 {
            continue;
        }
        let Some((pointer, intent, position)) = pointer_intent(&edge.kind) else {
            continue;
        };
        let key = (window, pointer);
        let old = active.remove(&key);
        let available = !input.is_consumed(index)
            && !stale.contains_key(&window)
            && !matches!(intent, Intent::Cancel)
            && *focus.entry(window).or_insert_with(|| {
                windows
                    .iter()
                    .any(|(candidate, _)| candidate.id == window && candidate.focused)
            });
        if let Some(position) = position.filter(|_| available) {
            let mut batch = Batch {
                surfaces: &mut surfaces,
                output: &mut output,
                pointer,
                intent: &intent,
                seat: seat.0,
            };
            let query = match projection.queries.as_ref() {
                Some(queries) => queries.get(index),
                None => projection
                    .pointer
                    .ray_3d(window, position)
                    .map(|ray| (ray, None)),
            };
            let (next, consumed) = if let Some(route) = old.filter(|route| route.captured) {
                let ray = projection
                    .pointer
                    .captured_ray_3d(window, route.view, position);
                batch.captured(route, ray, query)
            } else {
                batch.hover(old, query, candidates)
            };
            if let Some(next) = next {
                active.insert(key, next);
            }
            if consumed {
                input.consume(index);
            }
            if pointer == Pointer::Mouse && (old.is_some() || next.is_some()) {
                dirty_cursors.insert(window);
            }
        } else if let Some(route) = old {
            exit(&mut surfaces, &mut output, pointer, route);
            if pointer == Pointer::Mouse {
                dirty_cursors.insert(window);
            }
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
        let world_cursor = active
            .get(&(window.id, Pointer::Mouse))
            .map(|route| route.cursor);
        hint.set_if_neq(screen_cursor.or(world_cursor).unwrap_or_default());
    }
    dirty_cursors.clear();
}

struct Batch<'a, 'w> {
    surfaces: &'a mut Surfaces,
    output: &'a mut Output<'w>,
    pointer: Pointer,
    intent: &'a Intent,
    seat: InputSeatId,
}

impl Batch<'_, '_> {
    fn captured(
        &mut self,
        route: Route,
        ray: Option<PresentedRay3d>,
        query: Option<(PresentedRay3d, Option<WorldRayHit3d>)>,
    ) -> (Option<Route>, bool) {
        let hit = ray.and_then(|ray| {
            self.surfaces
                .get(&route.ui)?
                .presented_world_mode(ray)?
                .project_world_ray(ray.ray, false)
        });
        let Some(hit) = hit else {
            exit(self.surfaces, self.output, self.pointer, route);
            return (None, true);
        };
        if matches!(self.intent, Intent::Up(_))
            && !query.is_some_and(|(ray, occluder)| {
                ray.view == route.view
                    && self
                        .surfaces
                        .get(&route.ui)
                        .and_then(|surface| candidate_for(route.ui, surface, ray, occluder))
                        .is_some()
            })
        {
            exit(self.surfaces, self.output, self.pointer, route);
            return (None, true);
        }
        let next = self.dispatch(route.ui, route.view, Vec2::new(hit.x, hit.y), Some(route));
        ((!self.touch_ended()).then_some(next).flatten(), true)
    }

    fn hover(
        &mut self,
        old: Option<Route>,
        query: Option<(PresentedRay3d, Option<WorldRayHit3d>)>,
        candidates: &mut Vec<Candidate>,
    ) -> (Option<Route>, bool) {
        if let Some((ray, occluder)) = query {
            candidates.clear();
            candidates.extend(
                self.surfaces
                    .iter()
                    .filter_map(|(&ui, surface)| candidate_for(ui, surface, ray, occluder)),
            );
            candidates.sort_unstable_by(|lhs, rhs| {
                lhs.distance
                    .total_cmp(&rhs.distance)
                    .then_with(|| rhs.ui.cmp(&lhs.ui))
            });
            for &candidate in candidates.iter() {
                let previous = old.filter(|old| old.ui == candidate.ui && old.view == ray.view);
                if let Some(route) =
                    self.dispatch(candidate.ui, ray.view, candidate.point, previous)
                {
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
        surface.document.set_input_seat(self.seat);
        let response = self.output.dispatch(
            ui,
            &mut surface.document,
            self.intent.event(id, point, from),
            None,
        );
        let captured = captures(&surface.document, id);
        if !captured && !response.consumed {
            self.output.dispatch(
                ui,
                &mut surface.document,
                InputEvent::PointerCancel { id },
                None,
            );
            return None;
        }
        Some(Route {
            ui,
            view,
            point,
            captured,
            cursor: cursor_hint(response.cursor),
        })
    }

    fn touch_ended(&self) -> bool {
        matches!(
            (self.pointer, self.intent),
            (Pointer::Touch(_), Intent::Up(_))
        )
    }
}

fn candidate_for(
    ui: UiId,
    surface: &Surface,
    ray: PresentedRay3d,
    occluder: Option<WorldRayHit3d>,
) -> Option<Candidate> {
    let mode = surface.presented_world_mode(ray)?;
    let hit = mode.intersect_world_ray(ray.ray)?;
    if ray.far_distance.is_some_and(|far| hit.distance > far) {
        return None;
    }
    if matches!(
        mode,
        UiSurfaceMode::WorldSpace3d {
            depth_test: true,
            ..
        }
    ) && occluder.is_some_and(|occluder| {
        let tolerance = 8.0 * f32::EPSILON * hit.distance.max(1.0);
        hit.distance > occluder.distance + tolerance
    }) {
        return None;
    }
    Some(Candidate {
        ui,
        point: Vec2::new(hit.x, hit.y),
        distance: hit.distance,
    })
}

fn captures(document: &UiDocument, id: PointerId) -> bool {
    document.tree().pointer_capture(id).is_some()
        || document
            .tree()
            .drag_session()
            .is_some_and(|drag| drag.pointer() == id)
}

fn exit(surfaces: &mut Surfaces, output: &mut Output, pointer: Pointer, route: Route) {
    if let Some(surface) = surfaces.get_mut(&route.ui) {
        output.dispatch(
            route.ui,
            &mut surface.document,
            InputEvent::PointerCancel { id: pointer.id() },
            None,
        );
    }
}

fn pointer_intent(kind: &InputEdgeKind) -> Option<(Pointer, Intent, Option<Vec2>)> {
    let mouse = InputPointerId::PRIMARY;
    let (pointer, intent, position) = match *kind {
        InputEdgeKind::PointerMoved { pointer, position } if pointer == mouse => {
            (Pointer::Mouse, Intent::Move, Some(position))
        }
        InputEdgeKind::PointerLeft { pointer } if pointer == mouse => {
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
                Intent::Wheel(wheel_delta(delta, unit)),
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
