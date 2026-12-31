//! Shared 2D/3D pointer picking state machine (hover, press, drag, click, cancel).

use std::collections::BTreeMap;

use nara_core::Vec2;
use nara_ecs::{Entity, Message, MessageWriter, Resource, bevy_ecs::entity::Entities};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, MouseButton, TouchPhase,
};
use nara_render_frame::RenderViewId;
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

    fn same_object(&self, other: &Self) -> bool {
        self.entity() == other.entity()
    }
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
/// Drags retain the last hit on the press target. `distance` is the displacement from the
/// press position in logical pixels. On release `Drop` goes to the current receiver and
/// `DragEnd` goes to the source. Focus or capture loss terminates the gesture with `Cancel`.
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
    DragStart {
        pick: PointerPick<H>,
        button: MouseButton,
        distance: Vec2,
    },
    Drag {
        pick: PointerPick<H>,
        button: MouseButton,
        delta: Vec2,
    },
    DragEnd {
        pick: PointerPick<H>,
        button: MouseButton,
        distance: Vec2,
    },
    DragEnter {
        source: PointerPick<H>,
        target: PointerPick<H>,
        button: MouseButton,
        distance: Vec2,
    },
    DragLeave {
        source: PointerPick<H>,
        target: PointerPick<H>,
        button: MouseButton,
        distance: Vec2,
    },
    Drop {
        source: PointerPick<H>,
        target: PointerPick<H>,
        button: MouseButton,
        distance: Vec2,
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
            | Self::DragStart { pick, .. }
            | Self::Drag { pick, .. }
            | Self::DragEnd { pick, .. } => pick,
            Self::DragEnter { target, .. }
            | Self::DragLeave { target, .. }
            | Self::Drop { target, .. } => target,
        }
    }
}

pub(crate) fn geometry_retired(event: InputWindowEvent) -> bool {
    matches!(
        event,
        InputWindowEvent::ApplicationSuspended
            | InputWindowEvent::ViewportMetricsChanged { .. }
            | InputWindowEvent::Resized { .. }
            | InputWindowEvent::ScaleFactorChanged { .. }
            | InputWindowEvent::CloseRequested
            | InputWindowEvent::SurfaceRetired
    )
}

pub(crate) type PointerKey = (WindowId, InputSeatId, PickPointer);

#[derive(Resource)]
pub(crate) struct PointerRoutes<H: PickHit>(BTreeMap<PointerKey, PointerTrack<H>>);

impl<H: PickHit> Default for PointerRoutes<H> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

struct PointerTrack<H> {
    position: Option<Vec2>,
    blocked: bool,
    updated: bool,
    hover: Option<PointerPick<H>>,
    presses: BTreeMap<MouseButton, Press<H>>,
}

impl<H> Default for PointerTrack<H> {
    fn default() -> Self {
        Self {
            position: None,
            blocked: false,
            updated: false,
            hover: None,
            presses: BTreeMap::new(),
        }
    }
}

struct Press<H> {
    last_hit: PointerPick<H>,
    receiver: Option<PointerPick<H>>,
    start: Vec2,
    previous: Vec2,
    slop: f32,
    moved_beyond_slop: bool,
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
    pub(crate) fn for_each_pick_mut(&mut self, mut visit: impl FnMut(&mut PointerPick<H>)) {
        for track in self.0.values_mut() {
            if let Some(pick) = &mut track.hover {
                visit(pick);
            }
            for press in track.presses.values_mut() {
                visit(&mut press.last_hit);
                if let Some(pick) = &mut press.receiver {
                    visit(pick);
                }
            }
        }
    }

    pub(crate) fn cancel_windows(
        &mut self,
        retired: &[WindowId],
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        if retired.is_empty() {
            return;
        }
        self.0.retain(|(window, _, _), track| {
            if !retired.contains(window) {
                return true;
            }
            track.cancel(None, events);
            false
        });
    }

    pub(crate) fn prune(
        &mut self,
        entities: &Entities,
        enabled: &nara_ecs::Query<Entity>,
        is_present: impl Fn(WindowId, PointerPick<H>) -> bool,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        // Disabled recipients still exist and receive terminal events. Despawned
        // presses and receivers are forgotten without addressing a dead entity.
        let available = |window, pick: PointerPick<H>| {
            enabled.contains(pick.hit.entity()) && is_present(window, pick)
        };
        self.0.retain(|(window, _, _), track| {
            track.presses.retain(|&button, press| {
                if let Some(receiver) = press.receiver {
                    if !entities.contains_spawned(receiver.hit.entity()) {
                        press.receiver = None;
                    } else if !available(*window, receiver) {
                        press.set_receiver(button, press.at(press.previous), None, events);
                    }
                }
                if !entities.contains_spawned(press.last_hit.hit.entity()) {
                    press.set_receiver(button, press.at(press.previous), None, events);
                    return false;
                }
                if available(*window, press.last_hit) {
                    return true;
                }
                press.cancel(button, None, events);
                false
            });
            if track.hover.is_some_and(|pick| !available(*window, pick)) {
                track.set_hover(None, events);
            }
            track.live()
        });
    }

