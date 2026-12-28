//! Device-independent prompt tokens. Rendering and localization belong to consumers.
use crate::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptPart {
    Key(KeyCode),
    Mouse(MouseButton),
    MouseMotion(MouseAxis),
    Wheel(MouseAxis),
    GamepadButton {
        family: PromptFamily,
        button: GamepadButton,
    },
    GamepadAxis {
        family: PromptFamily,
        axis: GamepadAxis,
    },
    TouchControl(u64),
    Separator,
    Unbound,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAlternative {
    pub binding_id: Option<BindingId>,
    pub parts: Vec<PromptPart>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPrompt {
    pub revision: BindingRevision,
    pub family: PromptFamily,
    pub parts: Vec<PromptPart>,
    pub alternatives: Vec<PromptAlternative>,
}
#[derive(Debug, Clone, Copy)]
pub struct PromptDevice {
    pub seat: InputSeatId,
    pub gamepad: u64,
    pub layout: GamepadLayout,
}
impl From<GamepadLayout> for PromptFamily {
    fn from(layout: GamepadLayout) -> Self {
        match layout {
            GamepadLayout::Xbox => Self::Xbox,
            GamepadLayout::PlayStation => Self::PlayStation,
            GamepadLayout::Nintendo => Self::Nintendo,
            GamepadLayout::Generic => Self::GenericGamepad,
        }
    }
}
impl PromptFamily {
    pub fn button_label(self, button: GamepadButton) -> Option<&'static str> {
        use GamepadButton::*;
        let column = match self {
            Self::Xbox => 0,
            Self::PlayStation => 1,
            Self::Nintendo => 2,
            Self::GenericGamepad => 3,
            _ => return None,
        };
        Some(
            match button {
                South => ["A", "Cross", "B", "South"],
                East => ["B", "Circle", "A", "East"],
                West => ["X", "Square", "Y", "West"],
                North => ["Y", "Triangle", "X", "North"],
                LeftShoulder => ["LB", "L1", "L", "LB"],
                RightShoulder => ["RB", "R1", "R", "RB"],
                Start => ["Menu", "Options", "+", "Start"],
                Select => ["View", "Create / Share", "−", "Select"],
                LeftTrigger => ["LT", "L2", "ZL", "LT"],
                RightTrigger => ["RT", "R2", "ZR", "RT"],
                DPadUp => ["↑"; 4],
                DPadDown => ["↓"; 4],
                DPadLeft => ["←"; 4],
                DPadRight => ["→"; 4],
                LeftThumb => ["LS", "L3", "LS", "LS"],
                RightThumb => ["RS", "R3", "RS", "RS"],
                Mode => ["Mode"; 4],
                C => ["C"; 4],
                Z => ["Z"; 4],
            }[column],
        )
    }
    fn part(self, input: InputBinding) -> PromptPart {
        use PromptPart::*;
        match input {
            InputBinding::Key(k) => Key(k),
            InputBinding::Mouse(m) => Mouse(m),
            InputBinding::MouseMotionAxis(a) => MouseMotion(a),
            InputBinding::MouseWheelAxis(a) => Wheel(a),
            InputBinding::GamepadButton(code) => {
                crate::GamepadButton::from_code(code).map_or(Unbound, |button| GamepadButton {
                    family: self,
                    button,
                })
            }
            InputBinding::GamepadAxis(code) => crate::GamepadAxis::from_code(code)
                .map_or(Unbound, |axis| GamepadAxis { family: self, axis }),
        }
    }
}
pub struct PromptResolver<'a> {
    bindings: BindingEvaluator<'a>,
    active: &'a ActiveInputDevice,
    devices: Vec<PromptDevice>,
}
impl<'a> PromptResolver<'a> {
    pub fn new(maps: &'a ActionMaps, active: &'a ActiveInputDevice) -> Self {
        Self {
            bindings: maps.evaluator(),
            active,
            devices: Vec::new(),
        }
    }
    pub fn with_devices(mut self, devices: impl IntoIterator<Item = PromptDevice>) -> Self {
        self.devices.extend(devices);
        self
    }
    #[cfg(feature = "gamepad")]
    pub fn with_gamepads(self, devices: &crate::GamepadDevices) -> Self {
        self.with_devices(devices.connected().iter().filter_map(|p| {
            Some(PromptDevice {
                seat: p.route()?.seat,
                gamepad: p.id(),
                layout: p.layout(),
            })
        }))
    }
    pub fn family(&self, seat: InputSeatId) -> PromptFamily {
        match self.active.for_seat(seat) {
            InputDeviceKind::KeyboardMouse => PromptFamily::KeyboardMouse,
            InputDeviceKind::Gamepad(id) => self
                .devices
                .iter()
                .rev()
                .find(|d| d.seat == seat && d.gamepad == id)
                .map_or(PromptFamily::GenericGamepad, |d| d.layout.into()),
        }
    }
    pub fn resolve(&self, query: BindingQuery<'_>, family: Option<PromptFamily>) -> ResolvedPrompt {
        let family = family.unwrap_or_else(|| self.family(query.seat));
        let mut choices = self
            .bindings
            .effective_bindings(query)
            .filter(|c| {
                family != PromptFamily::Touch
                    && (family == PromptFamily::KeyboardMouse)
                        != matches!(
                            c.binding.input,
                            InputBinding::GamepadAxis(_) | InputBinding::GamepadButton(_)
                        )
            })
            .map(|c| {
                let mut parts = Vec::new();
                for &modifier in c.binding.trigger().modifiers() {
                    parts.push(family.part(modifier));
                    parts.push(PromptPart::Separator);
                }
                parts.push(family.part(c.binding.input));
                if let ActionTransform::Axis2d { y, .. } = c.binding.base_transform() {
                    parts.extend([PromptPart::Separator, family.part(*y)]);
                }
                PromptAlternative {
                    binding_id: c.binding_id.cloned(),
                    parts,
                }
            })
            .collect::<Vec<_>>();
        choices.sort_by_key(|a| {
            !a.binding_id
                .as_ref()
                .is_some_and(|id| id.as_str().ends_with(".primary"))
        });
        let mut choices = choices.into_iter();
        let parts = choices
            .next()
            .map_or_else(|| vec![PromptPart::Unbound], |a| a.parts);
        ResolvedPrompt {
            revision: self.bindings.revision(query.seat),
            family,
            parts,
            alternatives: choices.collect(),
        }
    }
    pub fn touch(&self, seat: InputSeatId, control: u64) -> ResolvedPrompt {
        ResolvedPrompt {
            revision: self.bindings.revision(seat),
            family: PromptFamily::Touch,
            parts: vec![PromptPart::TouchControl(control)],
            alternatives: vec![],
        }
    }
}
