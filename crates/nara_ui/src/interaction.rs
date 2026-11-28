use std::time::Duration;

use nara_app::RealTime;
use nara_ecs::{Entity, Mut, World, bevy_ecs::message::Message};
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    GamepadButton, GamepadInputKind, InputBinding, InputCapture, InputEdgeKind, InputFrame,
    InputWindowEvent, KeyCode, MouseButton,
};

use crate::{
    UiActionId, UiButton, UiLayer, UiNode, UiRoot, UiSurfaceId,
    kernel::{UiFrame, UiKey, UiLayoutFact, UiPoint, UiRootKey, UiRootStatus},
    runtime::{Surface, UiRuntimeState, UiSurfaceSlot, UiTarget, UiTargetBinding, UiTargetKind},
    text_input::{TextInputModifiers, UiTextInput, cancel_text_input, edit_text_input},
    widgets::{
        UiBackAction, UiFocusMode, UiOptionPicker, UiScrollView, UiSlider, UiToggle, UiWidgetEvent,
    },
};

mod focus;
mod navigation;
mod pointer;
mod scroll;

use navigation::{FocusCommand, LeftStick, gamepad_command, keyboard_command};
use pointer::{PointerCapture, UiPress};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiActivationSource {
    Pointer,
    Keyboard,
    Gamepad,
}

impl From<UiActivationSource> for UiFocusMode {
    fn from(source: UiActivationSource) -> Self {
        match source {
            UiActivationSource::Pointer => Self::Pointer,
            UiActivationSource::Keyboard => Self::Keyboard,
            UiActivationSource::Gamepad => Self::Gamepad,
        }
    }
}

/// A button or modal action routed against the last layout accepted by the presenter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiActionEvent {
    action: UiActionId,
    target: Entity,
    surface_id: UiSurfaceId,
    sequence: u64,
    source: UiActivationSource,
}

impl Message for UiActionEvent {}

impl UiActionEvent {
    pub const fn action(&self) -> &UiActionId {
        &self.action
    }
    pub const fn target(&self) -> Entity {
        self.target
    }
    pub const fn surface_id(&self) -> UiSurfaceId {
        self.surface_id
    }
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }
    pub const fn source(&self) -> UiActivationSource {
        self.source
    }
}

#[derive(Default)]
pub(crate) struct SurfaceInteraction {
    pub(crate) focused: Option<UiTarget>,
    pub(crate) hovered: Option<UiTarget>,
    pressed: Option<UiPress>,
    pub(crate) adjusting: bool,
    pub(crate) mode: UiFocusMode,
    capture: Option<PointerCapture>,
    pending_focus: Option<UiTarget>,
    pointer: Option<UiPoint>,
    awaiting_extent: bool,
    awaiting_scale: bool,
    blurred: bool,
    shift: [bool; 2],
    control: [bool; 2],
    modal_root: Option<UiRootKey>,
    stick: LeftStick,
}

impl SurfaceInteraction {
    pub(crate) fn clear_geometry(&mut self) {
        self.cancel_pointer();
        self.pending_focus = None;
        self.adjusting = false;
        self.stick = LeftStick::default();
        self.awaiting_extent = false;
        self.awaiting_scale = false;
    }

    fn cancel_pointer(&mut self) {
        self.pointer = None;
        self.hovered = None;
        self.pressed = None;
        self.capture = None;
    }

    pub(crate) fn show_focus_ring(&self) -> bool {
        self.mode != UiFocusMode::Pointer
    }

    pub(crate) fn text_focus(&self) -> Option<Entity> {
        self.focused.as_ref().and_then(|target| {
            matches!(target.binding.kind, UiTargetKind::TextInput).then_some(target.binding.entity)
        })
    }

    pub(crate) fn captured_target(&self) -> Option<&UiTarget> {
        self.capture.as_ref().map(|capture| &capture.target)
    }

