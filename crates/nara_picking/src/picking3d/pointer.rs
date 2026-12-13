use std::collections::BTreeMap;

use nara_ecs::{MessageWriter, Query, Res, ResMut, Resource, bevy_ecs::entity::Entities};
use nara_scene::WorldOriginRebaseEvent;

use super::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputSeatId, InputWindowEvent, MouseButton,
    PickPointer3d, PointerPick3d, PointerPickEvent3d, RayPick3d, TouchPhase, Vec2, WindowId,
    WorldPointer, WorldPointerHits3d, geometry_retired,
};

type PointerKey = (WindowId, InputSeatId, PickPointer3d);

#[derive(Default, Resource)]
pub(super) struct PointerRoutes(BTreeMap<PointerKey, PointerTrack>);

#[derive(Default)]
struct PointerTrack {
    hover: Option<PointerPick3d>,
    presses: BTreeMap<MouseButton, Press>,
}

struct Press {
    last_hit: PointerPick3d,
    start: Vec2,
    previous: Vec2,
    slop: f32,
    dragging: bool,
}

type Picks<'w> = MessageWriter<'w, PointerPickEvent3d>;

pub(super) fn rebase_pointer_routes(
    event: Res<WorldOriginRebaseEvent>,
    mut routes: ResMut<PointerRoutes>,
) {
    for track in routes.0.values_mut() {
        for pick in track
            .hover
            .iter_mut()
            .chain(track.presses.values_mut().map(|press| &mut press.last_hit))
        {
            pick.hit.point -= event.delta;
        }
    }
}

pub(super) fn dispatch_scene_picks(
    input: Res<InputFrame>,
    pointer: WorldPointer<'_, '_>,
    cameras: Query<&RayPick3d>,
    entities: &Entities,
    hits: Res<WorldPointerHits3d>,
    mut routes: ResMut<PointerRoutes>,
    mut events: Picks,
) {
    if input.is_resolved() {
        return;
    }
    routes.0.retain(|(window, _, _), track| {
        let present = |pick: PointerPick3d| {
            cameras.contains(pick.camera) && pointer.is_3d_view_presented(*window, pick.view)
        };
        track.presses.retain(|&button, press| {
            if !entities.contains_spawned(press.last_hit.hit.entity) {
                return false;
            }
            if present(press.last_hit) {
                return true;
            }
            press.cancel(button, None, &mut events);
            false
        });
        if track
            .hover
            .is_some_and(|pick| !entities.contains_spawned(pick.hit.entity) || !present(pick))
        {
            track.set_hover(None, &mut events);
        }
        track.live()
    });
    for (index, edge) in input.edges().iter().enumerate() {
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if geometry_retired(event) || event == InputWindowEvent::Focused(false) {
                routes.0.retain(|(tracked_window, _, _), track| {
                    if *tracked_window != window {
                        return true;
                    }
                    track.cancel(None, &mut events);
                    false
                });
            }
            continue;
        }
        let Some((source, intent, position)) = pointer_intent(&edge.kind) else {
            continue;
        };
        let key = (window, edge.seat, source);
        if matches!(intent, Intent::Cancel) {
            if let Some(mut track) = routes.0.remove(&key) {
                track.cancel(position, &mut events);
            }
            continue;
        }
        let consumed = input.is_consumed(index);
        let hit = position.filter(|_| !consumed).and_then(|logical_position| {
            let (ray, hit) = hits.get(index)?;
            Some(PointerPick3d {
                window,
                camera: ray.camera,
                view: ray.view,
                seat: edge.seat,
                pointer: source,
                logical_position,
                hit: hit?,
            })
        });
        if hit.is_none() && !routes.0.contains_key(&key) {
            continue;
        }
        let track = routes.0.entry(key).or_default();
        track.set_hover(hit, &mut events);
        match intent {
            Intent::Move => {
                if let Some(position) = position {
                    track.move_pressed(position, hit, consumed, &mut events);
                }
            }
            Intent::Down(button) => {
                if let Some(pick) = hit
                    && let std::collections::btree_map::Entry::Vacant(entry) =
                        track.presses.entry(button)
                {
                    let slop = cameras
                        .get(pick.camera)
                        .map_or(4.0, |camera| camera.drag_threshold);
                    let slop = if slop.is_finite() && slop >= 0.0 {
                        slop
                    } else {
                        4.0
                    };
                    entry.insert(Press {
                        last_hit: pick,
                        start: pick.logical_position,
                        previous: pick.logical_position,
                        slop,
                        dragging: false,
                    });
                    events.write(PointerPickEvent3d::Down { pick, button });
                }
            }
            Intent::Up(button) => {
                track.release(button, position, hit, &mut events);
                if matches!(source, PickPointer3d::Touch(_)) {
                    track.set_hover(None, &mut events);
                }
            }
            Intent::Cancel => {}
        }
        if !track.live() {
            routes.0.remove(&key);
        }
    }
}

