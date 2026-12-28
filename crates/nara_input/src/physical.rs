use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    hash::Hash,
};

use nara_core::Vec2;
use nara_ecs::{Messages, ResMut, Resource};

use crate::{
    ActiveInputDevice, ButtonTransitionPhase, GamepadInputKind, InputEdge, InputEdgeKind,
    InputFrame, InputPointerId, InputSeatId, InputWindowEvent, InputWindowId, KeyCode, MouseButton,
    devices::WindowSamples,
};

type Endpoint = (InputWindowId, InputSeatId);
type Pointer = (Endpoint, InputPointerId);
type ButtonOwner = (Endpoint, Option<InputPointerId>);

/// One physical button change in the current app frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonTransition<T> {
    pub window: InputWindowId,
    pub seat: InputSeatId,
    pub pointer: Option<InputPointerId>,
    button: T,
    phase: ButtonTransitionPhase,
}

impl<T: Copy> ButtonTransition<T> {
    #[must_use]
    pub const fn button(self) -> T {
        self.button
    }

    #[must_use]
    pub const fn phase(self) -> ButtonTransitionPhase {
        self.phase
    }
}

/// Physical held buttons and their current-frame transitions. UI consumption only affects actions.
#[derive(Debug, Resource)]
pub struct ButtonInput<T> {
    held: BTreeSet<(ButtonOwner, T)>,
    pressed: BTreeMap<T, usize>,
    transitions: Vec<ButtonTransition<T>>,
    just_pressed: HashSet<T>,
    just_released: HashSet<T>,
}

impl<T> Default for ButtonInput<T> {
    fn default() -> Self {
        Self {
            held: BTreeSet::new(),
            pressed: BTreeMap::new(),
            transitions: Vec::new(),
            just_pressed: HashSet::new(),
            just_released: HashSet::new(),
        }
    }
}

impl<T: Copy + Ord> ButtonInput<T> {
    #[must_use]
    pub fn pressed(&self, button: T) -> bool {
        self.pressed.contains_key(&button)
    }

    #[must_use]
    pub fn pressed_at(&self, window: InputWindowId, seat: InputSeatId, button: T) -> bool {
        self.held
            .iter()
            .any(|((endpoint, _), held)| *endpoint == (window, seat) && *held == button)
    }

    #[must_use]
    pub fn any_pressed(&self, buttons: impl IntoIterator<Item = T>) -> bool {
        buttons.into_iter().any(|button| self.pressed(button))
    }

    #[must_use]
    pub fn all_pressed(&self, buttons: impl IntoIterator<Item = T>) -> bool {
        buttons.into_iter().all(|button| self.pressed(button))
    }

    pub fn just_pressed_buttons(&self) -> impl Iterator<Item = T> + '_ {
        self.buttons_with_phase(ButtonTransitionPhase::Pressed)
    }

    pub fn just_released_buttons(&self) -> impl Iterator<Item = T> + '_ {
        self.buttons_with_phase(ButtonTransitionPhase::Released)
    }

    pub fn pressed_buttons(&self) -> impl Iterator<Item = T> + '_ {
        self.pressed.keys().copied()
    }

    #[must_use]
    pub fn transitions(&self) -> &[ButtonTransition<T>] {
        &self.transitions
    }

    fn buttons_with_phase(&self, phase: ButtonTransitionPhase) -> impl Iterator<Item = T> + '_ {
        self.transitions
            .iter()
            .filter_map(move |edge| (edge.phase == phase).then_some(edge.button))
    }
}

impl<T: Copy + Ord + Hash> ButtonInput<T> {
    #[must_use]
    pub fn just_pressed(&self, button: T) -> bool {
        self.just_pressed.contains(&button)
    }

    #[must_use]
    pub fn just_released(&self, button: T) -> bool {
        self.just_released.contains(&button)
    }

    #[must_use]
    pub fn any_just_pressed(&self, buttons: impl IntoIterator<Item = T>) -> bool {
        buttons.into_iter().any(|button| self.just_pressed(button))
    }

    #[must_use]
    pub fn any_just_released(&self, buttons: impl IntoIterator<Item = T>) -> bool {
        buttons.into_iter().any(|button| self.just_released(button))
    }

    /// Clears this button's press observations for the frame and returns whether any were present.
    pub fn clear_just_pressed(&mut self, button: T) -> bool {
        if !self.just_pressed.remove(&button) {
            return false;
        }
        self.transitions
            .retain(|edge| edge.button != button || edge.phase != ButtonTransitionPhase::Pressed);
        true
    }

