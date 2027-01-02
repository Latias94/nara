use crate::calibration::pipeline::CalibratedSample;
use crate::control::{Control, ControlLoss};
use crate::*;
use std::collections::{BTreeMap, BTreeSet};

pub const NAVIGATION_CONTEXT: &str = "ui.navigation";
impl ActionContext {
    #[must_use]
    pub fn navigation() -> Self {
        static NAVIGATION: std::sync::LazyLock<ActionContext> =
            std::sync::LazyLock::new(|| ActionContext::new(NAVIGATION_CONTEXT).unwrap());
        NAVIGATION.clone()
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavigationAction {
    Confirm,
    Cancel,
    TabNext,
    TabPrevious,
    Up,
    Down,
    Left,
    Right,
    UpLeft,
    UpRight,
    DownLeft,
    DownRight,
}
impl NavigationAction {
    pub fn from_action(action: &str) -> Option<Self> {
        use NavigationAction::*;
        Some(match action {
            "ui.confirm" => Confirm,
            "ui.cancel" => Cancel,
            "ui.tab_next" => TabNext,
            "ui.tab_previous" => TabPrevious,
            "ui.nav_up" => Up,
            "ui.nav_down" => Down,
            "ui.nav_left" => Left,
            "ui.nav_right" => Right,
            "ui.nav_up_left" => UpLeft,
            "ui.nav_up_right" => UpRight,
            "ui.nav_down_left" => DownLeft,
            "ui.nav_down_right" => DownRight,
            _ => return None,
        })
    }
}
impl ActionMapBuilder {
    pub fn default_navigation(&mut self) -> Result<&mut Self, ActionMapError> {
        use GamepadButton as G;
        use KeyCode as K;
        let context = ActionContext::navigation();
        self.declare_context_with_pause(context.clone(), true, PausePolicy::Continue)?;
        for (name, key, button) in [
            ("ui.confirm", K::Enter, G::South),
            ("ui.cancel", K::Escape, G::East),
            ("ui.tab_next", K::Tab, G::RightShoulder),
            ("ui.tab_previous", K::Tab, G::LeftShoulder),
            ("ui.nav_up", K::ArrowUp, G::DPadUp),
            ("ui.nav_down", K::ArrowDown, G::DPadDown),
            ("ui.nav_left", K::ArrowLeft, G::DPadLeft),
            ("ui.nav_right", K::ArrowRight, G::DPadRight),
        ] {
            let mut keyboard = ActionBinding::key(ActionId::new(name)?, key);
            if name == "ui.tab_previous" {
                keyboard = keyboard.with_chord(&[InputBinding::Key(K::ShiftLeft)]);
            }
            self.bind_with_id(
                BindingId::new(format!("{name}.keyboard.primary"))?,
                keyboard.with_context(context.clone()),
            )?;
            self.bind_with_id(
                BindingId::new(format!("{name}.gamepad.primary"))?,
                ActionBinding::gamepad_button(ActionId::new(name)?, button)
                    .with_context(context.clone()),
            )?;
        }
        for (suffix, key) in [("alternate", K::NumpadEnter), ("space", K::Space)] {
            self.bind_with_id(
                BindingId::new(format!("ui.confirm.keyboard.{suffix}"))?,
                ActionBinding::key(ActionId::new("ui.confirm")?, key).with_context(context.clone()),
            )?;
        }
        self.bind_with_id(
            BindingId::new("ui.nav_vector.gamepad.primary")?,
            ActionBinding::new(
                ActionId::new("ui.nav_vector")?,
                InputBinding::GamepadAxis(GamepadAxis::LeftStickX.code()),
                ActionTransform::Axis2d {
                    y: InputBinding::GamepadAxis(GamepadAxis::LeftStickY.code()),
                    dead_zone: RadialDeadZone::NONE,
                },
            )
            .with_context(context),
        )
    }
}
#[derive(Debug)]
pub(crate) struct NavigationBindings {
    base: ActionMap,
    seats: BTreeMap<InputSeatId, ActionMap>,
}
impl Default for NavigationBindings {
    fn default() -> Self {
        Self {
            base: ActionMapBuilder::default()
                .default_navigation()
                .unwrap()
                .build()
                .unwrap(),
            seats: BTreeMap::new(),
        }
    }
}
impl ActionMaps {
    pub fn evaluator(&self) -> BindingEvaluator<'_> {
        BindingEvaluator::new(self)
    }
    pub fn navigation_map(&self, seat: InputSeatId) -> &ActionMap {
        self.get(seat)
            .filter(|m| {
                m.definition()
                    .contexts()
                    .iter()
                    .any(|c| c.context.as_str() == NAVIGATION_CONTEXT)
            })
            .unwrap_or_else(|| {
                self.navigation
                    .seats
                    .get(&seat)
                    .unwrap_or(&self.navigation.base)
            })
    }
    pub fn confirm_convention(&self, seat: InputSeatId) -> ConfirmConvention {
        self.effective_convention(seat)
            .unwrap_or(ConfirmConvention::SouthConfirm)
    }
    fn effective_convention(&self, seat: InputSeatId) -> Option<ConfirmConvention> {
        let d = self.navigation_map(seat).definition();
        let primary = |name: &str| {
            let i = d.binding_slot_str(name)?;
            d.is_binding_active(i).then(|| d.bindings()[i].input)
        };
        match (
            primary("ui.confirm.gamepad.primary")?,
            primary("ui.cancel.gamepad.primary")?,
        ) {
            (InputBinding::GamepadButton(0), InputBinding::GamepadButton(1)) => {
                Some(ConfirmConvention::SouthConfirm)
            }
            (InputBinding::GamepadButton(1), InputBinding::GamepadButton(0)) => {
                Some(ConfirmConvention::EastConfirm)
            }
            _ => None,
        }
    }
    pub fn set_confirm_convention(
        &mut self,
        seat: InputSeatId,
        choice: ConfirmConvention,
    ) -> Result<(), ActionMapError> {
        if self.effective_convention(seat) == Some(choice) {
            return Ok(());
        }
        let map = self.navigation_map(seat);
        let definition = map.definition();
        let mut edits = definition.rebind_overrides()?;
        let (confirm, cancel) = match choice {
            ConfirmConvention::SouthConfirm => (GamepadButton::South, GamepadButton::East),
            ConfirmConvention::EastConfirm => (GamepadButton::East, GamepadButton::South),
        };
        for (name, button) in [
            ("ui.confirm.gamepad.primary", confirm),
            ("ui.cancel.gamepad.primary", cancel),
        ] {
            let id = BindingId::new(name)?;
            let index = definition
                .binding_slot(&id)
                .ok_or_else(|| ActionMapError::UnknownBindingId(id.clone()))?;
            if !definition.is_binding_active(index)
                || !matches!(
                    definition.bindings()[index].input,
                    InputBinding::GamepadButton(0 | 1)
                )
            {
                continue;
            }
            edits.insert(
                id,
                BindingOverride::Input(InputBinding::GamepadButton(button.code())),
            )?;
        }
        let next = definition.compile_overrides(&edits, definition.limits())?;
        let mut nav = ActionMap::default();
        nav.replace_bindings(next.into_bindings());
        if let Some(m) = self.get_mut(seat).filter(|m| {
            m.definition()
                .context_index_str(NAVIGATION_CONTEXT)
                .is_some()
        }) {
            m.replace_bindings(nav.bindings_handle());
        } else {
            self.navigation.seats.insert(seat, nav);
        }
        Ok(())
    }
}
// These shortcuts belong to the host, even on the modifier's own press.
const RESERVED_MODIFIERS: [KeyCode; 6] = [
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::MetaLeft,
    KeyCode::MetaRight,
    KeyCode::AltLeft,
    KeyCode::AltRight,
];

pub(crate) fn is_executable_navigation_binding(b: &ActionBinding) -> bool {
    let reserved =
        |input| matches!(input, InputBinding::Key(key) if RESERVED_MODIFIERS.contains(&key));
    let modifiers = b.trigger().modifiers();
    if b.trigger().is_timed()
        || modifiers.contains(&b.input)
        || (matches!(b.input, InputBinding::Key(_))
            && (reserved(b.input) || modifiers.iter().copied().any(reserved)))
    {
        return false;
    }
    if b.action.as_str() == "ui.nav_vector" {
        return b.value_kind() == ActionValueKind::Axis2d;
    }
    b.input.is_button() && NavigationAction::from_action(b.action.as_str()).is_some()
}
// The default ShiftLeft chord accepts either Shift. An explicit ShiftRight
// binding remains right-specific. Other keyboard modifiers belong to the host.
fn navigation_rank(
    binding: &ActionBinding,
    slot: usize,
    input: InputBinding,
    held: impl Fn(InputBinding) -> bool,
) -> Option<(usize, std::cmp::Reverse<usize>)> {
    let modifiers = binding.trigger().modifiers();
    if modifiers.contains(&input) {
        return None;
    }
    modifiers
        .iter()
        .all(|&key| {
            held(key)
                || (key == InputBinding::Key(KeyCode::ShiftLeft)
                    && held(InputBinding::Key(KeyCode::ShiftRight)))
        })
        .then_some((modifiers.len(), std::cmp::Reverse(slot)))
}

pub(crate) fn reachable_navigation_slot(d: &ActionMapDefinition, slot: usize) -> bool {
    let binding = &d.bindings()[slot];
    if !d.is_binding_active(slot)
        || binding.context.as_str() != NAVIGATION_CONTEXT
        || !is_executable_navigation_binding(binding)
    {
        return false;
    }
    // Press the primary with exactly the declared modifiers. Additional buttons
    // or substituting right Shift for left can only admit more competitors.
    let held = |key| key == binding.input || binding.trigger().modifiers().contains(&key);
    d.indices_for_input(binding.input)
        .filter_map(|i| {
            let other = &d.bindings()[i];
            if !d.is_binding_active(i)
                || other.context != binding.context
                || !is_executable_navigation_binding(other)
            {
                return None;
            }
            navigation_rank(other, i, binding.input, held)
        })
        .max()
        .is_some_and(|(_, winner)| winner.0 == slot)
}

pub(crate) fn validate_navigation(d: &ActionMapDefinition) -> Result<(), ActionMapError> {
    if d.context_index_str(NAVIGATION_CONTEXT).is_none() {
        return Ok(());
    }
    for name in ["ui.confirm", "ui.cancel"] {
        if !d
            .bindings()
            .iter()
            .enumerate()
            .any(|(i, b)| b.action.as_str() == name && reachable_navigation_slot(d, i))
        {
            return Err(ActionMapError::InvalidOverrides(format!(
                "unreachable {name}"
            )));
        }
    }
    Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavigationSample {
    Button(NavigationAction),
    Vector(nara_core::Vec2),
}
#[derive(Default, Debug)]
pub(crate) struct NavigationState {
    pressed: BTreeSet<(InputSeatId, Control)>,
}
impl NavigationState {
    pub(crate) fn evaluate(
        &mut self,
        maps: &ActionMaps,
        edge: &InputEdge,
        sample: Option<CalibratedSample>,
        consumed: bool,
    ) -> Option<(NavigationSample, usize)> {
        if let Some(loss) = ControlLoss::from_edge(edge) {
            self.pressed.retain(|&(seat, c)| !loss.affects(seat, c));
        }
        let (control, _) = Control::sample(edge)?;
        let seat = edge.seat;
        let sample = sample?;
        if let CalibratedSample::Button(phase) = sample {
            if phase == ButtonTransitionPhase::Released {
                self.pressed.remove(&(seat, control));
                return None;
            }
            if consumed || !self.pressed.insert((seat, control)) {
                return None;
            }
        }
        if consumed {
            return None;
        }
        let held = |key| {
            self.pressed
                .iter()
                .any(|&(s, c)| s == seat && c.window == edge.window && c.binding == key)
        };
        let keyboard = matches!(control.binding, InputBinding::Key(_));
        if keyboard
            && (edge.keyboard_context == Some(KeyboardContext::AltGraph)
                || RESERVED_MODIFIERS
                    .into_iter()
                    .any(|key| held(InputBinding::Key(key))))
        {
            return None;
        }
        maps.evaluator()
            .candidates(seat, control.binding, BindingPurpose::Navigation)
            .filter_map(|candidate| {
                let b = candidate.binding;
                let rank = navigation_rank(b, candidate.slot, control.binding, held)?;
                let (value, _) = sample.value(control, b, nara_core::Vec2::ZERO)?;
                let result = if b.action.as_str() == "ui.nav_vector" {
                    NavigationSample::Vector(value.as_axis_2d()?)
                } else {
                    if !value.is_active() {
                        return None;
                    }
                    NavigationSample::Button(NavigationAction::from_action(b.action.as_str())?)
                };
                Some((rank, result, candidate.slot))
            })
            .max_by_key(|v| v.0)
            .map(|(_, v, slot)| (v, slot))
    }
}

impl BindingEvaluator<'_> {
    /// Resolve a single button without held modifiers for standalone event adapters.
    pub fn navigation_button(
        self,
        seat: InputSeatId,
        input: InputBinding,
    ) -> Option<NavigationAction> {
        self.candidates(seat, input, BindingPurpose::Navigation)
            .filter(|candidate| candidate.binding.input == input)
            .filter_map(|candidate| {
                let rank =
                    navigation_rank(candidate.binding, candidate.slot, input, |key| key == input)?;
                Some((
                    rank,
                    NavigationAction::from_action(candidate.binding.action.as_str())?,
                ))
            })
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, action)| action)
    }
}