    fn set_focus(&mut self, world: &mut World, surface_id: UiSurfaceId, focus: Option<UiTarget>) {
        if self.focused == focus {
            return;
        }
        if let Some(entity) = self.text_focus() {
            cancel_text_input(world, entity);
        }
        self.focused = focus;
        self.adjusting = false;
        if let Some(target) = &self.focused {
            let _ = world.write_message(UiWidgetEvent::Focused {
                target: target.binding.entity,
                surface_id,
            });
        }
    }

    fn set_hover(&mut self, world: &mut World, surface_id: UiSurfaceId, hover: Option<UiTarget>) {
        if self.hovered == hover {
            return;
        }
        self.hovered = hover;
        if let Some(target) = &self.hovered {
            let _ = world.write_message(UiWidgetEvent::Hovered {
                target: target.binding.entity,
                surface_id,
            });
        }
    }

    fn validate_focus(&mut self, world: &mut World, frame: &UiFrame) {
        if self.focused.as_ref().is_some_and(|target| {
            focus::accepted_focus(world, frame, target).is_none_or(|fact| !fact.is_visible())
        }) {
            self.set_focus(world, frame.environment().surface_id(), None);
        }
    }

    pub(crate) fn reconcile(&mut self, world: &mut World, frame: &UiFrame) {
        self.awaiting_extent = false;
        self.awaiting_scale = false;
        if self.modal_root.as_ref() != frame.active_modal_root() {
            self.modal_root = frame.active_modal_root().cloned();
            self.stick = LeftStick::default();
        }
        self.validate_focus(world, frame);
        self.validate_pointer(world, frame);
        let surface_id = frame.environment().surface_id();
        let hover = self
            .pointer
            .and_then(|point| pointer::hover_target(world, frame, point));
        self.set_hover(world, surface_id, hover);
        if let Some(pending) = self.pending_focus.take()
            && let Some(fact) = focus::accepted_focus(world, frame, &pending)
        {
            if fact.is_visible() {
                self.set_focus(world, surface_id, Some(pending));
            } else if scroll::reveal(world, frame, fact) {
                self.pending_focus = Some(pending);
            }
        }
    }

    fn maintain(
        &mut self,
        world: &mut World,
        slot: UiSurfaceSlot,
        kind: &InputEdgeKind,
        consumed: bool,
    ) {
        match *kind {
            InputEdgeKind::Window(
                InputWindowEvent::Focused(false)
                | InputWindowEvent::CloseRequested
                | InputWindowEvent::SurfaceRetired,
            ) => {
                self.clear_geometry();
                self.set_focus(world, slot.surface_id(), None);
                self.blurred = true;
                self.shift = [false; 2];
                self.control = [false; 2];
            }
            InputEdgeKind::Window(InputWindowEvent::Focused(true)) => self.blurred = false,
            InputEdgeKind::Window(InputWindowEvent::Resized { logical_size }) => {
                self.cancel_pointer();
                let transform = slot.transform();
                let physical = transform.physical_surface_size();
                let reported = logical_size * transform.platform_scale_factor();
                self.awaiting_extent = (reported.x - physical.width()).abs() > 0.5
                    || (reported.y - physical.height()).abs() > 0.5;
            }
            InputEdgeKind::Window(InputWindowEvent::ScaleFactorChanged { scale_factor }) => {
                self.cancel_pointer();
                self.awaiting_scale =
                    scale_factor as f32 != slot.transform().platform_scale_factor();
            }
            InputEdgeKind::PointerLeft { pointer } if pointer == slot.endpoint().pointer() => {
                self.pointer = None;
                self.hovered = None;
                self.pressed = None;
            }
            InputEdgeKind::PointerButton {
                pointer,
                button: MouseButton::Left,
                phase: Released,
                ..
            } if consumed && pointer == slot.endpoint().pointer() => {
                self.pressed = None;
                self.capture = None;
            }
            InputEdgeKind::Key { key, phase } => {
                let down = phase == Pressed && !consumed;
                match key {
                    KeyCode::ShiftLeft => self.shift[0] = down,
                    KeyCode::ShiftRight => self.shift[1] = down,
                    KeyCode::ControlLeft => self.control[0] = down,
                    KeyCode::ControlRight => self.control[1] = down,
                    _ => {}
                }
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Disconnected,
            } => {
                self.stick.reset_owner(gamepad);
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Axis { axis, .. },
            } if consumed && LeftStick::is_navigation_axis(axis) => {
                self.stick.reset_owner(gamepad);
            }
            _ => {}
        }
    }