    fn apply(&mut self, owner: ButtonOwner, button: T, phase: ButtonTransitionPhase) -> bool {
        let changed = match phase {
            ButtonTransitionPhase::Pressed => self.held.insert((owner, button)),
            ButtonTransitionPhase::Released => self.held.remove(&(owner, button)),
        };
        if changed {
            match phase {
                ButtonTransitionPhase::Pressed => {
                    self.just_pressed.insert(button);
                    *self.pressed.entry(button).or_default() += 1;
                }
                ButtonTransitionPhase::Released => {
                    self.just_released.insert(button);
                    Self::remove_press(&mut self.pressed, button);
                }
            }
            self.transitions.push(transition(owner, button, phase));
        }
        changed
    }

    fn release(
        &mut self,
        matches: impl Fn(ButtonOwner) -> bool,
        mut emit: impl FnMut(ButtonOwner, T),
    ) {
        for (owner, button) in self.held.extract_if(.., |(owner, _)| matches(*owner)) {
            Self::remove_press(&mut self.pressed, button);
            self.just_released.insert(button);
            self.transitions
                .push(transition(owner, button, ButtonTransitionPhase::Released));
            emit(owner, button);
        }
    }

    fn clear_held(&mut self, matches: impl Fn(ButtonOwner) -> bool) {
        for (_, button) in self.held.extract_if(.., |(owner, _)| matches(*owner)) {
            Self::remove_press(&mut self.pressed, button);
        }
    }

    fn remove_press(pressed: &mut BTreeMap<T, usize>, button: T) {
        if let std::collections::btree_map::Entry::Occupied(mut entry) = pressed.entry(button) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }

    pub(crate) fn clear_transitions(&mut self) {
        if !self.transitions.is_empty() {
            self.transitions.clear();
            self.just_pressed.clear();
            self.just_released.clear();
        }
    }
}

fn transition<T>(
    ((window, seat), pointer): ButtonOwner,
    button: T,
    phase: ButtonTransitionPhase,
) -> ButtonTransition<T> {
    ButtonTransition {
        window,
        seat,
        pointer,
        button,
        phase,
    }
}

/// Latest logical pointer positions and per-frame raw relative mouse deltas.
/// Positions are retained until leave, focus loss, or geometry changes; deltas clear each frame.
#[derive(Debug, Default, Resource)]
pub struct PointerState {
    positions: BTreeMap<Pointer, Vec2>,
    last: Option<Pointer>,
    raw_deltas: BTreeMap<Pointer, Vec2>,
    last_delta: Option<Pointer>,
}

impl PointerState {
    #[must_use]
    pub fn position(&self) -> Option<Vec2> {
        self.last
            .and_then(|owner| self.positions.get(&owner).copied())
    }

    #[must_use]
    pub fn position_at(
        &self,
        window: InputWindowId,
        seat: InputSeatId,
        pointer: InputPointerId,
    ) -> Option<Vec2> {
        self.positions.get(&((window, seat), pointer)).copied()
    }

    /// Accumulated raw relative mouse motion delta for the latest active pointer this frame.
    #[must_use]
    pub fn raw_delta(&self) -> Vec2 {
        self.last_delta
            .and_then(|owner| self.raw_deltas.get(&owner).copied())
            .unwrap_or(Vec2::ZERO)
    }

    /// Accumulated raw relative mouse motion delta for a specific window, seat, and pointer.
    #[must_use]
    pub fn raw_delta_at(
        &self,
        window: InputWindowId,
        seat: InputSeatId,
        pointer: InputPointerId,
    ) -> Vec2 {
        self.raw_deltas
            .get(&((window, seat), pointer))
            .copied()
            .unwrap_or(Vec2::ZERO)
    }

    pub(crate) fn clear_deltas(&mut self) {
        if !self.raw_deltas.is_empty() {
            self.raw_deltas.clear();
        }
        self.last_delta = None;
    }

    fn clear(&mut self, matches: impl Fn(Pointer) -> bool) {
        self.positions.retain(|owner, _| !matches(*owner));
        if self.last.is_some_and(&matches) {
            self.last = None;
        }
        self.raw_deltas.retain(|owner, _| !matches(*owner));
        if self.last_delta.is_some_and(matches) {
            self.last_delta = None;
        }
    }
}

#[derive(Default, Resource)]
pub(crate) struct PhysicalInput {
    blurred: BTreeSet<InputWindowId>,
    samples: WindowSamples,
}

