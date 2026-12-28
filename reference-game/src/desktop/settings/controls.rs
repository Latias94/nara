use std::{error::Error, fmt};

use super::Settings;
use nara::input::*;
#[cfg(feature = "desktop")]
use nara::ui::PromptCatalog;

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
    pub(in crate::desktop) fn all() -> impl Iterator<Item = Self> {
        [BindDevice::Keyboard, BindDevice::Gamepad]
            .into_iter()
            .flat_map(|device| ControlAction::ALL.map(|action| Self { action, device }))
    }
    pub(in crate::desktop) fn key(self) -> String {
        let action = match self.action {
            ControlAction::Up => "up",
            ControlAction::Down => "down",
            ControlAction::Left => "left",
            ControlAction::Right => "right",
            ControlAction::Restart => "restart",
            ControlAction::Pause => "pause",
        };
        let device = match self.device {
            BindDevice::Keyboard => "keyboard",
            BindDevice::Gamepad => "gamepad",
        };
        format!("{action}.{device}")
    }
    pub(super) fn id(self) -> BindingId {
        BindingId::new(format!("pilot.{}", self.key())).expect("static pilot binding ID")
    }
    pub(super) fn default_input(self) -> InputBinding {
        match self.device {
            BindDevice::Keyboard => InputBinding::Key(KEYS[self.action.index()]),
            BindDevice::Gamepad => InputBinding::GamepadButton(BUTTONS[self.action.index()].code()),
        }
    }
    pub(super) fn validate(self, input: InputBinding) -> Result<(), BindingError> {
        match (self.device, input) {
            (BindDevice::Keyboard, InputBinding::Key(KeyCode::Escape)) => {
                return if self.action == ControlAction::Pause {
                    Ok(())
                } else {
                    Err(BindingError::ReservedEscape)
                };
            }
            (BindDevice::Keyboard, InputBinding::Key(_)) => (),
            (BindDevice::Gamepad, InputBinding::GamepadButton(code)) => {
                GamepadButton::from_code(code).ok_or(BindingError::UnknownGamepadButton(code))?;
            }
            _ => return Err(BindingError::WrongDevice),
        }
        if self.action == ControlAction::Pause && menu_control(input) {
            return Err(BindingError::ReservedForUi);
        }
        Ok(())
    }
}

pub(super) fn menu_control(input: InputBinding) -> bool {
    ActionMaps::default()
        .evaluator()
        .navigation_button(InputSeatId::PRIMARY, input)
        .is_some()
}

