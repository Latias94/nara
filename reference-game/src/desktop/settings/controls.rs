use std::{error::Error, fmt};

use nara::input::{
    ActionBinding, ActionContext, ActionId, ActionIdError, ActionMap, ActionMapError,
    ActionTransform, AxisDeadZone, AxisDirection, GamepadAxis, GamepadButton, InputBinding,
    InputDeviceKind, KeyCode, RebindPolicy,
};

use super::Settings;

const MOVE_X: &str = "move.x";
const MOVE_Y: &str = "move.y";
pub(super) const CONTROL_COUNT: usize = ControlAction::ALL.len();
const ARROW_BINDINGS: [(ControlAction, KeyCode); 4] = [
    (ControlAction::Up, KeyCode::ArrowUp),
    (ControlAction::Down, KeyCode::ArrowDown),
    (ControlAction::Left, KeyCode::ArrowLeft),
    (ControlAction::Right, KeyCode::ArrowRight),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlAction {
    Up,
    Down,
    Left,
    Right,
    Restart,
    Pause,
}

impl ControlAction {
    /// Binding rows in their display and save-file order.
    pub const ALL: [Self; 6] = [
        Self::Up,
        Self::Down,
        Self::Left,
        Self::Right,
        Self::Restart,
        Self::Pause,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    fn action_binding(self, input: InputBinding) -> Result<ActionBinding, ActionIdError> {
        use ActionTransform::{AxisButton, Button};
        use AxisDirection::{Negative, Positive};

        let (name, transform) = match self {
            Self::Up => (
                MOVE_Y,
                AxisButton {
                    direction: Positive,
                },
            ),
            Self::Down => (
                MOVE_Y,
                AxisButton {
                    direction: Negative,
                },
            ),
            Self::Left => (
                MOVE_X,
                AxisButton {
                    direction: Negative,
                },
            ),
            Self::Right => (
                MOVE_X,
                AxisButton {
                    direction: Positive,
                },
            ),
            Self::Restart => ("restart", Button),
            Self::Pause => ("pause", Button),
        };
        Ok(ActionBinding {
            action: ActionId::new(name)?,
            input,
            context: ActionContext::gameplay(),
            transform,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindDevice {
    Keyboard,
    Gamepad,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindingSlot {
    pub action: ControlAction,
    pub device: BindDevice,
}

impl BindingSlot {
    const fn index(self) -> usize {
        self.device as usize * CONTROL_COUNT + self.action.index()
    }
}

#[derive(Debug)]
pub(in crate::desktop) enum BindingError {
    WrongDevice,
    UnknownGamepadButton(u16),
    ReservedEscape,
    ReservedEast,
    ReservedForUi,
    ActionId(ActionIdError),
    Map(ActionMapError),
}

impl fmt::Display for BindingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongDevice => formatter.write_str("Use a key or button on the selected device."),
            Self::UnknownGamepadButton(code) => write!(formatter, "Unknown gamepad button {code}."),
            Self::ReservedEscape => formatter.write_str("Escape can only be assigned to Pause."),
            Self::ReservedEast => {
                formatter.write_str("Gamepad East is reserved for cancelling capture.")
            }
            Self::ReservedForUi => {
                formatter.write_str("Choose a Pause binding outside the menu controls.")
            }
            Self::ActionId(error) => fmt::Display::fmt(error, formatter),
            Self::Map(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl Error for BindingError {}

impl From<ActionIdError> for BindingError {
    fn from(error: ActionIdError) -> Self {
        Self::ActionId(error)
    }
}

impl From<ActionMapError> for BindingError {
    fn from(error: ActionMapError) -> Self {
        Self::Map(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Bindings {
    pub(super) keyboard: [KeyCode; CONTROL_COUNT],
    pub(super) gamepad: [GamepadButton; CONTROL_COUNT],
}

impl Bindings {
    pub(super) const DEFAULT: Self = Self {
        keyboard: [
            KeyCode::KeyW,
            KeyCode::KeyS,
            KeyCode::KeyA,
            KeyCode::KeyD,
            KeyCode::KeyR,
            KeyCode::Escape,
        ],
        gamepad: [
            GamepadButton::DPadUp,
            GamepadButton::DPadDown,
            GamepadButton::DPadLeft,
            GamepadButton::DPadRight,
            GamepadButton::West,
            GamepadButton::Start,
        ],
    };

    fn binding(&self, slot: BindingSlot) -> InputBinding {
        match slot.device {
            BindDevice::Keyboard => InputBinding::Key(self.keyboard[slot.action.index()]),
            BindDevice::Gamepad => {
                InputBinding::GamepadButton(self.gamepad[slot.action.index()].code())
            }
        }
    }

    fn set(&mut self, slot: BindingSlot, input: InputBinding) -> Result<(), BindingError> {
        let index = slot.action.index();
        let is_pause = slot.action == ControlAction::Pause;
        match (slot.device, input) {
            (BindDevice::Keyboard, InputBinding::Key(key)) => {
                if key == KeyCode::Escape && !is_pause {
                    return Err(BindingError::ReservedEscape);
                }
                if is_pause && is_focus_action_key(key) {
                    return Err(BindingError::ReservedForUi);
                }
                self.keyboard[index] = key;
            }
            (BindDevice::Gamepad, InputBinding::GamepadButton(code)) => {
                let button = GamepadButton::from_code(code)
                    .ok_or(BindingError::UnknownGamepadButton(code))?;
                if button == GamepadButton::East {
                    return Err(BindingError::ReservedEast);
                }
                if is_pause && is_focus_action_button(button) {
                    return Err(BindingError::ReservedForUi);
                }
                self.gamepad[index] = button;
            }
            _ => return Err(BindingError::WrongDevice),
        }
        Ok(())
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(super) fn recover_keyboard(
        mut keys: [KeyCode; CONTROL_COUNT],
    ) -> Option<[KeyCode; CONTROL_COUNT]> {
        if !distinct(&keys) {
            return None;
        }
        let pause = ControlAction::Pause.index();
        if let Some(escape) = keys.iter().position(|&key| key == KeyCode::Escape) {
            keys.swap(pause, escape);
        } else if is_focus_action_key(keys[pause]) {
            keys[pause] = KeyCode::Escape;
        }
        Some(keys)
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(super) fn recover_gamepad(
        mut buttons: [GamepadButton; CONTROL_COUNT],
    ) -> Option<[GamepadButton; CONTROL_COUNT]> {
        if !distinct(&buttons) || buttons.contains(&GamepadButton::East) {
            return None;
        }
        let pause = ControlAction::Pause.index();
        if is_focus_action_button(buttons[pause]) {
            if let Some(start) = buttons
                .iter()
                .position(|&button| button == GamepadButton::Start)
            {
                buttons.swap(pause, start);
            } else {
                buttons[pause] = GamepadButton::Start;
            }
        }
        Some(buttons)
    }

    fn primary_bindings(&self) -> Result<Vec<ActionBinding>, ActionIdError> {
        [BindDevice::Keyboard, BindDevice::Gamepad]
            .into_iter()
            .flat_map(|device| {
                ControlAction::ALL
                    .into_iter()
                    .map(move |action| BindingSlot { action, device })
            })
            .map(|slot| slot.action.action_binding(self.binding(slot)))
            .collect()
    }

    fn action_map(&self) -> Result<ActionMap, BindingError> {
        let mut bindings = self.primary_bindings()?;
        for (action, key) in ARROW_BINDINGS
            .into_iter()
            .chain([(ControlAction::Restart, KeyCode::Enter)])
        {
            if !self.keyboard.contains(&key) {
                bindings.push(action.action_binding(InputBinding::Key(key))?);
            }
        }
        for (name, axis) in [
            (MOVE_X, GamepadAxis::LeftStickX),
            (MOVE_Y, GamepadAxis::LeftStickY),
        ] {
            bindings.push(ActionBinding::gamepad_axis(
                ActionId::new(name)?,
                axis.code(),
                AxisDeadZone::NONE,
                false,
            ));
        }
        Ok(ActionMap::from_bindings(bindings)?)
    }
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn distinct<T: Eq>(values: &[T]) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(index, value)| !values[..index].contains(value))
}

fn is_focus_action_key(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::Tab
            | KeyCode::ArrowLeft
            | KeyCode::ArrowRight
            | KeyCode::ArrowUp
            | KeyCode::ArrowDown
            | KeyCode::Enter
            | KeyCode::NumpadEnter
            | KeyCode::Space
    )
}

fn is_focus_action_button(button: GamepadButton) -> bool {
    matches!(
        button,
        GamepadButton::DPadLeft
            | GamepadButton::DPadRight
            | GamepadButton::DPadUp
            | GamepadButton::DPadDown
            | GamepadButton::South
    )
}

impl Settings {
    pub(in crate::desktop) fn binding(&self, slot: BindingSlot) -> InputBinding {
        self.bindings.binding(slot)
    }

    pub(in crate::desktop) fn binding_label(&self, slot: BindingSlot) -> String {
        match slot.device {
            BindDevice::Keyboard => key_label(self.bindings.keyboard[slot.action.index()]).into(),
            BindDevice::Gamepad => button_label(self.bindings.gamepad[slot.action.index()]).into(),
        }
    }

    #[cfg(test)]
    pub(in crate::desktop) fn pause_bindings(&self) -> [InputBinding; 2] {
        [BindDevice::Keyboard, BindDevice::Gamepad].map(|device| {
            self.binding(BindingSlot {
                action: ControlAction::Pause,
                device,
            })
        })
    }

    pub(in crate::desktop) fn rebind(
        &mut self,
        slot: BindingSlot,
        input: InputBinding,
    ) -> Result<(), BindingError> {
        if self.binding(slot) == input {
            return Ok(());
        }
        let mut candidate = self.bindings;
        candidate.set(slot, input)?;

        // Fallbacks are regenerated after the primary slots have exchanged inputs.
        let mut primary = ActionMap::from_bindings(self.bindings.primary_bindings()?)?;
        let index = slot.index();
        let expected = primary.bindings()[index].clone();
        primary.rebind(index, &expected, input, RebindPolicy::Swap)?;
        for action in ControlAction::ALL {
            let affected = BindingSlot { action, ..slot };
            candidate.set(affected, primary.bindings()[affected.index()].input)?;
        }

        candidate.action_map()?;
        self.bindings = candidate;
        Ok(())
    }

    pub(in crate::desktop) fn reset_bindings(&mut self) {
        self.bindings = Bindings::DEFAULT;
    }

    pub(in crate::desktop) fn prompt(&self, active: InputDeviceKind) -> String {
        use ControlAction::{Down, Left, Pause, Restart, Right, Up};

        let device = match active {
            InputDeviceKind::KeyboardMouse => BindDevice::Keyboard,
            InputDeviceKind::Gamepad(_) => BindDevice::Gamepad,
        };
        let label = |action| self.binding_label(BindingSlot { action, device });
        let movement = match device {
            BindDevice::Keyboard => {
                let keys = [Up, Left, Down, Right].map(&label).join("/");
                let keyboard = &self.bindings.keyboard;
                let has_all_arrows = ARROW_BINDINGS.iter().all(|&(action, key)| {
                    keyboard[action.index()] == key || !keyboard.contains(&key)
                });
                let has_arrow_fallback = ARROW_BINDINGS
                    .iter()
                    .any(|&(_, key)| !keyboard.contains(&key));
                if has_all_arrows && has_arrow_fallback {
                    format!("{keys} / Arrows")
                } else {
                    keys
                }
            }
            BindDevice::Gamepad => {
                let pad = &self.bindings.gamepad;
                let dpad = if pad[..Restart.index()] == Bindings::DEFAULT.gamepad[..Restart.index()]
                {
                    "D-Pad".into()
                } else {
                    [Up, Left, Down, Right].map(&label).join("/")
                };
                format!("Left Stick / {dpad}")
            }
        };
        let mut retry = label(Restart);
        if device == BindDevice::Keyboard && !self.bindings.keyboard.contains(&KeyCode::Enter) {
            retry.push_str(" / Enter");
        }
        format!(
            "{movement}  Fly     {}  Pause     {retry}  Retry",
            label(Pause)
        )
    }

    pub(in crate::desktop) fn action_map(&self) -> Result<ActionMap, BindingError> {
        self.bindings.action_map()
    }
}

fn key_label(key: KeyCode) -> &'static str {
    match key {
        KeyCode::Escape => "Esc",
        KeyCode::ArrowUp => "Up Arrow",
        KeyCode::ArrowDown => "Down Arrow",
        KeyCode::ArrowLeft => "Left Arrow",
        KeyCode::ArrowRight => "Right Arrow",
        _ => {
            let name = key.wire_name();
            name.strip_prefix("Key")
                .or_else(|| name.strip_prefix("Digit"))
                .unwrap_or(name)
        }
    }
}

fn button_label(button: GamepadButton) -> &'static str {
    use GamepadButton::*;

    match button {
        South => "South",
        East => "East",
        West => "West",
        North => "North",
        LeftShoulder => "Left Shoulder",
        RightShoulder => "Right Shoulder",
        LeftTrigger => "Left Trigger",
        RightTrigger => "Right Trigger",
        Select => "Select",
        Start => "Start",
        Mode => "Mode",
        LeftThumb => "Left Stick Press",
        RightThumb => "Right Stick Press",
        DPadUp => "D-Pad Up",
        DPadDown => "D-Pad Down",
        DPadLeft => "D-Pad Left",
        DPadRight => "D-Pad Right",
        C => "C",
        Z => "Z",
    }
}