impl PhysicalInput {
    pub(crate) fn cancel_composition(&mut self, window: InputWindowId, seat: InputSeatId) -> bool {
        self.samples.cancel_composition((window, seat))
    }
}

#[derive(nara_ecs::SystemParam)]
pub(crate) struct ProjectionInputs<'w> {
    incoming: ResMut<'w, Messages<InputEdge>>,
    physical: ResMut<'w, PhysicalInput>,
    frame: ResMut<'w, InputFrame>,
    keyboard: ResMut<'w, ButtonInput<KeyCode>>,
    mouse: ResMut<'w, ButtonInput<MouseButton>>,
    pointers: ResMut<'w, PointerState>,
    active: ResMut<'w, ActiveInputDevice>,
    ledger: ResMut<'w, crate::InputCorrelationLedger>,
}
pub(crate) fn project_input(params: ProjectionInputs<'_>) {
    let ProjectionInputs {
        mut incoming,
        mut physical,
        mut frame,
        mut keyboard,
        mut mouse,
        mut pointers,
        mut active,
        mut ledger,
    } = params;
    if frame.projected {
        return;
    }
    frame.projected = true;
    for mut edge in incoming.drain() {
        let correlation = edge.correlation;
        let mut reject = || {
            if let Some(correlation) = correlation {
                ledger.record(crate::InputDispositionRecord {
                    correlation,
                    edge_id: crate::state::next_revision().0,
                    contribution_id: None,
                    owner: crate::InputConsumptionOwner::System,
                    reason: crate::InputDispositionReason::Rejected,
                });
            }
        };
        let endpoint = (edge.window, edge.seat);
        if physical.blurred.contains(&edge.window)
            && !matches!(
                edge.kind,
                InputEdgeKind::Window(_)
                    | InputEdgeKind::PointerMoved { .. }
                    | InputEdgeKind::PointerLeft { .. }
                    | InputEdgeKind::PointerCaptureLost { .. }
                    | InputEdgeKind::Gamepad {
                        kind: GamepadInputKind::Connected | GamepadInputKind::Disconnected,
                        ..
                    }
            )
        {
            reject();
            continue;
        }
        let loss = match &mut edge.kind {
            InputEdgeKind::Key { key, phase } => {
                if !keyboard.apply((endpoint, None), *key, *phase) {
                    reject();
                    continue;
                }
                None
            }
            InputEdgeKind::PointerMoved { pointer, position } => {
                if !position.is_finite() {
                    reject();
                    continue;
                }
                let owner = (endpoint, *pointer);
                let previous = pointers.positions.insert(owner, *position);
                if let Some(previous) = previous
                    && !physical.blurred.contains(&edge.window)
                {
                    let delta = *position - previous;
                    if delta.is_finite() && delta != Vec2::ZERO {
                        let index = frame.edges.len();
                        frame.pointer_deltas.push((index, delta));
                    }
                }
                pointers.last = Some(owner);
                None
            }
            InputEdgeKind::MouseMotion { pointer, delta } => {
                if !delta.is_finite() || *delta == Vec2::ZERO {
                    reject();
                    continue;
                }
                let owner = (endpoint, *pointer);
                *pointers.raw_deltas.entry(owner).or_insert(Vec2::ZERO) += *delta;
                pointers.last_delta = Some(owner);
                None
            }
            InputEdgeKind::PointerButton {
                pointer,
                button,
                phase,
                position,
            } => {
                if !mouse.apply((endpoint, Some(*pointer)), *button, *phase) {
                    reject();
                    continue;
                }
                *position = position
                    .filter(|value| value.is_finite())
                    .or_else(|| pointers.position_at(edge.window, edge.seat, *pointer));
                None
            }
            InputEdgeKind::Wheel {
                pointer,
                delta,
                position,
                ..
            } => {
                if !delta.is_finite() {
                    reject();
                    continue;
                }
                *position = position
                    .filter(|value| value.is_finite())
                    .or_else(|| pointers.position_at(edge.window, edge.seat, *pointer));
                None
            }
            InputEdgeKind::PointerLeft { pointer } => Some(PhysicalLoss::Pointer(*pointer)),
            InputEdgeKind::PointerCaptureLost { pointer } => Some(PhysicalLoss::Capture(*pointer)),
            InputEdgeKind::Window(event) => match event {
                InputWindowEvent::ApplicationSuspended => Some(PhysicalLoss::Application),
                InputWindowEvent::ViewportMetricsChanged {
                    logical_width,
                    logical_height,
                    usable_min,
                    usable_max,
                    ..
                } if logical_width.is_finite()
                    && logical_height.is_finite()
                    && *logical_width >= 0.
                    && *logical_height >= 0.
                    && (0..2).all(|i| {
                        usable_min[i].is_finite()
                            && usable_max[i].is_finite()
                            && usable_min[i] <= usable_max[i]
                    }) =>
                {
                    Some(PhysicalLoss::WindowPointers)
                }
                InputWindowEvent::Focused(true) => {
                    physical.blurred.remove(&edge.window);
                    None
                }
                InputWindowEvent::Focused(false) => {
                    physical.blurred.insert(edge.window);
                    Some(PhysicalLoss::Window)
                }
                InputWindowEvent::CloseRequested => {
                    physical.blurred.insert(edge.window);
                    Some(PhysicalLoss::Window)
                }
                InputWindowEvent::SurfaceRetired => {
                    physical.blurred.remove(&edge.window);
                    Some(PhysicalLoss::Window)
                }
                InputWindowEvent::Resized { logical_size } if logical_size.is_finite() => {
                    Some(PhysicalLoss::WindowPointers)
                }
                InputWindowEvent::ScaleFactorChanged { scale_factor }
                    if scale_factor.is_finite() && *scale_factor > 0.0 =>
                {
                    Some(PhysicalLoss::WindowPointers)
                }
                _ => {
                    reject();
                    continue;
                }
            },
            _ => {
                if !physical.samples.accept(&mut edge) {
                    reject();
                    continue;
                }
                None
            }
        };
        if !matches!(edge.kind, InputEdgeKind::PointerMoved { .. })
            || !physical.blurred.contains(&edge.window)
        {
            active.observe(&edge);
        }
        // Coalesce adjacent raw mouse motion deltas for the same pointer so high-polling mice
        // stay O(1) per frame without reordering across button or key transitions.
        if let InputEdgeKind::MouseMotion { pointer, delta } = edge.kind
            && let Some(last) = frame.edges.last_mut()
            && correlation.is_none()
            && last.correlation.is_none()
            && last.window == edge.window
            && last.seat == edge.seat
            && let InputEdgeKind::MouseMotion {
                pointer: prev_pointer,
                delta: prev_delta,
            } = &mut last.kind
            && *prev_pointer == pointer
        {
            *prev_delta += delta;
        } else {
            frame.edges.push(edge);
        }
        let Some(loss) = loss else {
            continue;
        };
        let mut emit = |window, seat, kind| {
            let mut projected = InputEdge::new(window, seat, kind);
            projected.correlation = correlation;
            frame.edges.push(projected);
        };
        let affected = |(owner, pointer): ButtonOwner| {
            (matches!(loss, PhysicalLoss::Application) || owner.0 == endpoint.0)
                && match loss {
                    PhysicalLoss::Pointer(only) | PhysicalLoss::Capture(only) => {
                        owner == endpoint && pointer == Some(only)
                    }
                    _ => true,
                }
        };
        if matches!(loss, PhysicalLoss::Window | PhysicalLoss::Application) {
            keyboard.release(affected, |((window, seat), _), key| {
                emit(
                    window,
                    seat,
                    InputEdgeKind::Key {
                        key,
                        phase: ButtonTransitionPhase::Released,
                    },
                )
            });
            physical.samples.cancel(
                matches!(loss, PhysicalLoss::Window).then_some(endpoint.0),
                true,
                &mut emit,
            );
        } else if matches!(loss, PhysicalLoss::WindowPointers) {
            physical.samples.cancel(Some(endpoint.0), false, &mut emit);
        }
        if matches!(loss, PhysicalLoss::Capture(_)) {
            mouse.clear_held(affected);
        } else {
            mouse.release(affected, |((window, seat), id), button| {
                if let Some(pointer) = id {
                    emit(
                        window,
                        seat,
                        InputEdgeKind::PointerButton {
                            pointer,
                            button,
                            phase: ButtonTransitionPhase::Released,
                            position: None,
                        },
                    );
                }
            });
        }
        pointers.clear(|(owner, pointer)| affected((owner, Some(pointer))));
    }
    let edge_count = frame.edges.len();
    frame.consumed.resize(edge_count, false);
    frame
        .owners
        .resize(edge_count, crate::InputConsumptionOwner::Unclaimed);
    frame
        .event_ids
        .extend((0..edge_count).map(|_| crate::state::next_revision().0));
}

