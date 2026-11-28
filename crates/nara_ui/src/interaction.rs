use std::{collections::BTreeSet, time::Duration};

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

/// Returns whether the built-in UI uses this key to move focus or activate a widget.
pub fn is_focus_action_key(key: KeyCode) -> bool {
    matches!(
        keyboard_command(key, false),
        Some(FocusCommand::Cycle { .. } | FocusCommand::Move(_) | FocusCommand::Activate)
    )
}

/// Returns whether the built-in UI uses this button to move focus or activate a widget.
pub fn is_focus_action_button(button: GamepadButton) -> bool {
    matches!(
        gamepad_command(button),
        Some(FocusCommand::Move(_) | FocusCommand::Activate)
    )
}

#[derive(Default)]
pub(crate) struct SurfaceInteraction {
    pub(crate) focused: Option<UiTarget>,
    pub(crate) hovered: Option<UiTarget>,
    pressed: Option<UiPress>,
    owns_left_press: bool,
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
    alt_right: bool,
    text_keys: BTreeSet<KeyCode>,
    modal_root: Option<UiRootKey>,
    stick: LeftStick,
}

impl SurfaceInteraction {
    pub(crate) fn clear_geometry(&mut self) {
        self.cancel_pointer();
        self.pending_focus = None;
        self.adjusting = false;
        self.stick.disarm();
        self.awaiting_extent = false;
        self.awaiting_scale = false;
    }

    fn cancel_pointer(&mut self) {
        self.pointer = None;
        self.hovered = None;
        self.pressed = None;
        self.capture = None;
    }

    pub(crate) fn geometry_is_current(&self) -> bool {
        !self.awaiting_extent && !self.awaiting_scale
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

    pub(crate) fn set_focus(
        &mut self,
        world: &mut World,
        surface_id: UiSurfaceId,
        focus: Option<UiTarget>,
    ) {
        if self.focused == focus {
            return;
        }
        if let Some(entity) = self.text_focus() {
            cancel_text_input(world, entity);
        }
        self.focused = focus;
        if self.adjusting {
            self.stick.disarm();
        }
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
            self.stick.disarm();
            self.set_focus(world, frame.environment().surface_id(), None);
        }
    }

