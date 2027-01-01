use std::{collections::BTreeMap, time::Duration};

use fret_core::{
    ActiveInputDevice, InputEvent, InputResponse, NavDirection, SeatId,
    input::{CursorIcon as FretCursor, KeyStroke, Modifiers},
};
use nara_core::Vec2;
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    GamepadButton, GamepadInputKind, InputEdge, InputEdgeKind, InputSeatId, KeyCode,
    NavigationSample,
};
use nara_window::WindowId;

use super::{
    RouteState, UiNavigationRepeatSettings,
    convert::{fret_key, navigation_event},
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
    revision: nara_input::BindingRevision,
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
    event: InputEvent,
}

#[derive(Default)]
struct Stick {
    axes: Vec2,
    direction: Option<NavDirection>,
}

impl Stick {
    fn update_vector(&mut self, vector: Vec2) -> bool {
        self.axes = if vector.is_finite() {
            vector
        } else {
            Vec2::ZERO
        };
        const ENGAGE: f32 = 0.55;
        const RELEASE: f32 = 0.40;
        const OCTANT_RATIO: f32 = 0.414_213_57; // tan(22.5°)
        const SWITCH_MARGIN: f32 = 0.10;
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

pub(crate) struct NavigationInput<'a> {
    pub edge: &'a InputEdge,
    pub consumed: bool,
    pub sample: Option<NavigationSample>,
    pub editing: bool,
    pub now: Duration,
    pub settings: UiNavigationRepeatSettings,
}
impl NavigationRoute {
    pub(crate) fn new(window: WindowId, seat: InputSeatId) -> Self {
        let mut route = Self::default();
        route.translation.reset(seat, true);
        route.translation.begin_batch((window, None));
        route
    }

    pub(crate) fn sync_revision(&mut self, revision: nara_input::BindingRevision) {
        if self.revision != revision {
            self.held.clear();
            self.sticks.clear();
            self.revision = revision;
        }
    }
    pub(crate) fn begin_batch(&mut self, revision: nara_input::BindingRevision) {
        self.sync_revision(revision);
        self.translation.last_key_accepts_text = None;
    }

    pub(crate) fn modifiers(&self) -> Modifiers {
        self.translation.modifiers.current()
    }

