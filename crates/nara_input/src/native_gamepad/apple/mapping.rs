use super::*;

#[derive(Clone, Copy, Default)]
pub(super) struct InputState {
    pressed: u32,
    axes: [AxisValue; GamepadAxis::DPadY.code() as usize + 1],
}

impl InputState {
    pub(super) fn apply(&mut self, kind: GamepadInputKind) -> bool {
        match kind {
            GamepadInputKind::Button { button, phase } => {
                let mask = 1 << button.code();
                let was_pressed = self.pressed & mask != 0;
                let pressed = phase == ButtonTransitionPhase::Pressed;
                if pressed {
                    self.pressed |= mask;
                } else {
                    self.pressed &= !mask;
                }
                pressed != was_pressed
            }
            GamepadInputKind::Axis { axis, value } => {
                std::mem::replace(&mut self.axes[axis.code() as usize], value) != value
            }
            GamepadInputKind::Connected | GamepadInputKind::Disconnected => false,
        }
    }

    pub(super) fn changes_since(self, previous: Self) -> impl Iterator<Item = GamepadInputKind> {
        let changed_buttons = self.pressed ^ previous.pressed;
        let buttons = (0..=GamepadButton::Z.code())
            .filter(move |code| changed_buttons & (1 << code) != 0)
            .filter_map(GamepadButton::from_code)
            .map(move |button| button_event(button, self.pressed & (1 << button.code()) != 0));
        let axes = self
            .axes
            .into_iter()
            .zip(previous.axes)
            .enumerate()
            .filter(|(_, (value, old))| value != old)
            .filter_map(|(code, (value, _))| {
                let axis = GamepadAxis::from_code(code as u16)?;
                Some(GamepadInputKind::Axis { axis, value })
            });
        buttons.chain(axes)
    }
}

struct Element<T, F: ?Sized> {
    input: Retained<T>,
    handler: Option<RcBlock<F>>,
}

impl<T, F: ?Sized> From<Retained<T>> for Element<T, F> {
    fn from(input: Retained<T>) -> Self {
        Self {
            input,
            handler: None,
        }
    }
}

type Button = Element<GCControllerButtonInput, dyn Fn(NonNull<GCControllerButtonInput>, f32, Bool)>;
type Axis = Element<GCControllerAxisInput, dyn Fn(NonNull<GCControllerAxisInput>, f32)>;

pub(super) struct Inputs {
    buttons: Vec<(GamepadButton, Button)>,
    triggers: [(GamepadAxis, Button); 2],
    axes: [(GamepadAxis, Axis); 6],
}

impl Inputs {
    pub(super) fn new(profile: &GCExtendedGamepad) -> Self {
        use GamepadAxis as Axis;
        use GamepadButton as Button;

        // SAFETY: This retained extended profile is read on the main thread. Optional selectors
        // are tested before use because they were added after the original extended profile.
        unsafe {
            let left_trigger = profile.leftTrigger();
            let right_trigger = profile.rightTrigger();
            let left_stick = profile.leftThumbstick();
            let right_stick = profile.rightThumbstick();
            let dpad = profile.dpad();
            let mut buttons = vec![
                (Button::South, profile.buttonA().into()),
                (Button::East, profile.buttonB().into()),
                (Button::West, profile.buttonX().into()),
                (Button::North, profile.buttonY().into()),
                (Button::LeftShoulder, profile.leftShoulder().into()),
                (Button::RightShoulder, profile.rightShoulder().into()),
                (Button::LeftTrigger, left_trigger.clone().into()),
                (Button::RightTrigger, right_trigger.clone().into()),
                (Button::DPadUp, dpad.up().into()),
                (Button::DPadDown, dpad.down().into()),
                (Button::DPadLeft, dpad.left().into()),
                (Button::DPadRight, dpad.right().into()),
            ];
            if profile.respondsToSelector(sel!(buttonMenu)) {
                buttons.push((Button::Start, profile.buttonMenu().into()));
            }
            if profile.respondsToSelector(sel!(buttonOptions))
                && let Some(input) = profile.buttonOptions()
            {
                buttons.push((Button::Select, input.into()));
            }
            if profile.respondsToSelector(sel!(buttonHome))
                && let Some(input) = profile.buttonHome()
            {
                buttons.push((Button::Mode, input.into()));
            }
            if profile.respondsToSelector(sel!(leftThumbstickButton))
                && let Some(input) = profile.leftThumbstickButton()
            {
                buttons.push((Button::LeftThumb, input.into()));
            }
            if profile.respondsToSelector(sel!(rightThumbstickButton))
                && let Some(input) = profile.rightThumbstickButton()
            {
                buttons.push((Button::RightThumb, input.into()));
            }
            Self {
                buttons,
                triggers: [
                    (Axis::LeftZ, left_trigger.into()),
                    (Axis::RightZ, right_trigger.into()),
                ],
                axes: [
                    (Axis::LeftStickX, left_stick.xAxis().into()),
                    (Axis::LeftStickY, left_stick.yAxis().into()),
                    (Axis::RightStickX, right_stick.xAxis().into()),
                    (Axis::RightStickY, right_stick.yAxis().into()),
                    (Axis::DPadX, dpad.xAxis().into()),
                    (Axis::DPadY, dpad.yAxis().into()),
                ],
            }
        }
    }

