//! One editable seat. Slots follow declaration order, including unbound entries.
use crate::{CapturePolicy, PointerCalibration};
use std::{collections::BTreeMap, fmt, sync::Arc};

use crate::{
    ActionContext, ActionId, ActionMapBindings, ActionMapDefinition, ActionMapError, ActionMaps,
    BindingId, CalibrationError, DeviceCalibrationKey, DeviceCalibrationProfile,
    DeviceCalibrations, GamepadAxis, GamepadButton, InputBinding, InputCapture, InputCaptureResult,
    InputSeatId, InputWindowId, KeyCode, RebindOverrides, RebindPolicy,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InputActionKey {
    pub seat: InputSeatId,
    pub context: ActionContext,
    pub action: ActionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindSlot {
    Primary,
    Alternate,
    /// Zero-based index among the remaining slots, e.g. digital movement directions.
    Extra(usize),
}

impl RebindSlot {
    fn index(self) -> usize {
        match self {
            Self::Primary => 0,
            Self::Alternate => 1,
            Self::Extra(index) => index.saturating_add(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputBindingRow {
    pub id: Option<BindingId>,
    pub input: Option<InputBinding>,
    pub label: String,
    pub overridden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputActionRow {
    pub key: InputActionKey,
    pub slots: Vec<InputBindingRow>,
}

impl InputActionRow {
    pub fn slot(&self, slot: RebindSlot) -> Option<&InputBindingRow> {
        self.slots.get(slot.index())
    }

    pub fn overridden(&self) -> bool {
        self.slots.iter().any(|slot| slot.overridden)
    }
}

impl InputBinding {
    /// Device-neutral physical labels. Games can substitute controller-specific glyphs.
    pub fn label(self) -> String {
        match self {
            Self::Key(key) => match key {
                KeyCode::ArrowUp => "↑",
                KeyCode::ArrowDown => "↓",
                KeyCode::ArrowLeft => "←",
                KeyCode::ArrowRight => "→",
                KeyCode::Escape => "Esc",
                _ => {
                    let name = key.wire_name();
                    name.strip_prefix("Key")
                        .or_else(|| name.strip_prefix("Digit"))
                        .unwrap_or(name)
                }
            }
            .into(),
            Self::Mouse(button) => format!("Mouse {button:?}"),
            Self::MouseMotionAxis(axis) => format!("Mouse {axis:?}"),
            Self::MouseWheelAxis(axis) => format!("Wheel {axis:?}"),
            Self::GamepadButton(code) => GamepadButton::from_code(code).map_or_else(
                || format!("Button {code}"),
                |button| format!("Pad {button:?}"),
            ),
            Self::GamepadAxis(code) => GamepadAxis::from_code(code)
                .map_or_else(|| format!("Axis {code}"), |axis| format!("Pad {axis:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RebindConflictPolicy {
    Replace,
    Swap,
    AllowDuplicate,
    Reject,
    #[default]
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    Replace,
    Swap,
    AllowDuplicate,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictInfo {
    pub input: InputBinding,
    /// Every affected action and its slot within that row.
    pub conflicts: Vec<(InputActionKey, RebindSlot)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RebindResult {
    Applied,
    Conflict(ConflictInfo),
    Cancelled,
    Rejected,
}

#[derive(Debug, Clone)]
pub struct RebindSession {
    pub action: InputActionKey,
    pub slot: RebindSlot,
    /// Present while waiting for the player's decision.
    pub conflict: Option<ConflictInfo>,
    index: usize,
    button: bool,
    pub policy: CapturePolicy,
}

impl RebindSession {
    /// Route this seat's next physical input through the normal suppression pipeline.
    pub fn listen(&self, capture: &mut InputCapture, window: InputWindowId) {
        capture.begin_with_policy(window, self.action.seat, self.button, self.policy.clone());
    }
}

impl From<InputBinding> for InputCaptureResult {
    fn from(input: InputBinding) -> Self {
        Self::Captured(input)
    }
}

/// The bindings retain the existing sparse wire representation and stable-ID validation.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct InputSettingsOverrides {
    pub seat: InputSeatId,
    pub bindings: RebindOverrides,
    pub calibration: Option<DeviceCalibrationProfile>,
    /// Older settings with a seat profile configured both devices.
    #[cfg_attr(feature = "serde", serde(default))]
    pub calibration_scope: CalibrationScope,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CalibrationScope {
    #[default]
    Both,
    Pointer,
    Gamepad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSettingsError {
    StaleSeat(InputSeatId),
    Calibration(CalibrationError),
}

impl fmt::Display for InputSettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleSeat(seat) => write!(f, "input map for seat {seat:?} has changed"),
            Self::Calibration(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for InputSettingsError {}

#[derive(Debug)]
pub struct InputSettingsModel {
    seat: InputSeatId,
    bindings: ActionMapBindings,
    baseline: Option<Arc<()>>,
    capture_policy: CapturePolicy,
    gamepad: Option<DeviceCalibrationProfile>,
    pointer: Option<PointerCalibration>,
    defaults: DeviceCalibrationProfile,
    session: Option<RebindSession>,
    pub conflict_policy: RebindConflictPolicy,
}

impl InputSettingsModel {
    pub fn new(seat: InputSeatId, definition: ActionMapDefinition) -> Self {
        Self {
            seat,
            bindings: definition.into_bindings(),
            baseline: None,
            capture_policy: CapturePolicy::for_seat(&ActionMaps::default(), seat),
            gamepad: None,
            pointer: None,
            defaults: DeviceCalibrationProfile::default(),
            session: None,
            conflict_policy: RebindConflictPolicy::Ask,
        }
    }

    /// Edit a live seat without changing its active mapping until apply.
    pub fn from_seat(
        seat: InputSeatId,
        maps: &ActionMaps,
        calibrations: &DeviceCalibrations,
    ) -> Option<Self> {
        let mut defaults = calibrations
            .get(DeviceCalibrationKey::DefaultGamepad)
            .copied()
            .unwrap_or_default();
        defaults.pointer = calibrations
            .get(DeviceCalibrationKey::DefaultPointer)
            .map(|profile| profile.pointer)
            .unwrap_or_default();
        let map = maps.get(seat)?;
        let shared = calibrations.get(DeviceCalibrationKey::Seat(seat));
        Some(Self {
            seat,
            bindings: map.bindings_handle(),
            baseline: Some(map.revision.clone()),
            capture_policy: CapturePolicy::for_seat(maps, seat),
            gamepad: calibrations
                .get(DeviceCalibrationKey::SeatGamepad(seat))
                .or(shared)
                .copied(),
            pointer: calibrations
                .get(DeviceCalibrationKey::SeatPointer(seat))
                .or(shared)
                .map(|profile| profile.pointer),
            defaults,
            session: None,
            conflict_policy: RebindConflictPolicy::Ask,
        })
    }

    pub fn from_overrides(
        defaults: &ActionMapDefinition,
        saved: InputSettingsOverrides,
    ) -> Result<Self, ActionMapError> {
        let definition = defaults.compile_overrides(&saved.bindings, defaults.limits())?;
        crate::navigation::validate_navigation(&definition)?;
        let mut model = Self::new(saved.seat, definition);
        let profile = saved
            .calibration
            .map(DeviceCalibrationProfile::validated)
            .transpose()
            .map_err(|error| ActionMapError::InvalidOverrides(error.to_string()))?;
        if saved.calibration_scope != CalibrationScope::Pointer {
            model.gamepad = profile;
        }
        if saved.calibration_scope != CalibrationScope::Gamepad {
            model.pointer = profile.map(|profile| profile.pointer);
        }
        Ok(model)
    }

    pub fn overrides(&self) -> Result<InputSettingsOverrides, ActionMapError> {
        Ok(InputSettingsOverrides {
            seat: self.seat,
            bindings: self.definition().rebind_overrides()?,
            calibration: self.seat_profile(),
            calibration_scope: self.scope(),
        })
    }

    pub fn definition(&self) -> &ActionMapDefinition {
        self.bindings.definition()
    }

    pub fn calibration(&self) -> DeviceCalibrationProfile {
        let mut profile = self.gamepad.unwrap_or(self.defaults);
        profile.pointer = self.pointer.unwrap_or(self.defaults.pointer);
        profile
    }

    fn seat_profile(&self) -> Option<DeviceCalibrationProfile> {
        let mut profile = self
            .gamepad
            .or_else(|| self.pointer.map(|_| DeviceCalibrationProfile::default()))?;
        profile.pointer = self.pointer.unwrap_or_default();
        Some(profile)
    }

    fn scope(&self) -> CalibrationScope {
        match (self.pointer, self.gamepad) {
            (Some(_), None) => CalibrationScope::Pointer,
            (None, Some(_)) => CalibrationScope::Gamepad,
            _ => CalibrationScope::Both,
        }
    }

    pub fn set_mouse_sensitivity(&mut self, sensitivity: f32) -> Result<(), CalibrationError> {
        let mut profile = self.calibration();
        profile.pointer.sensitivity = nara_core::Vec2::splat(sensitivity);
        self.pointer = Some(profile.validated()?.pointer);
        Ok(())
    }

    pub fn set_stick_deadzone(&mut self, deadzone: f32) -> Result<(), CalibrationError> {
        let mut profile = self.calibration();
        profile.left_stick.inner_deadzone = deadzone;
        profile.right_stick.inner_deadzone = deadzone;
        self.gamepad = Some(profile.validated()?);
        Ok(())
    }

    /// Standalone models can install into any existing seat. Live editors must still
    /// own the revision they read, including across successive successful applies.
    pub fn apply(
        &mut self,
        maps: &mut ActionMaps,
        calibrations: &mut DeviceCalibrations,
    ) -> Result<bool, InputSettingsError> {
        let map = maps.get_mut(self.seat);
        if let Some(baseline) = &self.baseline
            && !map
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(baseline, &live.revision))
        {
            self.session = None;
            return Err(InputSettingsError::StaleSeat(self.seat));
        }
        let Some(map) = map else { return Ok(false) };
        let shared = DeviceCalibrationKey::Seat(self.seat);
        let pointer = DeviceCalibrationKey::SeatPointer(self.seat);
        let gamepad = DeviceCalibrationKey::SeatGamepad(self.seat);
        let key = match self.scope() {
            CalibrationScope::Both => shared,
            CalibrationScope::Pointer => pointer,
            CalibrationScope::Gamepad => gamepad,
        };
        let profile = self.seat_profile();
        if let Some(profile) = profile {
            calibrations
                .set(key, profile)
                .map_err(InputSettingsError::Calibration)?;
        }
        for other in [shared, pointer, gamepad] {
            if other != key || profile.is_none() {
                calibrations.remove(other);
            }
        }
        if !self.bindings.shares_owner_with(&map.bindings_handle()) {
            map.replace_bindings(self.bindings.clone());
        }
        if self.baseline.is_some() {
            self.baseline = Some(map.revision.clone());
        }
        Ok(true)
    }

    pub fn apply_live(
        &mut self,
        maps: &mut ActionMaps,
        calibrations: &mut DeviceCalibrations,
        actions: &mut crate::ActionState,
    ) -> Result<bool, InputSettingsError> {
        let applied = self.apply(maps, calibrations)?;
        if applied {
            actions.invalidate_mappings(maps);
        }
        Ok(applied)
    }

    fn key(&self, index: usize) -> InputActionKey {
        let binding = &self.definition().bindings()[index];
        InputActionKey {
            seat: self.seat,
            context: binding.context.clone(),
            action: binding.action.clone(),
        }
    }

    pub fn rows(&self) -> Vec<InputActionRow> {
        let definition = self.definition();
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (index, binding) in definition.bindings().iter().enumerate() {
            let input = definition.is_binding_active(index).then_some(binding.input);
            groups
                .entry(self.key(index))
                .or_default()
                .push(InputBindingRow {
                    id: definition.binding_id(index).cloned(),
                    input,
                    label: input.map_or_else(|| "Unbound".into(), InputBinding::label),
                    overridden: definition.overridden(index),
                });
        }
        groups
            .into_iter()
            .map(|(key, slots)| InputActionRow { key, slots })
            .collect()
    }

    fn indices(&self, action: &InputActionKey) -> impl Iterator<Item = usize> {
        self.definition()
            .bindings()
            .iter()
            .enumerate()
            .filter_map(move |(index, binding)| {
                (action.seat == self.seat
                    && action.context == binding.context
                    && action.action == binding.action)
                    .then_some(index)
            })
    }

    pub fn session(&self) -> Option<&RebindSession> {
        self.session.as_ref()
    }

    pub fn binding_by_id(&self, id: &BindingId) -> Option<InputBindingRow> {
        let slot = self.definition().binding_slot(id)?;
        let input = self
            .definition()
            .is_binding_active(slot)
            .then(|| self.definition().bindings()[slot].input);
        Some(InputBindingRow {
            id: Some(id.clone()),
            input,
            label: input.map_or_else(|| "Unbound".into(), InputBinding::label),
            overridden: self.definition().overridden(slot),
        })
    }
    pub fn begin_rebind_by_id(&mut self, id: &BindingId) -> Result<&RebindSession, ActionMapError> {
        let index = self
            .definition()
            .binding_slot(id)
            .ok_or_else(|| ActionMapError::UnknownBindingId(id.clone()))?;
        let key = self.key(index);
        let slot = match self
            .indices(&key)
            .take_while(|&other| other < index)
            .count()
        {
            0 => RebindSlot::Primary,
            1 => RebindSlot::Alternate,
            n => RebindSlot::Extra(n - 2),
        };
        self.begin_rebind(&key, slot)
    }
    pub fn begin_rebind(
        &mut self,
        action: &InputActionKey,
        slot: RebindSlot,
    ) -> Result<&RebindSession, ActionMapError> {
        let index = self
            .indices(action)
            .nth(slot.index())
            .ok_or(ActionMapError::MissingBindingSlot(slot.index()))?;
        let button = self.definition().bindings()[index].input.is_button();
        let d = self.definition();
        let mut policy = self.capture_policy.clone();
        if d.context_index(&ActionContext::navigation()).is_some() {
            policy = CapturePolicy::new(
                d.bindings()
                    .iter()
                    .enumerate()
                    .filter(|(i, b)| {
                        d.is_binding_active(*i)
                            && b.context.as_str() == crate::NAVIGATION_CONTEXT
                            && b.action.as_str() == "ui.cancel"
                            && crate::navigation::is_executable_navigation_binding(b)
                    })
                    .map(|(_, b)| b.input)
                    .collect(),
            );
        }
        if action.context.as_str() == crate::NAVIGATION_CONTEXT
            && action.action.as_str() == "ui.cancel"
        {
            let current = d.bindings()[index].input;
            policy.cancel_controls.retain(|&c| c != current);
            if let InputBinding::GamepadButton(button) = current {
                let fallback = if button == GamepadButton::Start.code() {
                    GamepadButton::Select
                } else {
                    GamepadButton::Start
                };
                policy
                    .cancel_controls
                    .push(InputBinding::GamepadButton(fallback.code()));
            }
            policy.cancel_controls.push(InputBinding::Key(
                if current == InputBinding::Key(KeyCode::Escape) {
                    KeyCode::Backspace
                } else {
                    KeyCode::Escape
                },
            ));
        }
        Ok(self.session.insert(RebindSession {
            policy,
            action: action.clone(),
            slot,
            conflict: None,
            index,
            button,
        }))
    }

    pub fn feed_input(&mut self, input: impl Into<InputCaptureResult>) -> RebindResult {
        let Some(mut session) = self.session.take() else {
            return RebindResult::Rejected;
        };
        let input = match input.into() {
            InputCaptureResult::Cancelled => return RebindResult::Cancelled,
            InputCaptureResult::Captured(input)
                if session.policy.cancel_controls.contains(&input) =>
            {
                return RebindResult::Cancelled;
            }
            InputCaptureResult::Captured(input) => input,
        };
        if session.conflict.is_some() {
            self.session = Some(session);
            return RebindResult::Rejected;
        }
        let definition = self.definition();
        if definition.is_binding_active(session.index)
            && definition.bindings()[session.index].input == input
        {
            return RebindResult::Applied;
        }
        if !session.policy.allows(input) || input.is_button() != session.button {
            return RebindResult::Rejected;
        }
        let conflicts: Vec<_> = definition
            .affected_by_input(input)
            .filter(|&index| definition.bindings()[index].context == session.action.context)
            .map(|index| {
                let key = self.key(index);
                let ordinal = self
                    .indices(&key)
                    .take_while(|&other| other < index)
                    .count();
                let slot = match ordinal {
                    0 => RebindSlot::Primary,
                    1 => RebindSlot::Alternate,
                    n => RebindSlot::Extra(n - 2),
                };
                (key, slot)
            })
            .collect();
        if conflicts.is_empty() {
            return self.rebind(session.index, input, RebindPolicy::Replace);
        }
        match self.conflict_policy {
            RebindConflictPolicy::AllowDuplicate => {
                self.rebind(session.index, input, RebindPolicy::AllowDuplicate)
            }
            RebindConflictPolicy::Reject => RebindResult::Rejected,
            RebindConflictPolicy::Ask => {
                let info = ConflictInfo { input, conflicts };
                session.conflict = Some(info.clone());
                self.session = Some(session);
                RebindResult::Conflict(info)
            }
            RebindConflictPolicy::Replace => {
                self.rebind(session.index, input, RebindPolicy::Replace)
            }
            RebindConflictPolicy::Swap => self.rebind(session.index, input, RebindPolicy::Swap),
        }
    }

    pub fn resolve_conflict(&mut self, resolution: ConflictResolution) -> RebindResult {
        let Some(session) = &self.session else {
            return RebindResult::Rejected;
        };
        let Some(info) = &session.conflict else {
            return RebindResult::Rejected;
        };
        let (index, input) = (session.index, info.input);
        self.session = None;
        match resolution {
            ConflictResolution::AllowDuplicate => {
                self.rebind(index, input, RebindPolicy::AllowDuplicate)
            }
            ConflictResolution::Cancel => RebindResult::Cancelled,
            ConflictResolution::Replace => self.rebind(index, input, RebindPolicy::Replace),
            ConflictResolution::Swap => self.rebind(index, input, RebindPolicy::Swap),
        }
    }

    fn rebind(&mut self, index: usize, input: InputBinding, policy: RebindPolicy) -> RebindResult {
        let definition = self.definition();
        // The native rebind operation edits primary controls only. Never silently
        // replace or swap a secondary axis or a chord modifier.
        let selected = &definition.bindings()[index];
        if policy != RebindPolicy::AllowDuplicate
            && definition.affected_by_input(input).any(|other| {
                let binding = &definition.bindings()[other];
                binding.context == selected.context && binding.input != input
            })
        {
            return RebindResult::Rejected;
        }
        match definition.rebind(index, &definition.bindings()[index], input, policy) {
            Ok(updated) if crate::navigation::validate_navigation(&updated).is_ok() => {
                self.bindings = updated.into_bindings();
                RebindResult::Applied
            }
            _ => RebindResult::Rejected,
        }
    }

    pub fn reset_action(&mut self, action: &InputActionKey) -> Result<(), ActionMapError> {
        if self.indices(action).next().is_none() {
            return Err(ActionMapError::InvalidOverrides(
                "unknown action for seat".into(),
            ));
        }
        if self
            .indices(action)
            .any(|index| self.definition().overridden(index))
        {
            self.bindings = self
                .definition()
                .reset_action(&action.context, &action.action)?
                .into_bindings();
        }
        self.session = None;
        Ok(())
    }

    pub fn reset_all(&mut self) -> Result<(), ActionMapError> {
        if (0..self.definition().bindings().len()).any(|index| self.definition().overridden(index))
        {
            let defaults = self
                .definition()
                .compile_overrides(&RebindOverrides::default(), self.definition().limits())?;
            self.bindings = defaults.into_bindings();
        }
        self.session = None;
        self.pointer = None;
        self.gamepad = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resetting_default_bindings_preserves_the_held_action_revision() {
        let mut maps = ActionMaps::default();
        let seat = InputSeatId::PRIMARY;
        let map = crate::ActionMap::from_bindings([crate::ActionBinding::key(
            ActionId::new("jump").unwrap(),
            KeyCode::Space,
        )])
        .unwrap();
        maps.set_primary(map).unwrap();
        let mut profiles = DeviceCalibrations::default();
        let mut edit = InputSettingsModel::from_seat(seat, &maps, &profiles).unwrap();
        let revision = maps.primary().unwrap().revision.clone();
        let key = edit.rows()[0].key.clone();
        edit.set_stick_deadzone(0.2).unwrap();
        for all in [false, true] {
            edit.begin_rebind(&key, RebindSlot::Primary).unwrap();
            if all {
                edit.reset_all().unwrap();
            } else {
                edit.reset_action(&key).unwrap();
            }
            assert!(edit.session().is_none());
            edit.apply(&mut maps, &mut profiles).unwrap();
            assert!(Arc::ptr_eq(&maps.primary().unwrap().revision, &revision));
            assert_eq!(
                profiles
                    .resolve_for_seat(seat, crate::InputDeviceKind::Gamepad(1))
                    .is_none(),
                all
            );
            assert!(
                profiles
                    .resolve_for_seat(seat, crate::InputDeviceKind::KeyboardMouse)
                    .is_none()
            );
        }
    }

    #[test]
    fn labels_cover_physical_keys_and_unknown_device_codes() {
        assert_eq!(InputBinding::Key(KeyCode::KeyA).label(), "A");
        assert_eq!(InputBinding::Key(KeyCode::ArrowLeft).label(), "←");
        assert_eq!(InputBinding::GamepadButton(0).label(), "Pad South");
        assert_eq!(InputBinding::GamepadAxis(65535).label(), "Axis 65535");
    }
}