    pub(crate) fn refresh_hover(
        &mut self,
        mut resolve_hit: impl FnMut(PointerKey, Vec2) -> Option<PointerPick<H>>,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        for (&key, track) in &mut self.0 {
            // An input edge already performed arbitration for this pointer this frame.
            if !std::mem::take(&mut track.updated)
                && !track.blocked
                && let Some(position) = track.position
            {
                let hit = resolve_hit(key, position);
                track.set_hover(hit, events);
                for (&button, press) in &mut track.presses {
                    if press.dragging {
                        let next = hit.filter(|pick| !same_target(press.last_hit, *pick));
                        press.set_receiver(button, press.at(position), next, events);
                    }
                }
            }
        }
    }

    pub(crate) fn dispatch_edges<C>(
        &mut self,
        input: &InputFrame,
        context: &mut C,
        mut on_window_event: impl FnMut(&mut C, WindowId, InputWindowEvent),
        mut resolve_hit: impl FnMut(&mut C, usize, PointerKey, Vec2) -> Option<PointerPick<H>>,
        mut drag_threshold: impl FnMut(Entity) -> f32,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        for (index, edge) in input.edges().iter().enumerate() {
            let window = WindowId::new(edge.window.get());
            if let InputEdgeKind::Window(event) = edge.kind {
                on_window_event(context, window, event);
                if geometry_retired(event) || event == InputWindowEvent::Focused(false) {
                    self.0.retain(|(tracked_window, _, source), track| {
                        if *tracked_window != window
                            && event != InputWindowEvent::ApplicationSuspended
                        {
                            return true;
                        }
                        track.cancel(None, events);
                        // A scale change retires the logical position along with the view.
                        matches!(source, PickPointer::Pointer(_))
                            && matches!(event, InputWindowEvent::Resized { .. })
                            && track.position.is_some()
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
            let hit = position
                .filter(|_| !consumed)
                .and_then(|logical_position| resolve_hit(context, index, key, logical_position));
            if position.is_none() && !self.0.contains_key(&key) {
                continue;
            }
            let track = self.0.entry(key).or_default();
            track.position = position.or(track.position);
            track.blocked = consumed;
            track.updated = true;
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
                            receiver: None,
                            start: pick.logical_position,
                            previous: pick.logical_position,
                            slop,
                            moved_beyond_slop: false,
                            dragging: false,
                        });
                        events.write(PointerPickEvent::Down { pick, button });
                    }
                }
                Intent::Up(button) => {
                    track.release(button, position, hit, events);
                    if matches!(source, PickPointer::Touch(_)) {
                        track.set_hover(None, events);
                        track.position = None;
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
        self.position.is_some() || !self.presses.is_empty()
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
        for (button, mut press) in std::mem::take(&mut self.presses) {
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
            let distance = position - press.start;
            press.moved_beyond_slop |= distance.length() > press.slop;
            let pick = press.at(position);
            if !press.dragging && press.moved_beyond_slop && !consumed && delta != Vec2::ZERO {
                press.dragging = true;
                events.write(PointerPickEvent::DragStart {
                    pick,
                    button,
                    distance,
                });
            }
            if press.dragging {
                press.set_receiver(button, pick, hit, events);
            }
            if press.dragging && !consumed && delta != Vec2::ZERO {
                events.write(PointerPickEvent::Drag {
                    pick,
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
        let Some(mut press) = self.presses.remove(&button) else {
            return;
        };
        let same = hit.filter(|&hit| same_target(hit, press.last_hit));
        let pick = same.unwrap_or_else(|| press.at(position.unwrap_or(press.previous)));
        events.write(PointerPickEvent::Up { pick, button });
        let distance = pick.logical_position - press.start;
        if press.dragging {
            press.set_receiver(button, pick, hit, events);
            if let Some(target) = press.receiver {
                events.write(PointerPickEvent::Drop {
                    source: pick,
                    target,
                    button,
                    distance,
                });
                press.set_receiver(button, pick, None, events);
            }
            events.write(PointerPickEvent::DragEnd {
                pick,
                button,
                distance,
            });
        } else if same.is_some() && !press.moved_beyond_slop && distance.length() <= press.slop {
            events.write(PointerPickEvent::Click { pick, button });
        }
    }
}

impl<H: PickHit> Press<H> {
    fn at(&self, logical_position: Vec2) -> PointerPick<H> {
        PointerPick {
            logical_position,
            ..self.last_hit
        }
    }

    fn set_receiver(
        &mut self,
        button: MouseButton,
        source: PointerPick<H>,
        hit: Option<PointerPick<H>>,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        let hit = hit.filter(|hit| !hit.hit.same_object(&source.hit));
        let old = std::mem::replace(&mut self.receiver, hit);
        if let Some((old, hit)) = old.zip(hit)
            && same_target(old, hit)
        {
            return;
        }
        let distance = source.logical_position - self.start;
        if let Some(mut target) = old {
            target.logical_position = source.logical_position;
            events.write(PointerPickEvent::DragLeave {
                source,
                target,
                button,
                distance,
            });
        }
        if let Some(target) = hit {
            events.write(PointerPickEvent::DragEnter {
                source,
                target,
                button,
                distance,
            });
        }
    }

    fn cancel(
        &mut self,
        button: MouseButton,
        position: Option<Vec2>,
        events: &mut MessageWriter<PointerPickEvent<H>>,
    ) {
        let pick = self.at(position.unwrap_or(self.previous));
        self.set_receiver(button, pick, None, events);
        events.write(PointerPickEvent::Cancel { pick, button });
    }
}

fn same_target<H: PickHit>(lhs: PointerPick<H>, rhs: PointerPick<H>) -> bool {
    lhs.camera == rhs.camera && lhs.view == rhs.view && lhs.hit.same_object(&rhs.hit)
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