    pub(super) fn has_handlers(&self) -> bool {
        // SAFETY: These elements are retained. Only the presence of the handler is read.
        unsafe {
            self.buttons
                .iter()
                .any(|(_, element)| !element.input.pressedChangedHandler().is_null())
                || self
                    .triggers
                    .iter()
                    .any(|(_, element)| !element.input.valueChangedHandler().is_null())
                || self
                    .axes
                    .iter()
                    .any(|(_, element)| !element.input.valueChangedHandler().is_null())
        }
    }

    pub(super) fn bind(&mut self, id: DeviceId, callbacks: &Arc<Callbacks>) {
        for (button, element) in &mut self.buttons {
            let button = *button;
            let callbacks = Arc::clone(callbacks);
            let block = RcBlock::new(
                move |_: NonNull<GCControllerButtonInput>, _: f32, pressed: Bool| {
                    callbacks
                        .run(|session| session.input(id, button_event(button, pressed.as_bool())));
                },
            );
            // SAFETY: GameController copies the valid block and calls it on the handler queue.
            unsafe {
                element
                    .input
                    .setPressedChangedHandler(RcBlock::as_ptr(&block))
            };
            element.handler = Some(block);
        }
        for (axis, element) in &mut self.triggers {
            let axis = *axis;
            let callbacks = Arc::clone(callbacks);
            let block = RcBlock::new(
                move |_: NonNull<GCControllerButtonInput>, value: f32, _: Bool| {
                    callbacks.run(|session| session.input(id, axis_event(axis, value)));
                },
            );
            // SAFETY: GameController copies the valid block and calls it on the handler queue.
            unsafe {
                element
                    .input
                    .setValueChangedHandler(RcBlock::as_ptr(&block))
            };
            element.handler = Some(block);
        }
        for (axis, element) in &mut self.axes {
            let axis = *axis;
            let callbacks = Arc::clone(callbacks);
            let block = RcBlock::new(move |_: NonNull<GCControllerAxisInput>, value: f32| {
                callbacks.run(|session| session.input(id, axis_event(axis, value)));
            });
            // SAFETY: GameController copies the valid block and calls it on the handler queue.
            unsafe {
                element
                    .input
                    .setValueChangedHandler(RcBlock::as_ptr(&block))
            };
            element.handler = Some(block);
        }
    }

    pub(super) fn detach(&self) {
        // SAFETY: Passing null removes the handlers from the retained elements on the main thread.
        unsafe {
            for (_, element) in &self.buttons {
                if let Some(handler) = &element.handler
                    && element.input.pressedChangedHandler() == RcBlock::as_ptr(handler)
                {
                    element.input.setPressedChangedHandler(ptr::null_mut());
                }
            }
            for (_, element) in &self.triggers {
                if let Some(handler) = &element.handler
                    && element.input.valueChangedHandler() == RcBlock::as_ptr(handler)
                {
                    element.input.setValueChangedHandler(ptr::null_mut());
                }
            }
            for (_, element) in &self.axes {
                if let Some(handler) = &element.handler
                    && element.input.valueChangedHandler() == RcBlock::as_ptr(handler)
                {
                    element.input.setValueChangedHandler(ptr::null_mut());
                }
            }
        }
    }

    pub(super) fn snapshot(&self) -> InputState {
        let mut snapshot = InputState::default();
        // SAFETY: The retained elements are sampled on the main thread.
        unsafe {
            for (button, input) in &self.buttons {
                snapshot.apply(button_event(*button, input.input.isPressed()));
            }
            for (axis, input) in &self.triggers {
                snapshot.apply(axis_event(*axis, input.input.value()));
            }
            for (axis, input) in &self.axes {
                snapshot.apply(axis_event(*axis, input.input.value()));
            }
        }
        snapshot
    }
}

pub(super) fn button_event(button: GamepadButton, pressed: bool) -> GamepadInputKind {
    GamepadInputKind::Button {
        button,
        phase: if pressed {
            ButtonTransitionPhase::Pressed
        } else {
            ButtonTransitionPhase::Released
        },
    }
}

pub(super) fn axis_event(axis: GamepadAxis, value: f32) -> GamepadInputKind {
    let min = match axis {
        GamepadAxis::LeftZ | GamepadAxis::RightZ => 0.0,
        _ => -1.0,
    };
    let value = if value.is_finite() {
        AxisValue::new(value.clamp(min, 1.0)).unwrap_or(AxisValue::ZERO)
    } else {
        AxisValue::ZERO
    };
    GamepadInputKind::Axis { axis, value }
}