#[derive(Debug)]
pub(in crate::desktop) enum BindingError {
    WrongDevice,
    UnknownGamepadButton(u16),
    ReservedEscape,
    ReservedCancel,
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
            Self::ReservedCancel => {
                formatter.write_str("This control is reserved for cancelling capture.")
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

pub(super) const KEYS: [KeyCode; CONTROL_COUNT] = [
    KeyCode::KeyW,
    KeyCode::KeyS,
    KeyCode::KeyA,
    KeyCode::KeyD,
    KeyCode::KeyR,
    KeyCode::Escape,
];
pub(super) const BUTTONS: [GamepadButton; CONTROL_COUNT] = [
    GamepadButton::DPadUp,
    GamepadButton::DPadDown,
    GamepadButton::DPadLeft,
    GamepadButton::DPadRight,
    GamepadButton::West,
    GamepadButton::Start,
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Bindings {
    pub(super) keyboard: RebindOverrides,
    pub(super) gamepad: RebindOverrides,
}

impl Bindings {
    fn get(&self, slot: BindingSlot) -> InputBinding {
        let overrides = match slot.device {
            BindDevice::Keyboard => &self.keyboard,
            BindDevice::Gamepad => &self.gamepad,
        };
        match overrides.get(&slot.id()) {
            Some(BindingOverride::Input(input)) => input,
            _ => slot.default_input(),
        }
    }
    pub(super) fn from_model(model: &InputSettingsModel) -> Result<Self, BindingError> {
        let mut result = Self::default();
        for slot in BindingSlot::all() {
            let id = slot.id();
            let input = model
                .binding_by_id(&id)
                .and_then(|row| row.input)
                .ok_or(BindingError::WrongDevice)?;
            slot.validate(input)?;
            if input != slot.default_input() {
                let device = match slot.device {
                    BindDevice::Keyboard => &mut result.keyboard,
                    BindDevice::Gamepad => &mut result.gamepad,
                };
                device.insert(id, BindingOverride::Input(input))?;
            }
        }
        Ok(result)
    }
    pub(super) fn defaults() -> Result<ActionMapBuilder, ActionMapError> {
        let mut builder = ActionMapBuilder::gameplay();
        for slot in BindingSlot::all() {
            builder.bind_with_id(slot.id(), slot.action.action_binding(slot.default_input())?)?;
        }
        Ok(builder)
    }
}

pub(in crate::desktop) fn menu_context() -> ActionContext {
    ActionContext::new("ui.menu").expect("static menu context")
}

impl Settings {
    pub(in crate::desktop) fn binding(&self, slot: BindingSlot) -> InputBinding {
        self.bindings.get(slot)
    }
    fn uses_key(&self, key: KeyCode) -> bool {
        ControlAction::ALL.into_iter().any(|action| {
            self.binding(BindingSlot {
                action,
                device: BindDevice::Keyboard,
            }) == InputBinding::Key(key)
        })
    }
    pub(in crate::desktop) fn pause_bindings(&self) -> [InputBinding; 2] {
        [BindDevice::Keyboard, BindDevice::Gamepad].map(|device| {
            self.binding(BindingSlot {
                action: ControlAction::Pause,
                device,
            })
        })
    }
    // Edit just the named primary controls. Derived fallbacks must never take part in swaps.
    fn definition(&self, live: bool) -> Result<ActionMapDefinition, ActionMapError> {
        let mut builder = Bindings::defaults()?;
        builder.default_navigation()?;
        if live {
            for (action, key) in ARROW_BINDINGS
                .into_iter()
                .chain([(ControlAction::Restart, KeyCode::Enter)])
            {
                if !self.uses_key(key) {
                    builder.bind(action.action_binding(InputBinding::Key(key))?)?;
                }
            }
            for (name, axis) in [
                (MOVE_X, GamepadAxis::LeftStickX),
                (MOVE_Y, GamepadAxis::LeftStickY),
            ] {
                builder.bind(ActionBinding::gamepad_axis(
                    ActionId::new(name)?,
                    axis,
                    AxisDeadZone::NONE,
                    false,
                ))?;
            }
            builder.declare_context_with_pause(menu_context(), false, PausePolicy::Continue)?;
            for input in self.pause_bindings() {
                builder.bind(ActionBinding {
                    action: ActionId::new("ui.pause_toggle")?,
                    input,
                    transform: ActionTransform::Button,
                    context: menu_context(),
                })?;
            }
        }
        let defaults = builder.compile()?;
        let mut navigation = ActionMaps::default();
        navigation.set_confirm_convention(InputSeatId::PRIMARY, self.confirm_convention)?;
        let mut changes = navigation
            .navigation_map(InputSeatId::PRIMARY)
            .definition()
            .rebind_overrides()?;
        for slot in BindingSlot::all() {
            let input = self.binding(slot);
            if input != slot.default_input() {
                changes.insert(slot.id(), BindingOverride::Input(input))?;
            }
        }
        defaults.compile_overrides(&changes, defaults.limits())
    }
    pub(super) fn model(&self) -> Result<InputSettingsModel, ActionMapError> {
        Ok(InputSettingsModel::new(
            InputSeatId::PRIMARY,
            self.definition(true)?,
        ))
    }
    pub(in crate::desktop) fn rebind(
        &mut self,
        slot: BindingSlot,
        input: InputBinding,
    ) -> Result<(), BindingError> {
        if self.binding(slot) == input {
            return Ok(());
        }
        slot.validate(input)?;
        let mut model = InputSettingsModel::new(InputSeatId::PRIMARY, self.definition(false)?);
        model.conflict_policy = RebindConflictPolicy::Swap;
        model.begin_rebind_by_id(&slot.id())?;
        if model.feed_input(input) != RebindResult::Applied {
            return Err(BindingError::ReservedCancel);
        }
        self.bindings = Bindings::from_model(&model)?;
        Ok(())
    }
    pub(in crate::desktop) fn reset_bindings(&mut self) {
        self.bindings = Bindings::default();
    }
    pub(in crate::desktop) fn action_map(&self) -> Result<ActionMap, ActionMapError> {
        let mut map = ActionMap::default();
        map.replace_bindings(self.definition(true)?.into_bindings());
        Ok(map)
    }
}

#[derive(Default, nara::ecs::Resource)]
pub(in crate::desktop) struct PromptDevices(pub Vec<PromptDevice>);

pub(in crate::desktop) struct Prompts<'a> {
    resolver: PromptResolver<'a>,
    pub family: PromptFamily,
}
impl<'a> Prompts<'a> {
    #[cfg(feature = "desktop")]
    pub(in crate::desktop) fn new(
        maps: &'a ActionMaps,
        active: &'a ActiveInputDevice,
        gamepads: Option<&GamepadDevices>,
        extra: Option<&PromptDevices>,
    ) -> Self {
        let mut resolver = PromptResolver::new(maps, active);
        if let Some(pads) = gamepads {
            resolver = resolver.with_gamepads(pads);
        }
        if let Some(extra) = extra {
            resolver = resolver.with_devices(extra.0.iter().copied());
        }
        let family = resolver.family(InputSeatId::PRIMARY);
        Self { resolver, family }
    }
    #[cfg(feature = "desktop")]
    pub(in crate::desktop) fn from_world(world: &'a nara::ecs::World) -> Option<Self> {
        Some(Self::new(
            world.get_resource()?,
            world.get_resource()?,
            world.get_resource(),
            world.get_resource(),
        ))
    }
    fn label(&self, mut query: BindingQuery<'_>, family: PromptFamily) -> String {
        query.include_inactive_contexts = true;
        let prompt = self.resolver.resolve(query, Some(family));
        if let [PromptPart::Key(key)] = prompt.parts.as_slice() {
            return InputBinding::Key(*key).label();
        }
        #[cfg(not(feature = "desktop"))]
        if let [PromptPart::GamepadButton { family, button }] = prompt.parts.as_slice() {
            family.button_label(*button).unwrap_or("?").to_string()
        } else {
            "?".into()
        }
        #[cfg(feature = "desktop")]
        PromptCatalog::default()
            .assemble(&prompt, "", "")
            .map_or_else(|| "?".into(), |rich| rich.accessible_text().to_owned())
    }
    pub(in crate::desktop) fn binding_label(&self, slot: BindingSlot) -> String {
        let id = slot.id();
        let binding = slot
            .action
            .action_binding(slot.default_input())
            .expect("static action");
        let mut query = BindingQuery::new(
            InputSeatId::PRIMARY,
            &binding.context,
            binding.action.as_str(),
        );
        query.slot = Some(&id);
        self.label(
            query,
            match (slot.device, self.family) {
                (BindDevice::Keyboard, _) => PromptFamily::KeyboardMouse,
                (_, PromptFamily::KeyboardMouse) => PromptFamily::GenericGamepad,
                (_, family) => family,
            },
        )
    }
    pub(in crate::desktop) fn navigation(&self, name: &str) -> String {
        self.label(
            BindingQuery::new(InputSeatId::PRIMARY, &ActionContext::navigation(), name),
            self.family,
        )
    }
    pub(in crate::desktop) fn preview(&self) -> String {
        let device = if self.family == PromptFamily::KeyboardMouse {
            BindDevice::Keyboard
        } else {
            BindDevice::Gamepad
        };
        let restart = self.binding_label(BindingSlot {
            action: ControlAction::Restart,
            device,
        });
        format!(
            "{}  Confirm       {}  Cancel       {restart}  Restart",
            self.navigation("ui.confirm"),
            self.navigation("ui.cancel")
        )
    }
    pub(in crate::desktop) fn hud(&self, settings: &Settings) -> String {
        use ControlAction::*;
        let device = if self.family == PromptFamily::KeyboardMouse {
            BindDevice::Keyboard
        } else {
            BindDevice::Gamepad
        };
        let label = |action| self.binding_label(BindingSlot { action, device });
        let directions = || [Up, Left, Down, Right].map(label).join("/");
        let movement = match device {
            BindDevice::Keyboard => {
                let all = ARROW_BINDINGS.iter().all(|&(action, key)| {
                    !settings.uses_key(key)
                        || settings.binding(BindingSlot { action, device })
                            == InputBinding::Key(key)
                });
                if all
                    && ARROW_BINDINGS
                        .iter()
                        .any(|&(_, key)| !settings.uses_key(key))
                {
                    format!("{} / Arrows", directions())
                } else {
                    directions()
                }
            }
            BindDevice::Gamepad => {
                let dpad = if [Up, Left, Down, Right].into_iter().all(|action| {
                    let slot = BindingSlot { action, device };
                    settings.binding(slot) == slot.default_input()
                }) {
                    "D-Pad".to_owned()
                } else {
                    directions()
                };
                format!("Left Stick / {dpad}")
            }
        };
        let mut retry = label(Restart);
        if device == BindDevice::Keyboard && !settings.uses_key(KeyCode::Enter) {
            retry.push_str(" / Enter");
        }
        format!(
            "{movement}  Fly     {}  Pause     {retry}  Retry",
            label(Pause)
        )
    }
}

#[cfg(test)]
impl Settings {
    pub(in crate::desktop) fn prompt(&self, device: InputDeviceKind) -> String {
        let maps = ActionMaps::new(self.action_map().unwrap());
        let active = ActiveInputDevice::default();
        let mut prompts = Prompts {
            resolver: PromptResolver::new(&maps, &active),
            family: PromptFamily::KeyboardMouse,
        };
        if matches!(device, InputDeviceKind::Gamepad(_)) {
            prompts.family = PromptFamily::GenericGamepad;
        }
        prompts.hud(self)
    }
}