    pub(crate) fn reconcile(&mut self, world: &mut World, frame: &UiFrame) {
        self.awaiting_extent = false;
        self.awaiting_scale = false;
        if self.modal_root.as_ref() != frame.active_modal_root() {
            self.modal_root = frame.active_modal_root().cloned();
            self.stick.disarm();
        }
        self.validate_focus(world, frame);
        self.validate_pointer(world, frame);
        let surface_id = frame.environment().surface_id();
        self.refresh_hover(world, frame);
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
                self.alt_right = false;
                self.owns_left_press = false;
                self.text_keys.clear();
            }
            InputEdgeKind::Window(InputWindowEvent::Focused(true)) => self.blurred = false,
            InputEdgeKind::Window(InputWindowEvent::Resized { logical_size }) => {
                self.cancel_pointer();
                let transform = slot.transform();
                let physical = transform.physical_surface_size();
                let reported = logical_size * transform.platform_scale_factor();
                self.awaiting_extent = (reported.x - physical.width()).abs() > 0.5
                    || (reported.y - physical.height()).abs() > 0.5;
                if self.awaiting_extent {
                    self.stick.disarm();
                }
            }
            InputEdgeKind::Window(InputWindowEvent::ScaleFactorChanged { scale_factor }) => {
                self.cancel_pointer();
                self.awaiting_scale =
                    scale_factor as f32 != slot.transform().platform_scale_factor();
                if self.awaiting_scale {
                    self.stick.disarm();
                }
            }
            InputEdgeKind::PointerLeft { pointer } if pointer == slot.endpoint().pointer() => {
                self.pointer = None;
                if self.capture.is_none() {
                    self.hovered = None;
                }
                self.pressed = None;
            }
            InputEdgeKind::PointerButton {
                pointer,
                button: MouseButton::Left,
                phase: Released,
                ..
            } if consumed && pointer == slot.endpoint().pointer() => {
                self.pressed = None;
                if self.capture.take().is_some() {
                    self.hovered = None;
                }
            }
            InputEdgeKind::Key { key, phase } => {
                let down = phase == Pressed && !consumed;
                match key {
                    KeyCode::ShiftLeft => self.shift[0] = down,
                    KeyCode::ShiftRight => self.shift[1] = down,
                    KeyCode::ControlLeft => self.control[0] = down,
                    KeyCode::ControlRight => self.control[1] = down,
                    KeyCode::AltRight => self.alt_right = down,
                    _ => {}
                }
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Disconnected,
            } => {
                self.stick.reset_device(gamepad);
            }
            _ => {}
        }
    }

    fn edit_text(
        &mut self,
        world: &mut World,
        surface_id: UiSurfaceId,
        frame: Option<&UiFrame>,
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
        let rect = frame.and_then(|frame| layout(frame, &focus.key).map(UiLayoutFact::rect));
        let target = focus.binding.entity;
        let pointer = point.zip(rect).map(|(point, rect)| {
            UiPoint::new(point.x() - rect.origin().x(), point.y() - rect.origin().y())
        });
        let modifiers = TextInputModifiers {
            shift: self.shift.iter().any(|down| *down),
            // Windows can report a synthetic Control press as part of AltGr.
            control: !self.alt_right && self.control.iter().any(|down| *down),
        };
        let outcome = edit_text_input(
            world,
            target,
            kind,
            modifiers,
            pointer,
            rect.map(|rect| rect.size().width()),
        );
        if (outcome.changed || outcome.submitted)
            && let Some(value) = world
                .get::<UiTextInput>(target)
                .map(|field| field.value.clone())
        {
            if outcome.changed {
                let _ = world.write_message(UiWidgetEvent::TextChanged {
                    target,
                    surface_id,
                    value: value.clone(),
                });
            }
            if outcome.submitted {
                let _ = world.write_message(UiWidgetEvent::TextSubmitted {
                    target,
                    surface_id,
                    value,
                });
            }
        }
        if outcome.submitted || outcome.blur {
            self.stick.disarm();
        }
        if outcome.blur {
            self.pending_focus = None;
            self.set_focus(world, surface_id, None);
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

    fn route_focused_text(
        &mut self,
        world: &mut World,
        surface_id: UiSurfaceId,
        frame: Option<&UiFrame>,
        kind: &InputEdgeKind,
        sequence: &mut u64,
    ) -> bool {
        if self.text_focus().is_none() {
            return false;
        }
        let key = match *kind {
            InputEdgeKind::Key {
                key,
                phase: Pressed,
            } => {
                self.text_keys.insert(key);
                Some(key)
            }
            InputEdgeKind::Text(_) | InputEdgeKind::Ime(_) | InputEdgeKind::Gamepad { .. } => None,
            _ => return false,
        };
        if !(self.pending_focus.is_some() && is_confirmation(kind))
            && self.edit_text(world, surface_id, frame, kind, None)
        {
            return true;
        }
        if matches!(
            key,
            Some(KeyCode::Tab | KeyCode::ArrowUp | KeyCode::ArrowDown)
        ) && let Some(frame) = frame
        {
            let mut route = Route {
                world,
                frame,
                sequence,
            };
            self.route_navigation(&mut route, kind);
        }
        key.is_some()
    }

    fn route_navigation(&mut self, route: &mut Route<'_, '_>, kind: &InputEdgeKind) -> bool {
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
            if let Some(frame) = surface.presentation.last_frame() {
                surface.interaction.validate_focus(world, frame);
            }
            if let Some(frame) = surface.presentation.frame() {
                surface.interaction.validate_pointer(world, frame);
            }
            if capture_takes_input(world, surface.slot) {
                surface.interaction.stick.disarm();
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
                let handled = route_edge(world, surface, &edge.kind, consumed, now, &mut sequence);
                if surface
                    .interaction
                    .pair_pointer_release(surface.slot, &edge.kind, handled)
                {
                    input.consume(index);
                }
            }
        });
        for surface in runtime.input_surfaces() {
            surface.interaction.stick.finish_input_batch();
            if capture_takes_input(world, surface.slot) || surface.interaction.blurred {
                continue;
            }
            if let Some(frame) = surface.presentation.frame()
                && surface.interaction.geometry_is_current()
                && let Some(direction) = surface.interaction.stick.repeat(now)
            {
                let mut route = Route {
                    world,
                    frame,
                    sequence: &mut sequence,
                };
                if !surface.interaction.focus_command(
                    &mut route,
                    FocusCommand::Move(direction),
                    UiActivationSource::Gamepad,
                ) {
                    surface.interaction.stick.disarm();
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
    let frame = surface.presentation.frame();
    let geometry = frame.filter(|_| interaction.geometry_is_current());
    if let InputEdgeKind::Gamepad {
        gamepad,
        kind: GamepadInputKind::Axis { axis, value },
    } = *kind
        && LeftStick::is_navigation_axis(axis)
    {
        // Keep observing axes while gameplay or rebinding owns them so opening a menu cannot
        // turn an already deflected stick into a UI gesture.
        let active = !consumed && !interaction.blurred;
        let was_navigating = interaction.stick.is_active(gamepad);
        let available = active
            && !capture_takes_input(world, slot)
            && geometry.is_some_and(|frame| focus::focus_bindings(world, frame).next().is_some());
        let direction = interaction
            .stick
            .sample(gamepad, axis, value.get(), now, available);
        if let (Some(frame), Some(direction)) = (geometry, direction) {
            interaction.focus_command(
                &mut Route {
                    world,
                    frame,
                    sequence,
                },
                FocusCommand::Move(direction),
                UiActivationSource::Gamepad,
            );
        }
        return active
            && ((available && (was_navigating || interaction.stick.is_active(gamepad)))
                || frame.is_some_and(UiFrame::blocks_unhandled_input));
    }
    let text_release = match *kind {
        InputEdgeKind::Key {
            key,
            phase: Released,
        } => interaction.text_keys.remove(&key),
        _ => false,
    };
    if consumed || interaction.blurred {
        return false;
    }
    if text_release
        || interaction.route_focused_text(world, slot.surface_id(), geometry, kind, sequence)
    {
        return true;
    }
    let Some(frame) = frame else {
        return false;
    };
    let mut route = Route {
        world,
        frame,
        sequence,
    };
    if interaction.cancel_adjustment(kind) {
        return true;
    }
    if let Some(source) = route.modal_back(slot, kind) {
        interaction.mode = source.into();
        interaction.pending_focus = None;
        interaction.pressed = None;
        if interaction.capture.take().is_some() {
            interaction.refresh_hover(route.world, frame);
        }
        interaction.stick.disarm();
        return true;
    }
    (geometry.is_some() && interaction.route_pointer(&mut route, slot, kind))
        || (geometry.is_some() && interaction.route_navigation(&mut route, kind))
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
