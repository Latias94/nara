use std::{collections::BTreeMap, time::Duration};

use fret_core::{
    InputEvent, InputResponse, NavDirection,
    input::{CursorIcon as FretCursor, KeyStroke, Modifiers},
};
use nara_core::Vec2;
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    GamepadAxis, GamepadButton, GamepadInputKind, InputEdge, InputEdgeKind, InputSeatId, KeyCode,
};
use nara_window::WindowId;

use super::{
    RouteState, UiNavigationRepeatSettings,
    convert::{dpad_direction, fret_key, navigate},
};
use crate::UiId;

impl Default for UiNavigationRepeatSettings {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(400),
            repeat_interval: Duration::from_millis(80),
        }
    }
}

#[derive(Default)]
pub(crate) struct NavigationRoute {
    translation: RouteState,
    held: BTreeMap<RepeatControl, HeldControl>,
    sticks: BTreeMap<u64, Stick>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RepeatControl {
    Key(KeyCode),
    Button(u64, GamepadButton),
    Stick(u64),
}

struct HeldControl {
    owner: UiId,
    due: Duration,
}

#[derive(Default)]
struct Stick {
    axes: Vec2,
    direction: Option<NavDirection>,
}

impl Stick {
    fn update(&mut self, axis: GamepadAxis, value: f32) -> bool {
        const ENGAGE: f32 = 0.55;
        const RELEASE: f32 = 0.40;
        const OCTANT_RATIO: f32 = 0.414_213_57; // tan(22.5°)
        const SWITCH_MARGIN: f32 = 0.10;
        match axis {
            GamepadAxis::LeftStickX => self.axes.x = value,
            GamepadAxis::LeftStickY => self.axes.y = value,
            _ => return false,
        }
        let x = self.axes.x.abs();
        let y = self.axes.y.abs();
        let threshold = if self.direction.is_some() {
            RELEASE
        } else {
            ENGAGE
        };
        let direction = if self.axes.length_squared() < threshold * threshold {
            None
        } else {
            use NavDirection::*;
            let diagonal = matches!(
                self.direction,
                Some(UpLeft | UpRight | DownLeft | DownRight)
            );
            let ratio = OCTANT_RATIO
                + if diagonal {
                    -SWITCH_MARGIN
                } else {
                    SWITCH_MARGIN
                };
            let right = self.axes.x > 0.0;
            let up = self.axes.y > 0.0;
            Some(if x.min(y) >= x.max(y) * ratio {
                match (up, right) {
                    (true, true) => UpRight,
                    (true, false) => UpLeft,
                    (false, true) => DownRight,
                    (false, false) => DownLeft,
                }
            } else if x > y {
                if right { Right } else { Left }
            } else if up {
                Up
            } else {
                Down
            })
        };
        std::mem::replace(&mut self.direction, direction) != direction
    }
}

impl NavigationRoute {
    pub(crate) fn new(window: WindowId, seat: InputSeatId) -> Self {
        let mut route = Self::default();
        route.translation.reset(seat, true);
        route.translation.begin_batch((window, 0));
        route
    }

    pub(crate) fn begin_batch(&mut self) {
        self.translation.last_key_accepts_text = None;
    }

    pub(crate) fn modifiers(&self) -> Modifiers {
        self.translation.modifiers.current()
    }