impl PointerTrack {
    fn live(&self) -> bool {
        self.hover.is_some() || !self.presses.is_empty()
    }

    fn set_hover(&mut self, hit: Option<PointerPick3d>, events: &mut Picks) {
        let old = std::mem::replace(&mut self.hover, hit);
        if let (Some(old), Some(hit)) = (old, hit)
            && same_target(old, hit)
        {
            return;
        }
        if let Some(pick) = old {
            events.write(PointerPickEvent3d::Out(pick));
        }
        if let Some(pick) = hit {
            events.write(PointerPickEvent3d::Over(pick));
        }
    }

    fn cancel(&mut self, position: Option<Vec2>, events: &mut Picks) {
        for (button, press) in std::mem::take(&mut self.presses) {
            press.cancel(button, position, events);
        }
        self.set_hover(None, events);
    }

    fn move_pressed(
        &mut self,
        position: Vec2,
        hit: Option<PointerPick3d>,
        consumed: bool,
        events: &mut Picks,
    ) {
        for (&button, press) in &mut self.presses {
            let delta = position - press.previous;
            press.previous = position;
            if let Some(hit) = hit.filter(|&hit| same_target(hit, press.last_hit)) {
                press.last_hit = hit;
            }
            press.dragging |= press.start.distance(position) > press.slop;
            if press.dragging && !consumed && delta != Vec2::ZERO {
                events.write(PointerPickEvent3d::Drag {
                    pick: PointerPick3d {
                        logical_position: position,
                        ..press.last_hit
                    },
                    button,
                    delta,
                });
            }
        }
    }

    fn release(
        &mut self,
        button: MouseButton,
        position: Option<Vec2>,
        hit: Option<PointerPick3d>,
        events: &mut Picks,
    ) {
        let Some(press) = self.presses.remove(&button) else {
            return;
        };
        let same = hit.filter(|&hit| same_target(hit, press.last_hit));
        let pick = same.unwrap_or(PointerPick3d {
            logical_position: position.unwrap_or(press.previous),
            ..press.last_hit
        });
        events.write(PointerPickEvent3d::Up { pick, button });
        if same.is_some()
            && !press.dragging
            && press.start.distance(pick.logical_position) <= press.slop
        {
            events.write(PointerPickEvent3d::Click { pick, button });
        }
    }
}

impl Press {
    fn cancel(&self, button: MouseButton, position: Option<Vec2>, events: &mut Picks) {
        events.write(PointerPickEvent3d::Cancel {
            pick: PointerPick3d {
                logical_position: position.unwrap_or(self.previous),
                ..self.last_hit
            },
            button,
        });
    }
}

fn same_target(lhs: PointerPick3d, rhs: PointerPick3d) -> bool {
    lhs.view == rhs.view && lhs.hit.entity == rhs.hit.entity
}

#[derive(Clone, Copy)]
enum Intent {
    Move,
    Down(MouseButton),
    Up(MouseButton),
    Cancel,
}

fn pointer_intent(kind: &InputEdgeKind) -> Option<(PickPointer3d, Intent, Option<Vec2>)> {
    let (pointer, intent, position) = match *kind {
        InputEdgeKind::PointerMoved { pointer, position } => (
            PickPointer3d::Pointer(pointer),
            Intent::Move,
            Some(position),
        ),
        InputEdgeKind::PointerLeft { pointer } | InputEdgeKind::PointerCaptureLost { pointer } => {
            (PickPointer3d::Pointer(pointer), Intent::Cancel, None)
        }
        InputEdgeKind::PointerButton {
            pointer,
            button,
            phase,
            position,
        } => (
            PickPointer3d::Pointer(pointer),
            match phase {
                ButtonTransitionPhase::Pressed => Intent::Down(button),
                ButtonTransitionPhase::Released => Intent::Up(button),
            },
            position,
        ),
        InputEdgeKind::Touch {
            id,
            phase,
            position,
            ..
        } => (
            PickPointer3d::Touch(id),
            match phase {
                TouchPhase::Started => Intent::Down(MouseButton::Left),
                TouchPhase::Moved => Intent::Move,
                TouchPhase::Ended => Intent::Up(MouseButton::Left),
                TouchPhase::Cancelled => Intent::Cancel,
            },
            Some(position),
        ),
        _ => return None,
    };
    Some((pointer, intent, position.filter(|point| point.is_finite())))
}