#[derive(Clone, Copy)]
enum PhysicalLoss {
    Application,
    Window,
    WindowPointers,
    Pointer(InputPointerId),
    Capture(InputPointerId),
}

#[cfg(test)]
mod tests {
    use nara_app::App;

    use crate::{
        ButtonTransitionPhase, InputEdge, InputEdgeKind, InputFrame, InputPlugin, InputPointerId,
        InputSeatId, InputWindowEvent, InputWindowId, MouseButton, PointerState,
    };
    use nara_core::Vec2;

    #[test]
    fn viewport_cancels_touch_only_and_application_suspension_releases_all_windows() {
        use crate::{ImeEventKind, KeyCode, TouchPhase};
        let mut app = App::new();
        app.add_plugin(InputPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let mut send = |window, kind| {
            world.write_message(InputEdge::new(
                InputWindowId::new(window),
                InputSeatId::PRIMARY,
                kind,
            ));
        };
        for id in [1, 2] {
            send(
                id,
                InputEdgeKind::Key {
                    key: KeyCode::Space,
                    phase: ButtonTransitionPhase::Pressed,
                },
            );
            send(id, InputEdgeKind::Ime(ImeEventKind::Enabled));
            send(
                id,
                InputEdgeKind::Touch {
                    id: 0,
                    phase: TouchPhase::Started,
                    position: Vec2::ZERO,
                    force: None,
                },
            );
        }
        send(
            1,
            InputEdgeKind::Window(InputWindowEvent::ViewportMetricsChanged {
                geometry_revision: 2,
                logical_width: 400.,
                logical_height: 800.,
                usable_min: [0.; 2],
                usable_max: [400., 500.],
            }),
        );
        send(
            1,
            InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended),
        );
        app.add_systems(
            nara_app::CoreStage::Update,
            |frame: nara_ecs::Res<InputFrame>| {
                let edges = frame.edges();
                let suspend = edges
                    .iter()
                    .position(|e| {
                        matches!(
                            e.kind,
                            InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended)
                        )
                    })
                    .unwrap();
                assert!(matches!(
                    edges[suspend - 1].kind,
                    InputEdgeKind::Touch {
                        phase: TouchPhase::Cancelled,
                        ..
                    }
                ));
                let released = &edges[suspend + 1..];
                for id in [1, 2] {
                    let owned = || released.iter().filter(|e| e.window.get() == id);
                    assert_eq!(
                        owned()
                            .filter(|e| matches!(
                                e.kind,
                                InputEdgeKind::Key {
                                    phase: ButtonTransitionPhase::Released,
                                    ..
                                }
                            ))
                            .count(),
                        1
                    );
                    assert_eq!(
                        owned()
                            .filter(|e| matches!(
                                e.kind,
                                InputEdgeKind::Ime(ImeEventKind::Disabled)
                            ))
                            .count(),
                        1
                    );
                    assert_eq!(
                        owned()
                            .filter(|e| matches!(
                                e.kind,
                                InputEdgeKind::Touch {
                                    phase: TouchPhase::Cancelled,
                                    ..
                                }
                            ))
                            .count(),
                        usize::from(id == 2)
                    );
                }
            },
        )
        .unwrap();
        app.update().unwrap();
    }
    #[test]
    fn raw_mouse_motion_coalesces_adjacent_deltas_and_clears_next_frame() {
        let mut app = App::new();
        app.add_plugin(InputPlugin).unwrap();
        let window = InputWindowId::PRIMARY;
        let seat = InputSeatId::PRIMARY;
        let pointer = InputPointerId::PRIMARY;

        {
            let world = app.world_mut().unwrap();
            world.write_message(InputEdge::new(
                window,
                seat,
                InputEdgeKind::MouseMotion {
                    pointer,
                    delta: Vec2::new(3.0, -1.5),
                },
            ));
            world.write_message(InputEdge::new(
                window,
                seat,
                InputEdgeKind::MouseMotion {
                    pointer,
                    delta: Vec2::new(4.5, 2.5),
                },
            ));
            // Button edge breaks coalescing so chronological order stays exact.
            world.write_message(InputEdge::new(
                window,
                seat,
                InputEdgeKind::PointerButton {
                    pointer,
                    button: MouseButton::Right,
                    phase: ButtonTransitionPhase::Pressed,
                    position: None,
                },
            ));
            world.write_message(InputEdge::new(
                window,
                seat,
                InputEdgeKind::MouseMotion {
                    pointer,
                    delta: Vec2::new(1.0, 2.0),
                },
            ));
        }

        let observed = std::sync::Arc::new(std::sync::Mutex::new((Vec2::ZERO, 0usize)));
        let sink = std::sync::Arc::clone(&observed);
        app.add_systems(
            nara_app::CoreStage::Update,
            move |frame: nara_ecs::Res<InputFrame>, pointers: nara_ecs::Res<PointerState>| {
                let mut guard = sink.lock().unwrap();
                *guard = (pointers.raw_delta(), frame.edges().len());
            },
        )
        .unwrap();

        app.update().unwrap();
        assert_eq!(*observed.lock().unwrap(), (Vec2::new(8.5, 3.0), 3));

        // Next frame without new motion clears raw_delta to zero.
        app.update().unwrap();
        assert_eq!(*observed.lock().unwrap(), (Vec2::ZERO, 0));

        // Blurred windows drop raw mouse motion.
        {
            let world = app.world_mut().unwrap();
            world.write_message(InputEdge::new(
                window,
                seat,
                InputEdgeKind::Window(InputWindowEvent::Focused(false)),
            ));
            world.write_message(InputEdge::new(
                window,
                seat,
                InputEdgeKind::MouseMotion {
                    pointer,
                    delta: Vec2::new(9.0, 9.0),
                },
            ));
        }
        app.update().unwrap();
        assert_eq!(observed.lock().unwrap().0, Vec2::ZERO);
    }
}