    fn edit_text(
        &mut self,
        route: &mut Route<'_, '_>,
        kind: &InputEdgeKind,
        point: Option<UiPoint>,
    ) -> bool {
        let Some(focus) = self
            .focused
            .as_ref()
            .filter(|focus| matches!(focus.binding.kind, UiTargetKind::TextInput))
        else {
            return false;
        };
        let Some(layout) = layout(route.frame, &focus.key) else {
            return false;
        };
        let target = focus.binding.entity;
        let rect = layout.rect();
        let pointer = point.map(|point| {
            UiPoint::new(point.x() - rect.origin().x(), point.y() - rect.origin().y())
        });
        let modifiers = TextInputModifiers {
            shift: self.shift.iter().any(|down| *down),
            control: self.control.iter().any(|down| *down),
        };
        let outcome = edit_text_input(
            route.world,
            target,
            kind,
            modifiers,
            pointer,
            rect.size().width(),
        );
        let surface_id = route.surface_id();
        if (outcome.changed || outcome.submitted)
            && let Some(value) = route
                .world
                .get::<UiTextInput>(target)
                .map(|field| field.value.clone())
        {
            if outcome.changed {
                route.emit(UiWidgetEvent::TextChanged {
                    target,
                    surface_id,
                    value: value.clone(),
                });
            }
            if outcome.submitted {
                route.emit(UiWidgetEvent::TextSubmitted {
                    target,
                    surface_id,
                    value,
                });
            }
        }
        if outcome.blur {
            self.pending_focus = None;
            self.set_focus(route.world, surface_id, None);
        }
        if outcome.handled {
            match kind {
                InputEdgeKind::Key { .. } => self.mode = UiFocusMode::Keyboard,
                InputEdgeKind::Gamepad { .. } => self.mode = UiFocusMode::Gamepad,
                _ => {}
            }
        }
        outcome.handled
    }

    fn route_navigation(
        &mut self,
        route: &mut Route<'_, '_>,
        kind: &InputEdgeKind,
        now: Duration,
    ) -> bool {
        match *kind {
            InputEdgeKind::Key {
                key,
                phase: Pressed,
            } => {
                let shift = self.shift.iter().any(|pressed| *pressed);
                keyboard_command(key, shift).is_some_and(|command| {
                    self.focus_command(route, command, UiActivationSource::Keyboard)
                })
            }
            InputEdgeKind::Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button,
                        phase: Pressed,
                    },
                ..
            } => gamepad_command(button).is_some_and(|command| {
                self.focus_command(route, command, UiActivationSource::Gamepad)
            }),
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Axis { axis, value },
            } if LeftStick::is_navigation_axis(axis) => {
                if focus::focus_targets(route.world, route.frame)
                    .next()
                    .is_none()
                {
                    self.stick.reset_owner(gamepad);
                    return false;
                }
                let was_active = self.stick.is_active(gamepad);
                if let Some(direction) = self.stick.sample(gamepad, axis, value.get(), now) {
                    self.focus_command(
                        route,
                        FocusCommand::Move(direction),
                        UiActivationSource::Gamepad,
                    );
                }
                self.stick.is_active(gamepad) || was_active
            }
            _ => false,
        }
    }
}

struct Route<'frame, 'world> {
    world: &'world mut World,
    frame: &'frame UiFrame,
    sequence: &'world mut u64,
}

impl Route<'_, '_> {
    fn surface_id(&self) -> UiSurfaceId {
        self.frame.environment().surface_id()
    }

    fn emit(&mut self, event: UiWidgetEvent) {
        let _ = self.world.write_message(event);
    }

    fn action(&mut self, target: Entity, action: UiActionId, source: UiActivationSource) {
        *self.sequence = self.sequence.saturating_add(1);
        let surface_id = self.surface_id();
        let _ = self.world.write_message(UiActionEvent {
            action,
            target,
            surface_id,
            sequence: *self.sequence,
            source,
        });
    }

