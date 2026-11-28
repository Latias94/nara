use nara_ecs::World;
use nara_input::{
    ButtonTransitionPhase::Pressed, GamepadButton, GamepadInputKind, InputEdgeKind, KeyCode,
};

use crate::{
    kernel::{UiFocusFact, UiFrame, UiRect},
    widgets::{UiFocusMode, UiOptionPicker, UiSlider, UiToggle, UiWidgetEvent},
};

use super::{
    Route, SurfaceInteraction, UiActivationSource, UiTarget, UiTargetKind, accepted_target,
    live_target,
    navigation::{Direction, FocusCommand, LeftStick},
    scroll,
};

impl SurfaceInteraction {
    pub(super) fn focus_command(
        &mut self,
        route: &mut Route<'_, '_>,
        command: FocusCommand,
        source: UiActivationSource,
    ) -> bool {
        if self.pending_focus.is_some() && !matches!(command, FocusCommand::Clear) {
            self.mode = source.into();
            return true;
        }
        let handled = match command {
            FocusCommand::Clear => {
                let handled = self.focused.is_some() || self.pending_focus.is_some();
                self.pending_focus = None;
                let surface_id = route.surface_id();
                self.set_focus(route.world, surface_id, None);
                handled
            }
            FocusCommand::Cycle { previous } => {
                let next = cyclic_focus(route.world, route.frame, self.focused.as_ref(), previous);
                next.is_some_and(|(fact, target)| self.select(route, fact, target))
            }
            FocusCommand::Move(direction) => {
                let focused = self.focused.as_ref();
                let in_adjustment = self.adjusting && source == UiActivationSource::Gamepad;
                if (in_adjustment
                    || (source == UiActivationSource::Keyboard && direction.is_horizontal()))
                    && let Some(target) = focused.filter(|target| adjustable(&target.binding.kind))
                {
                    route.step(target, direction.increases());
                    true
                } else {
                    let next = directional_focus(route.world, route.frame, focused, direction);
                    next.is_some_and(|(fact, target)| self.select(route, fact, target))
                        || self.focused.is_some()
                }
            }
            FocusCommand::Activate => self.confirm(route, source),
        };
        if handled {
            self.mode = source.into();
        }
        handled
    }

    fn select(&mut self, route: &mut Route<'_, '_>, fact: &UiFocusFact, target: UiTarget) -> bool {
        if fact.is_visible() {
            if fact.visible_rect() != fact.rect() {
                scroll::reveal(route.world, route.frame, fact);
            }
            let surface_id = route.surface_id();
            self.set_focus(route.world, surface_id, Some(target));
            true
        } else if scroll::reveal(route.world, route.frame, fact) {
            self.pending_focus = Some(target);
            true
        } else {
            false
        }
    }

    fn confirm(&mut self, route: &mut Route<'_, '_>, source: UiActivationSource) -> bool {
        let target = match self.focused.clone() {
            Some(target) => target,
            None if route.frame.blocks_unhandled_input() => {
                let Some((fact, target)) = focus_targets(route.world, route.frame).next() else {
                    return false;
                };
                if !fact.is_visible() {
                    return self.select(route, fact, target);
                }
                self.select(route, fact, target.clone());
                target
            }
            None => return false,
        };
        if source == UiActivationSource::Gamepad && adjustable(&target.binding.kind) {
            self.adjusting = true;
        } else {
            route.activate(&target, source);
        }
        true
    }

    pub(super) fn cancel_adjustment(&mut self, kind: &InputEdgeKind) -> bool {
        if !self.adjusting {
            return false;
        }
        self.mode = match *kind {
            InputEdgeKind::Key {
                key: KeyCode::Escape,
                phase: Pressed,
            } => UiFocusMode::Keyboard,
            InputEdgeKind::Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button: GamepadButton::East,
                        phase: Pressed,
                    },
                ..
            } => UiFocusMode::Gamepad,
            _ => return false,
        };
        self.adjusting = false;
        self.stick = LeftStick::default();
        true
    }
}

impl Route<'_, '_> {
    pub(super) fn activate(&mut self, target: &UiTarget, source: UiActivationSource) {
        let entity = target.binding.entity;
        match &target.binding.kind {
            UiTargetKind::Button(action) => {
                self.clicked(entity, source);
                self.action(entity, action.clone(), source);
            }
            UiTargetKind::Toggle => {
                let Some(mut toggle) = self.world.get_mut::<UiToggle>(entity) else {
                    return;
                };
                toggle.checked = !toggle.checked;
                let checked = toggle.checked;
                self.clicked(entity, source);
                self.emit(UiWidgetEvent::Toggled {
                    target: entity,
                    surface_id: self.surface_id(),
                    checked,
                });
            }
            _ => {}
        }
    }