#[cfg(test)]
mod button_tests {
    use super::*;
    use ButtonTransitionPhase::{Pressed, Released};

    #[test]
    fn transition_index_preserves_repeated_edges_and_bulk_release_order() {
        let owner = ((InputWindowId::PRIMARY, InputSeatId::PRIMARY), None);
        let mut input = ButtonInput::default();
        for phase in [Pressed, Released, Pressed] {
            assert!(input.apply(owner, KeyCode::Space, phase));
        }
        assert!(input.apply(owner, KeyCode::KeyA, Pressed));
        input.release(|_| true, |_, _| {});
        assert_eq!(
            input.just_pressed_buttons().collect::<Vec<_>>(),
            [KeyCode::Space, KeyCode::Space, KeyCode::KeyA]
        );
        assert!(input.clear_just_pressed(KeyCode::Space));
        assert!(!input.clear_just_pressed(KeyCode::Space));
        assert_eq!(
            input.just_pressed_buttons().collect::<Vec<_>>(),
            [KeyCode::KeyA]
        );
        let releases = input.just_released_buttons().collect::<Vec<_>>();
        assert_eq!(releases.len(), 3);
        assert!(input.just_released(KeyCode::Space) && input.just_released(KeyCode::KeyA));
        input.clear_transitions();
        assert!(input.transitions().is_empty());
        assert!(!input.any_just_pressed([KeyCode::Space, KeyCode::KeyA]));
        assert!(!input.any_just_released(releases));
    }