    pub(crate) fn route_edge(
        &mut self,
        edge: &InputEdge,
        consumed: bool,
        now: Duration,
        settings: UiNavigationRepeatSettings,
        mut dispatch: impl FnMut(InputEvent, Option<u64>) -> (InputResponse, Option<UiId>),
    ) -> bool {
        let transition = match edge.kind {
            InputEdgeKind::Key { key, phase } if repeatable_key(key) => {
                Some((RepeatControl::Key(key), phase))
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Button { button, phase },
            } if dpad_direction(button).is_some() => {
                Some((RepeatControl::Button(gamepad, button), phase))
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Axis { axis, value },
            } if matches!(axis, GamepadAxis::LeftStickX | GamepadAxis::LeftStickY) => {
                self.translation.last_key_accepts_text = None;
                let control = RepeatControl::Stick(gamepad);
                let stick = self.sticks.entry(gamepad).or_default();
                let changed = stick.update(axis, value.get());
                let Some(direction) = stick.direction.filter(|_| !consumed) else {
                    self.held.remove(&control);
                    return false;
                };
                if !changed {
                    return self.held.contains_key(&control);
                }
                self.held.remove(&control);
                let (response, owner) = dispatch(navigate(direction, edge.seat), Some(gamepad));
                self.start_repeat(control, owner, now, settings);
                return response.consumed;
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Disconnected,
            } => {
                self.sticks.remove(&gamepad);
                self.held
                    .retain(|control, _| control.gamepad() != Some(gamepad));
                None
            }
            _ => None,
        };
        if let Some((control, phase)) = transition {
            if phase == Released || consumed {
                self.held.remove(&control);
            } else if self.held.contains_key(&control) {
                self.translation.last_key_accepts_text = None;
                return true;
            }
        }
        let mut owner = None;
        let claimed = self
            .translation
            .route_edge(edge, consumed, None, |event, gamepad| {
                let (response, target) = dispatch(event, gamepad);
                owner = target;
                (response, FretCursor::Default)
            });
        if let Some((control, Pressed)) = transition {
            self.start_repeat(control, owner, now, settings);
        }
        claimed
    }

    pub(crate) fn repeat(
        &mut self,
        now: Duration,
        settings: UiNavigationRepeatSettings,
        mut dispatch: impl FnMut(UiId, Option<(InputEvent, Option<u64>)>) -> bool,
    ) {
        let modifiers = self.translation.modifiers.current();
        let seat = self.translation.seat;
        self.held.retain(|control, held| {
            let event = (!settings.repeat_interval.is_zero() && now >= held.due)
                .then(|| match *control {
                    RepeatControl::Key(key) => fret_key(key).map(|key| InputEvent::KeyDown {
                        stroke: KeyStroke::logical(key, modifiers),
                        repeat: true,
                    }),
                    RepeatControl::Button(_, button) => {
                        dpad_direction(button).map(|direction| navigate(direction, seat))
                    }
                    RepeatControl::Stick(gamepad) => self
                        .sticks
                        .get(&gamepad)?
                        .direction
                        .map(|direction| navigate(direction, seat)),
                })
                .flatten()
                .map(|event| (event, control.gamepad()));
            if event.is_some() {
                // Emit at most once per frame and keep the cadence through variable frame times.
                let late = (now - held.due).as_nanos() % settings.repeat_interval.as_nanos();
                let late =
                    Duration::new((late / 1_000_000_000) as u64, (late % 1_000_000_000) as u32);
                held.due = now.saturating_add(settings.repeat_interval - late);
            }
            dispatch(held.owner, event)
        });
    }

    fn start_repeat(
        &mut self,
        control: RepeatControl,
        owner: Option<UiId>,
        now: Duration,
        settings: UiNavigationRepeatSettings,
    ) {
        if let Some(owner) = owner {
            self.held.insert(
                control,
                HeldControl {
                    owner,
                    due: now.saturating_add(settings.initial_delay),
                },
            );
        }
    }
}

impl RepeatControl {
    fn gamepad(self) -> Option<u64> {
        match self {
            Self::Key(_) => None,
            Self::Button(pad, _) | Self::Stick(pad) => Some(pad),
        }
    }
}

fn repeatable_key(key: KeyCode) -> bool {
    use KeyCode::*;
    matches!(
        key,
        ArrowUp | ArrowDown | ArrowLeft | ArrowRight | Backspace | NumpadBackspace
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use GamepadAxis::{LeftStickX, LeftStickY};

    #[test]
    fn stick_enters_and_leaves_diagonals_with_hysteresis() {
        let mut stick = Stick::default();
        assert!(stick.update(LeftStickX, 0.8));
        assert_eq!(stick.direction, Some(NavDirection::Right));
        assert!(!stick.update(LeftStickY, 0.35));
        assert!(stick.update(LeftStickY, 0.5));
        assert_eq!(stick.direction, Some(NavDirection::UpRight));
        assert!(!stick.update(LeftStickY, 0.3));
        assert!(stick.update(LeftStickY, 0.2));
        assert_eq!(stick.direction, Some(NavDirection::Right));
        assert!(stick.update(LeftStickY, -0.6));
        assert_eq!(stick.direction, Some(NavDirection::DownRight));
        assert!(stick.update(LeftStickX, -0.8));
        assert_eq!(stick.direction, Some(NavDirection::DownLeft));
    }
}