    fn clicked(&mut self, target: Entity, source: UiActivationSource) {
        self.emit(UiWidgetEvent::Clicked {
            target,
            surface_id: self.surface_id(),
            source,
        });
    }

    fn modal_back(
        &mut self,
        slot: UiSurfaceSlot,
        kind: &InputEdgeKind,
    ) -> Option<UiActivationSource> {
        let modal = self.frame.active_modal_root()?;
        if !self
            .frame
            .root_outcomes()
            .iter()
            .any(|root| root.key() == modal && root.status() == UiRootStatus::Published)
        {
            return None;
        }
        let entity = self.frame.bindings.as_ref()?.back_root(modal)?;
        if self.world.get::<UiRoot>(entity)?.layer() != UiLayer::Modal {
            return None;
        }
        let back = self.world.get::<UiBackAction>(entity)?;
        let (binding, source) = match *kind {
            InputEdgeKind::Key {
                key,
                phase: Pressed,
            } => (InputBinding::Key(key), UiActivationSource::Keyboard),
            InputEdgeKind::Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button,
                        phase: Pressed,
                    },
                ..
            } => (
                InputBinding::GamepadButton(button.code()),
                UiActivationSource::Gamepad,
            ),
            InputEdgeKind::PointerButton {
                pointer,
                button,
                phase: Pressed,
                ..
            } if pointer == slot.endpoint().pointer() => {
                (InputBinding::Mouse(button), UiActivationSource::Pointer)
            }
            _ => return None,
        };
        if !back.bindings.contains(&binding) {
            return None;
        }
        let action = back.action.clone();
        self.action(entity, action, source);
        Some(source)
    }
}

pub(crate) fn route_input(world: &mut World) {
    if world.resource::<InputFrame>().is_resolved() {
        return;
    }
    let now = world.resource::<RealTime>().elapsed;
    world.resource_scope(|world, mut runtime: Mut<UiRuntimeState>| {
        let mut sequence = runtime.action_sequence;
        for surface in runtime.input_surfaces() {
            if let Some((_, frame)) = &surface.presented {
                surface.interaction.validate_focus(world, frame);
                surface.interaction.validate_pointer(world, frame);
            }
            if capture_takes_input(world, surface.slot) {
                surface.interaction.stick = LeftStick::default();
            }
        }
        world.resource_scope(|world, mut input: Mut<InputFrame>| {
            for index in 0..input.edges().len() {
                let edge = &input.edges()[index];
                let seat = (!matches!(edge.kind, InputEdgeKind::Window(_))).then_some(edge.seat);
                let Some(surface) = runtime.input_surface(edge.window, seat) else {
                    continue;
                };
                let consumed = input.is_consumed(index);
                if route_edge(world, surface, &edge.kind, consumed, now, &mut sequence) {
                    input.consume(index);
                }
            }
        });
        for surface in runtime.input_surfaces() {
            if capture_takes_input(world, surface.slot) || surface.interaction.blurred {
                continue;
            }
            if let Some((_, frame)) = &surface.presented
                && let Some((command, source)) = surface.interaction.stick.repeat(now)
            {
                let mut route = Route {
                    world,
                    frame,
                    sequence: &mut sequence,
                };
                if !surface
                    .interaction
                    .focus_command(&mut route, command, source)
                {
                    surface.interaction.stick = LeftStick::default();
                }
            }
        }
        runtime.action_sequence = sequence;
    });
}

fn capture_takes_input(world: &World, slot: UiSurfaceSlot) -> bool {
    world
        .resource::<InputCapture>()
        .blocks_ime(slot.endpoint().window())
}