    pub(crate) fn route_edge(
        &mut self,
        input: NavigationInput<'_>,
        mut dispatch: impl FnMut(InputEvent, Option<u64>) -> (InputResponse, Option<UiId>),
    ) -> bool {
        let NavigationInput {
            edge,
            consumed,
            sample,
            editing,
            now,
            settings,
        } = input;
        let mut pad = None;
        let mut transition = None;
        match edge.kind {
            InputEdgeKind::Gamepad { gamepad, kind } => {
                pad = Some(gamepad);
                match kind {
                    GamepadInputKind::Disconnected => {
                        self.sticks.remove(&gamepad);
                        self.held.retain(|control, _| control.gamepad() != pad);
                        return false;
                    }
                    GamepadInputKind::Axis { .. } => {
                        self.translation.last_key_accepts_text = None;
                        let control = RepeatControl::Stick(gamepad);
                        if consumed {
                            self.held.remove(&control);
                            self.sticks.remove(&gamepad);
                            return false;
                        }
                        let Some(NavigationSample::Vector(vector)) = sample else {
                            return false;
                        };
                        let stick = self.sticks.entry(gamepad).or_default();
                        let changed = stick.update_vector(vector);
                        if !changed {
                            return self.held.contains_key(&control);
                        }
                        self.held.remove(&control);
                        let Some(direction) = stick.direction else {
                            return false;
                        };
                        let event = InputEvent::Navigate {
                            direction,
                            device: ActiveInputDevice::Gamepad,
                            seat: SeatId(edge.seat.get()),
                        };
                        let (response, owner) = dispatch(event.clone(), pad);
                        self.start_repeat(control, owner, event, now, settings);
                        return response.consumed;
                    }
                    GamepadInputKind::Button { button, phase } => {
                        transition = Some((RepeatControl::Button(gamepad, button), phase))
                    }
                    _ => return false,
                }
            }
            InputEdgeKind::Key { key, phase } => {
                transition = Some((RepeatControl::Key(key), phase))
            }
            _ => {}
        }
        if let Some((control, phase)) = transition {
            if phase == Released || consumed {
                self.held.remove(&control);
            } else if self.held.contains_key(&control) {
                return true;
            }
        }
        if !consumed
            && (!editing || pad.is_some())
            && let Some(NavigationSample::Button(action)) = sample
        {
            let event = navigation_event(
                action,
                SeatId(edge.seat.get()),
                if pad.is_some() {
                    ActiveInputDevice::Gamepad
                } else {
                    ActiveInputDevice::Keyboard
                },
            );
            let (response, owner) = dispatch(event.clone(), pad);
            self.translation.last_key_accepts_text = match edge.kind {
                InputEdgeKind::Key { key, .. } => Some((key, response.accepts_text)),
                _ => None,
            };
            if matches!(event, InputEvent::Navigate { .. })
                && let Some((control, Pressed)) = transition
            {
                self.start_repeat(control, owner, event, now, settings);
            }
            return response.consumed;
        }
        if pad.is_some() {
            self.translation.last_key_accepts_text = None;
            return false;
        }
        let modifiers = self.modifiers();
        // An unbound navigation key must not re-enter through Fret's default key map.
        let unmapped = !editing
            && !modifiers.ctrl
            && !modifiers.alt
            && !modifiers.meta
            && matches!(
                edge.kind,
                InputEdgeKind::Key {
                    key: KeyCode::Tab
                        | KeyCode::Enter
                        | KeyCode::NumpadEnter
                        | KeyCode::Space
                        | KeyCode::Escape
                        | KeyCode::ArrowUp
                        | KeyCode::ArrowDown
                        | KeyCode::ArrowLeft
                        | KeyCode::ArrowRight,
                    ..
                }
            );
        let mut repeated = None;
        let claimed =
            self.translation
                .route_edge(edge, consumed || unmapped, None, |event, gamepad| {
                    let (response, target) = dispatch(event.clone(), gamepad);
                    if let Some((RepeatControl::Key(key), Pressed)) = transition
                        && repeatable_key(key)
                    {
                        repeated = Some((key, target, event));
                    }
                    (response, FretCursor::Default)
                });
        if let Some((key, target, event)) = repeated {
            self.start_repeat(RepeatControl::Key(key), target, event, now, settings);
        }
        claimed
    }

    pub(crate) fn repeat(
        &mut self,
        now: Duration,
        settings: UiNavigationRepeatSettings,
        mut dispatch: impl FnMut(UiId, bool, Option<(InputEvent, Option<u64>)>) -> bool,
    ) {
        let modifiers = self.translation.modifiers.current();

        self.held.retain(|control, held| {
            let is_gamepad = control.gamepad().is_some();
            let event = (!settings.repeat_interval.is_zero() && now >= held.due)
                .then(|| match *control {
                    RepeatControl::Key(key) if matches!(held.event, InputEvent::KeyDown { .. }) => {
                        fret_key(key).map(|key| InputEvent::KeyDown {
                            stroke: KeyStroke::logical(key, modifiers),
                            repeat: true,
                        })
                    }
                    _ => Some(held.event.clone()),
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
            dispatch(held.owner, is_gamepad, event)
        });
    }

    fn start_repeat(
        &mut self,
        control: RepeatControl,
        owner: Option<UiId>,
        event: InputEvent,
        now: Duration,
        settings: UiNavigationRepeatSettings,
    ) {
        if let Some(owner) = owner {
            self.held.insert(
                control,
                HeldControl {
                    owner,
                    event,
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
#[path = "../../tests/unit/navigation.rs"]
mod tests;
