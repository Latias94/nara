//! Shared 2D/3D pointer picking state machine (hover, press, drag, click, cancel).

use std::collections::BTreeMap;

use nara_core::Vec2;
use nara_ecs::{Entity, Message, MessageWriter, Resource, bevy_ecs::entity::Entities};
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, MouseButton, TouchPhase,
};
use nara_render_core::RenderViewId;
use nara_window::WindowId;

/// The native pointer or touch contact associated with a scene pick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PickPointer {
    Pointer(InputPointerId),
    Touch(u64),
}

/// Dimension-specific hit payload carrying the resolved target entity.
pub trait PickHit: Copy + Send + Sync + 'static {
    fn entity(&self) -> Entity;
}

/// A pointer and its hit through a specific displayed camera view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerPick<H> {
    pub window: WindowId,
    pub camera: Entity,
    pub view: RenderViewId,
    pub seat: InputSeatId,
    pub pointer: PickPointer,
    pub logical_position: Vec2,
    pub hit: H,
}

/// Ordered scene pointer edges after UI arbitration. These events do not consume gameplay input.
/// A release or drag outside the press target retains the last hit on that target. Focus loss
/// and pointer capture loss cancel the press and emit `Out` for the old hover without synthesizing
/// a click.
#[derive(Clone, Copy, Debug, PartialEq, Message)]
pub enum PointerPickEvent<H: Send + Sync + 'static> {
    Over(PointerPick<H>),
    Out(PointerPick<H>),
    Down {
        pick: PointerPick<H>,
        button: MouseButton,
    },
    Up {
        pick: PointerPick<H>,
        button: MouseButton,
    },
    Cancel {
        pick: PointerPick<H>,
        button: MouseButton,
    },
    Click {
        pick: PointerPick<H>,
        button: MouseButton,
    },
    Drag {
        pick: PointerPick<H>,
        button: MouseButton,
        delta: Vec2,
    },
}

impl<H: Send + Sync + 'static> PointerPickEvent<H> {
    #[must_use]
    pub const fn pick(&self) -> &PointerPick<H> {
        match self {
            Self::Over(pick)
            | Self::Out(pick)
            | Self::Down { pick, .. }
            | Self::Up { pick, .. }
            | Self::Cancel { pick, .. }
            | Self::Click { pick, .. }
            | Self::Drag { pick, .. } => pick,
        }
    }
}

pub(crate) fn geometry_retired(event: InputWindowEvent) -> bool {
    matches!(
        event,
        InputWindowEvent::Resized { .. }
            | InputWindowEvent::ScaleFactorChanged { .. }
            | InputWindowEvent::CloseRequested
            | InputWindowEvent::SurfaceRetired
    )
}

type PointerKey = (WindowId, InputSeatId, PickPointer);

#[derive(Resource)]
pub(crate) struct PointerRoutes<H: PickHit>(BTreeMap<PointerKey, PointerTrack<H>>);

impl<H: PickHit> Default for PointerRoutes<H> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

struct PointerTrack<H> {
    hover: Option<PointerPick<H>>,
    presses: BTreeMap<MouseButton, Press<H>>,
}

impl<H> Default for PointerTrack<H> {
    fn default() -> Self {
        Self {
            hover: None,
            presses: BTreeMap::new(),
        }
    }
}

struct Press<H> {
    last_hit: PointerPick<H>,
    start: Vec2,
    previous: Vec2,
    slop: f32,
    dragging: bool,
}

#[derive(Clone, Copy)]
enum Intent {
    Move,
    Down(MouseButton),
    Up(MouseButton),
    Cancel,
}

impl<H: PickHit> PointerRoutes<H> {
    #[cfg(feature = "3d")]
    pub(crate) fn for_each_pick_mut(&mut self, mut visit: impl FnMut(&mut PointerPick<H>)) {
        for track in self.0.values_mut() {
            for pick in track
                .hover
                .iter_mut()
                .chain(track.presses.values_mut().map(|press| &mut press.last_hit))
            {
                visit(pick);
            }
        }
    }

    pub(crate) fn prune(
        &mut self,
        entities: &Entities,
        is_present: impl Fn(WindowId, PointerPick<H>) -> bool,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        self.0.retain(|(window, _, _), track| {
            track.presses.retain(|&button, press| {
                if !entities.contains_spawned(press.last_hit.hit.entity()) {
                    return false;
                }
                if is_present(*window, press.last_hit) {
                    return true;
                }
                press.cancel(button, None, events);
                false
            });
            if track.hover.is_some_and(|pick| {
                !entities.contains_spawned(pick.hit.entity()) || !is_present(*window, pick)
            }) {
                track.set_hover(None, events);
            }
            track.live()
        });
    }

