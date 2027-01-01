use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    hash::Hash,
};

use nara_core::Vec2;
use nara_ecs::{Messages, ResMut, Resource};

use crate::{
    ActiveInputDevice, ButtonTransitionPhase, GamepadInputKind, InputEdge, InputEdgeKind,
    InputFrame, InputPointerId, InputSeatId, InputWindowEvent, InputWindowId, KeyCode, MouseButton,
    axis::Motion, devices::WindowSamples,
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
    raw_deltas: BTreeMap<Pointer, Motion>,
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
            .map_or(Vec2::ZERO, Motion::finite)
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
            .map_or(Vec2::ZERO, Motion::finite)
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

mod projection;
pub(crate) use projection::project_input;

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
    fn extreme_raw_motion_saturates_only_at_readout() {
        for (xs, expected) in [
            (&[1e20][..], 1e20),
            (&[f32::MAX, f32::MAX][..], f32::MAX),
            (&[f32::MAX, f32::MAX, -f32::MAX][..], f32::MAX),
        ] {
            let mut app = App::new();
            app.add_plugin(InputPlugin).unwrap();
            let pointer = InputPointerId::PRIMARY;
            let window = InputWindowId::PRIMARY;
            let seat = InputSeatId::PRIMARY;
            for &x in xs {
                app.world_mut()
                    .unwrap()
                    .write_message(InputEdge::new(
                        window,
                        seat,
                        InputEdgeKind::MouseMotion {
                            pointer,
                            delta: Vec2::new(x, 0.),
                        },
                    ))
                    .unwrap();
            }
            app.add_systems(nara_app::CoreStage::Update, move |frame: nara_ecs::Res<InputFrame>, pointers: nara_ecs::Res<PointerState>| {
                let expected = Vec2::new(expected, 0.);
                assert_eq!(pointers.raw_delta(), expected);
                assert_eq!(pointers.raw_delta_at(window, seat, pointer), expected);
                assert_eq!(frame.edges().len(), 1);
                assert!(matches!(frame.edges()[0].kind, InputEdgeKind::MouseMotion { delta, .. } if delta == expected));
            }).unwrap();
            app.update().unwrap();
        }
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