    pub(super) fn step(&mut self, target: &UiTarget, forward: bool) {
        let entity = target.binding.entity;
        match target.binding.kind {
            UiTargetKind::Slider => {
                if let Some(value) = self
                    .world
                    .get::<UiSlider>(entity)
                    .and_then(|slider| slider.stepped(forward))
                {
                    self.set_slider(entity, value);
                }
            }
            UiTargetKind::OptionPicker => {
                let Some(mut picker) = self.world.get_mut::<UiOptionPicker>(entity) else {
                    return;
                };
                let Some(selected) = picker
                    .stepped(forward)
                    .filter(|&next| next != picker.selected)
                else {
                    return;
                };
                picker.selected = selected;
                self.emit(UiWidgetEvent::OptionChanged {
                    target: entity,
                    surface_id: self.surface_id(),
                    selected,
                });
            }
            _ => {}
        }
    }

    pub(super) fn set_slider(&mut self, target: nara_ecs::Entity, value: f32) {
        let Some(mut slider) = self
            .world
            .get_mut::<UiSlider>(target)
            .filter(|slider| slider.value != value)
        else {
            return;
        };
        slider.value = value;
        self.emit(UiWidgetEvent::SliderChanged {
            target,
            surface_id: self.surface_id(),
            value,
        });
    }
}

fn adjustable(kind: &UiTargetKind) -> bool {
    matches!(kind, UiTargetKind::Slider | UiTargetKind::OptionPicker)
}

pub(super) fn accepted_focus<'a>(
    world: &World,
    frame: &'a UiFrame,
    target: &UiTarget,
) -> Option<&'a UiFocusFact> {
    if !live_target(world, frame, target) {
        return None;
    }
    frame
        .focus_order()
        .iter()
        .find(|fact| fact.enabled() && fact.key() == &target.key)
}

pub(super) fn focus_targets<'a, 'world>(
    world: &'world World,
    frame: &'a UiFrame,
) -> impl Iterator<Item = (&'a UiFocusFact, UiTarget)> + use<'a, 'world> {
    frame.focus_order().iter().filter_map(move |fact| {
        fact.enabled().then_some(())?;
        Some((fact, accepted_target(world, frame, fact.key())?))
    })
}

fn cyclic_focus<'a>(
    world: &World,
    frame: &'a UiFrame,
    current: Option<&UiTarget>,
    previous: bool,
) -> Option<(&'a UiFocusFact, UiTarget)> {
    let targets: Vec<_> = focus_targets(world, frame).collect();
    let index =
        current.and_then(|current| targets.iter().position(|(_, target)| target == current));
    let last = targets.len().checked_sub(1)?;
    let next = match (index, previous) {
        (Some(0) | None, true) => last,
        (Some(index), true) => index - 1,
        (Some(index), false) if index < last => index + 1,
        _ => 0,
    };
    targets.into_iter().nth(next)
}

fn directional_focus<'a>(
    world: &World,
    frame: &'a UiFrame,
    current: Option<&UiTarget>,
    direction: Direction,
) -> Option<(&'a UiFocusFact, UiTarget)> {
    let Some(origin) = current.and_then(|current| accepted_focus(world, frame, current)) else {
        return focus_targets(world, frame).next();
    };
    let [origin_x, origin_y] = center(origin.rect());
    let direction = direction.vector();
    focus_targets(world, frame)
        .filter_map(|(fact, target)| {
            let [x, y] = center(fact.rect());
            let [delta_x, delta_y] = [x - origin_x, y - origin_y];
            let ahead = delta_x * direction[0] + delta_y * direction[1];
            if ahead <= 0.0 {
                return None;
            }
            let sideways = delta_x * direction[1] - delta_y * direction[0];
            Some((ahead * ahead + 4.0 * sideways * sideways, fact, target))
        })
        .min_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, fact, target)| (fact, target))
}

fn center(rect: UiRect) -> [f32; 2] {
    let origin = rect.origin();
    [
        origin.x() + rect.size().width() * 0.5,
        origin.y() + rect.size().height() * 0.5,
    ]
}