fn route_edge(
    world: &mut World,
    surface: &mut Surface,
    kind: &InputEdgeKind,
    consumed: bool,
    now: Duration,
    sequence: &mut u64,
) -> bool {
    let interaction = &mut surface.interaction;
    let slot = surface.slot;
    interaction.maintain(world, slot, kind, consumed);
    if consumed || interaction.blurred {
        return false;
    }
    let Some((_, frame)) = &surface.presented else {
        return false;
    };
    let mut route = Route {
        world,
        frame,
        sequence,
    };
    let confirm_pending = interaction.pending_focus.is_some() && is_confirmation(kind);
    if !confirm_pending
        && matches!(
            kind,
            InputEdgeKind::Key { .. }
                | InputEdgeKind::Gamepad { .. }
                | InputEdgeKind::Text(_)
                | InputEdgeKind::Ime(_)
        )
        && interaction.edit_text(&mut route, kind, None)
    {
        return true;
    }
    if interaction.cancel_adjustment(kind) {
        return true;
    }
    if let Some(source) = route.modal_back(slot, kind) {
        interaction.mode = source.into();
        interaction.pending_focus = None;
        interaction.pressed = None;
        interaction.capture = None;
        interaction.stick = LeftStick::default();
        return true;
    }
    let pointer_geometry_current = !interaction.awaiting_extent && !interaction.awaiting_scale;
    (pointer_geometry_current && interaction.route_pointer(&mut route, slot, kind))
        || interaction.route_navigation(&mut route, kind, now)
        || (frame.blocks_unhandled_input()
            && matches!(
                kind,
                InputEdgeKind::Key { .. }
                    | InputEdgeKind::PointerButton { .. }
                    | InputEdgeKind::Wheel { .. }
                    | InputEdgeKind::Gamepad { .. }
                    | InputEdgeKind::Text(_)
                    | InputEdgeKind::Ime(_)
            ))
}

fn is_confirmation(kind: &InputEdgeKind) -> bool {
    matches!(
        kind,
        InputEdgeKind::Key {
            key: KeyCode::Enter | KeyCode::NumpadEnter | KeyCode::Space,
            phase: Pressed
        } | InputEdgeKind::Gamepad {
            kind: GamepadInputKind::Button {
                button: GamepadButton::South,
                phase: Pressed
            },
            ..
        }
    )
}

fn layout<'a>(frame: &'a UiFrame, key: &UiKey) -> Option<&'a UiLayoutFact> {
    frame.layouts().iter().find(|fact| fact.key() == Some(key))
}

fn live_binding(world: &World, binding: &UiTargetBinding) -> bool {
    let entity = binding.entity;
    if world.get::<UiNode>(entity).is_none() {
        return false;
    }
    match &binding.kind {
        UiTargetKind::Button(action) => world
            .get::<UiButton>(entity)
            .is_some_and(|button| button.enabled() && button.action() == action),
        UiTargetKind::Toggle => world
            .get::<UiToggle>(entity)
            .is_some_and(|toggle| toggle.enabled),
        UiTargetKind::Slider => world
            .get::<UiSlider>(entity)
            .is_some_and(|slider| slider.interactive()),
        UiTargetKind::OptionPicker => world
            .get::<UiOptionPicker>(entity)
            .is_some_and(UiOptionPicker::interactive),
        UiTargetKind::TextInput => world
            .get::<UiTextInput>(entity)
            .is_some_and(|field| field.enabled),
        UiTargetKind::ScrollView => world.get::<UiScrollView>(entity).is_some(),
    }
}

pub(crate) fn live_target(world: &World, frame: &UiFrame, target: &UiTarget) -> bool {
    accepted_binding(world, frame, &target.key) == Some(&target.binding)
}

fn accepted_binding<'a>(
    world: &World,
    frame: &'a UiFrame,
    key: &UiKey,
) -> Option<&'a UiTargetBinding> {
    if frame
        .active_modal_root()
        .is_some_and(|root| key.root_key() != root)
    {
        return None;
    }
    frame
        .bindings
        .as_ref()?
        .target(key)
        .filter(|binding| live_binding(world, binding))
}

fn accepted_target(world: &World, frame: &UiFrame, key: &UiKey) -> Option<UiTarget> {
    Some(UiTarget {
        key: key.clone(),
        binding: accepted_binding(world, frame, key)?.clone(),
    })
}