    #[test]
    fn pressed_index_tracks_independent_owners_and_clears_only_requested_edges() {
        let a = ((InputWindowId::PRIMARY, InputSeatId::PRIMARY), None);
        let b = ((InputWindowId::new(2), InputSeatId::PRIMARY), None);
        let mut input = ButtonInput::default();
        assert!(input.apply(a, KeyCode::Space, Pressed));
        assert!(input.apply(b, KeyCode::Space, Pressed));
        assert!(input.apply(b, KeyCode::KeyA, Pressed));
        assert!(!input.apply(b, KeyCode::Space, Pressed));
        assert_eq!(
            input.pressed_buttons().collect::<Vec<_>>(),
            [KeyCode::Space, KeyCode::KeyA]
        );
        assert!(input.all_pressed([KeyCode::KeyA, KeyCode::Space]));
        assert!(input.any_pressed([KeyCode::Space, KeyCode::KeyB]));
        assert!(input.any_just_pressed([KeyCode::Space]));
        assert!(input.clear_just_pressed(KeyCode::Space));
        assert!(!input.any_just_pressed([KeyCode::Space]));
        assert!(input.just_pressed(KeyCode::KeyA));
        assert!(input.apply(a, KeyCode::Space, Released));
        assert!(input.pressed(KeyCode::Space));
        assert!(input.any_just_released([KeyCode::Space]));
        input.clear_held(|owner| owner == b);
        assert_eq!(input.pressed_buttons().count(), 0);
    }
}