    pub(crate) fn dispatch_edges<C>(
        &mut self,
        input: &InputFrame,
        context: &mut C,
        mut on_window_event: impl FnMut(&mut C, WindowId, InputWindowEvent),
        mut resolve_hit: impl FnMut(
            &mut C,
            usize,
            &InputEdge,
            WindowId,
            PickPointer,
            Vec2,
        ) -> Option<PointerPick<H>>,
        mut drag_threshold: impl FnMut(Entity) -> f32,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        for (index, edge) in input.edges().iter().enumerate() {
            let window = WindowId::new(edge.window.get());
            if let InputEdgeKind::Window(event) = edge.kind {
                on_window_event(context, window, event);
                if geometry_retired(event) || event == InputWindowEvent::Focused(false) {
                    self.0.retain(|(tracked_window, _, _), track| {
                        if *tracked_window != window {
                            return true;
                        }
                        track.cancel(None, events);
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
                if let Some(mut track) = self.0.remove(&key) {
                    track.cancel(position, events);
                }
                continue;
            }
            let consumed = input.is_consumed(index);
            let hit = position.filter(|_| !consumed).and_then(|logical_position| {
                resolve_hit(context, index, edge, window, source, logical_position)
            });
            if hit.is_none() && !self.0.contains_key(&key) {
                continue;
            }
            let track = self.0.entry(key).or_default();
            track.set_hover(hit, events);
            match intent {
                Intent::Move => {
                    if let Some(position) = position {
                        track.move_pressed(position, hit, consumed, events);
                    }
                }
                Intent::Down(button) => {
                    if let Some(pick) = hit
                        && let std::collections::btree_map::Entry::Vacant(entry) =
                            track.presses.entry(button)
                    {
                        let slop = drag_threshold(pick.camera);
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
                        events.write(PointerPickEvent::Down { pick, button });
                    }
                }
                Intent::Up(button) => {
                    track.release(button, position, hit, events);
                    if matches!(source, PickPointer::Touch(_)) {
                        track.set_hover(None, events);
                    }
                }
                Intent::Cancel => {}
            }
            if !track.live() {
                self.0.remove(&key);
            }
        }
    }
}

impl<H: PickHit> PointerTrack<H> {
    fn live(&self) -> bool {
        self.hover.is_some() || !self.presses.is_empty()
    }

    fn set_hover(
        &mut self,
        hit: Option<PointerPick<H>>,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        let old = std::mem::replace(&mut self.hover, hit);
        if let (Some(old), Some(hit)) = (old, hit)
            && same_target(old, hit)
        {
            return;
        }
        if let Some(pick) = old {
            events.write(PointerPickEvent::Out(pick));
        }
        if let Some(pick) = hit {
            events.write(PointerPickEvent::Over(pick));
        }
    }

    fn cancel(&mut self, position: Option<Vec2>, events: &mut MessageWriter<PointerPickEvent<H>>) {
        for (button, press) in std::mem::take(&mut self.presses) {
            press.cancel(button, position, events);
        }
        self.set_hover(None, events);
    }

    fn move_pressed(
        &mut self,
        position: Vec2,
        hit: Option<PointerPick<H>>,
        consumed: bool,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        for (&button, press) in &mut self.presses {
            let delta = position - press.previous;
            press.previous = position;
            if let Some(hit) = hit.filter(|&hit| same_target(hit, press.last_hit)) {
                press.last_hit = hit;
            }
            press.dragging |= press.start.distance(position) > press.slop;
            if press.dragging && !consumed && delta != Vec2::ZERO {
                events.write(PointerPickEvent::Drag {
                    pick: PointerPick {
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
        hit: Option<PointerPick<H>>,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        let Some(press) = self.presses.remove(&button) else {
            return;
        };
        let same = hit.filter(|&hit| same_target(hit, press.last_hit));
        let pick = same.unwrap_or(PointerPick {
            logical_position: position.unwrap_or(press.previous),
            ..press.last_hit
        });
        events.write(PointerPickEvent::Up { pick, button });
        if same.is_some()
            && !press.dragging
            && press.start.distance(pick.logical_position) <= press.slop
        {
            events.write(PointerPickEvent::Click { pick, button });
        }
    }
}

impl<H: PickHit> Press<H> {
    fn cancel(
        &self,
        button: MouseButton,
        position: Option<Vec2>,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        events.write(PointerPickEvent::Cancel {
            pick: PointerPick {
                logical_position: position.unwrap_or(self.previous),
                ..self.last_hit
            },
            button,
        });
    }
}

fn same_target<H: PickHit>(lhs: PointerPick<H>, rhs: PointerPick<H>) -> bool {
    lhs.view == rhs.view && lhs.hit.entity() == rhs.hit.entity()
}

fn pointer_intent(kind: &InputEdgeKind) -> Option<(PickPointer, Intent, Option<Vec2>)> {
    let (pointer, intent, position) = match *kind {
        InputEdgeKind::PointerMoved { pointer, position } => {
            (PickPointer::Pointer(pointer), Intent::Move, Some(position))
        }
        InputEdgeKind::PointerLeft { pointer } | InputEdgeKind::PointerCaptureLost { pointer } => {
            (PickPointer::Pointer(pointer), Intent::Cancel, None)
        }
        InputEdgeKind::PointerButton {
            pointer,
            button,
            phase,
            position,
        } => (
            PickPointer::Pointer(pointer),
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
            PickPointer::Touch(id),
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
