//! Apple GameController input owned by the application main thread.

use std::{
    cell::RefCell,
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{self, NonNull},
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use nara_app::RuntimeCloseProgress;
use objc2::{
    MainThreadMarker,
    rc::{Retained, autoreleasepool},
    runtime::{Bool, NSObjectProtocol, ProtocolObject},
    sel,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSNotificationName, NSOperationQueue,
};
use objc2_game_controller::{
    GCController, GCControllerAxisInput, GCControllerButtonInput,
    GCControllerDidConnectNotification, GCControllerDidDisconnectNotification, GCDevice,
    GCExtendedGamepad,
};

use super::{BackendEvent, DeviceInfo, GamepadDevice, GamepadPlugin, rumble::Pulse, warn};
use crate::{AxisValue, ButtonTransitionPhase, GamepadAxis, GamepadButton, GamepadInputKind};

mod haptics;
use haptics::{Haptics, merge_stop_progress};

pub(super) type DeviceId = u64;

// Leave room for a full extended profile update even with a one-event poll budget.
const MIN_PENDING_EVENTS: usize = 32;

// GameController exposes one handler slot per element in the process.
static BACKEND_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(super) struct Backend {
    disarm: Option<DisarmGuard>,
    observers: [Option<Observer>; 2],
    session: Rc<RefCell<Session>>,
    callbacks: Arc<Callbacks>,
    _claim: Claim,
}

impl Backend {
    pub(super) fn open(config: GamepadPlugin) -> Result<Self, String> {
        let main = MainThreadMarker::new()
            .ok_or_else(|| "GameController must be opened on the macOS main thread".to_owned())?;
        autoreleasepool(|_| {
            let claim = Claim::acquire()?;
            let session = Rc::new(RefCell::new(Session {
                devices: Vec::new(),
                events: Events::new(config.max_events_per_frame.max(MIN_PENDING_EVENTS)),
                next_id: 1,
                max_devices: config.max_devices,
                force_feedback: config.force_feedback(),
                capacity_exceeded: false,
                capacity_warned: false,
            }));
            let callbacks = Arc::new(Callbacks {
                target: Mutex::new(Some(MainThreadBound::new(Rc::downgrade(&session), main))),
                rescan: AtomicBool::new(false),
            });
            // Give each observer to the backend as soon as it is registered so a panic
            // during the second registration still disarms the first before removing it.
            let mut backend = Self {
                disarm: Some(DisarmGuard(Arc::clone(&callbacks))),
                observers: [None, None],
                session,
                callbacks,
                _claim: claim,
            };
            catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: These immutable names belong to the linked GameController framework.
                let (connect, disconnect) = unsafe {
                    (
                        GCControllerDidConnectNotification,
                        GCControllerDidDisconnectNotification,
                    )
                };
                backend.observers[0] =
                    Some(Observer::new(connect, Arc::clone(&backend.callbacks), true));
                backend.observers[1] = Some(Observer::new(
                    disconnect,
                    Arc::clone(&backend.callbacks),
                    false,
                ));
                let mut session = backend.session.borrow_mut();
                session.scan(&backend.callbacks, false);
                let Session {
                    devices, events, ..
                } = &mut *session;
                events.seed_inventory(devices.iter().map(|device| device.state.info.id));
            }))
            .map_err(|_| "GameController panicked during initialization".to_owned())?;
            Ok(backend)
        })
    }

    pub(super) fn connected(&self) -> impl Iterator<Item = DeviceInfo> + '_ {
        let inventory: Vec<_> = self
            .session
            .borrow()
            .devices
            .iter()
            .map(|device| device.state.info.clone())
            .collect();
        inventory.into_iter()
    }

    pub(super) fn collect(&mut self, pending: &mut super::dispatcher::Dispatcher, budget: usize) {
        // Filtered native events consume raw work only, never a delivery slot.
        pending.collect_from(budget.max(256), || self.next_event());
    }
    fn next_event(&mut self) -> Option<BackendEvent> {
        let mut session = self.session.borrow_mut();
        let rescan = self.callbacks.rescan.swap(false, Ordering::Relaxed);
        if rescan || (session.capacity_exceeded && session.devices.len() < session.max_devices) {
            session.scan(&self.callbacks, rescan);
        }
        let Session {
            devices, events, ..
        } = &mut *session;
        events.next(devices.iter().map(|device| &device.state))
    }

    pub(super) fn finish_poll(&mut self) {}

    pub(super) fn update_rumble(&mut self, device: &GamepadDevice, pulse: Option<Pulse>) {
        if let Some(haptics) = self.session.borrow_mut().haptics(device.native) {
            haptics.update(pulse);
        }
    }

    pub(super) fn stop_rumble(&mut self, device: &GamepadDevice) {
        if let Some(haptics) = self.session.borrow_mut().haptics(device.native) {
            haptics.stop();
        }
    }

    pub(super) fn begin_stop_output(&mut self) {
        // Keep even disconnecting devices owned by this close until their haptic stop settles.
        drop(self.disarm.take());
    }

    pub(super) fn poll_stop_output(&mut self) -> RuntimeCloseProgress {
        self.session
            .borrow_mut()
            .devices
            .iter_mut()
            .filter_map(|device| device.haptics.as_mut())
            .map(Haptics::stop)
            .fold(RuntimeCloseProgress::Complete, merge_stop_progress)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            drop(self.disarm.take());
            drop(std::mem::take(&mut self.observers));
            self.session.borrow_mut().devices.clear();
        });
    }
}

struct DisarmGuard(Arc<Callbacks>);

impl Drop for DisarmGuard {
    fn drop(&mut self) {
        // Disarm before Foundation releases the blocks and before Device drops its handlers.
        // A block released later on another thread then holds no main-thread-owned value.
        let target = self.0.target().take();
        drop(target);
    }
}

struct Claim;

impl Claim {
    fn acquire() -> Result<Self, String> {
        if BACKEND_ACTIVE.swap(true, Ordering::Acquire) {
            return Err("a macOS GameController backend is already active".into());
        }
        Ok(Self)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        BACKEND_ACTIVE.store(false, Ordering::Release);
    }
}

type CallbackTarget = MainThreadBound<Weak<RefCell<Session>>>;

struct Callbacks {
    target: Mutex<Option<CallbackTarget>>,
    rescan: AtomicBool,
}

impl Callbacks {
    fn target(&self) -> MutexGuard<'_, Option<CallbackTarget>> {
        self.target.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, action: impl FnOnce(&mut Session)) {
        let Some(main) = MainThreadMarker::new() else {
            self.rescan.store(true, Ordering::Relaxed);
            return;
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let session = self
                .target()
                .as_ref()
                .and_then(|target| target.get(main).upgrade());
            if let Some(session) = session {
                if let Ok(mut session) = session.try_borrow_mut() {
                    action(&mut session);
                } else {
                    self.rescan.store(true, Ordering::Relaxed);
                }
            }
        }));
        if result.is_err() {
            self.rescan.store(true, Ordering::Relaxed);
        }
    }
}

struct Observer {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl Observer {
    fn new(name: &NSNotificationName, callbacks: Arc<Callbacks>, connected: bool) -> Self {
        let center = NSNotificationCenter::defaultCenter();
        let queue = NSOperationQueue::mainQueue();
        let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
            callbacks.run(|session| {
                // SAFETY: Foundation keeps the notification alive for this invocation.
                let notification = unsafe { notification.as_ref() };
                let Some(controller) = notification.object().and_then(|obj| obj.downcast().ok())
                else {
                    return;
                };
                if connected {
                    session.connect(controller, &callbacks);
                } else {
                    session.disconnect(&controller);
                }
            });
        });
        // SAFETY: The block holds sendable state and Foundation delivers it to the main queue.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(name),
                None,
                Some(&queue),
                &block,
            )
        };
        Self { center, token }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: This token was registered at this center and is still retained.
        unsafe { self.center.removeObserver(self.token.as_ref()) };
    }
}

struct Session {
    devices: Vec<Device>,
    events: Events,
    next_id: DeviceId,
    max_devices: usize,
    force_feedback: bool,
    capacity_exceeded: bool,
    capacity_warned: bool,
}

impl Session {
    fn scan(&mut self, callbacks: &Arc<Callbacks>, reconcile: bool) {
        autoreleasepool(|_| {
            // SAFETY: The backend and notification work run on the application main thread.
            let controllers = unsafe { GCController::controllers() };
            if reconcile {
                self.events.loss = QueueLoss::Edges;
                self.devices.retain_mut(|device| {
                    let exists = controllers
                        .iter()
                        .any(|controller| device.is_native(&controller));
                    if exists {
                        device.state.input = device.inputs.snapshot();
                    }
                    exists
                });
            }
            self.capacity_exceeded = false;
            for controller in controllers.iter() {
                self.connect(controller, callbacks);
                if self.capacity_exceeded {
                    break;
                }
            }
        });
    }

    fn connect(&mut self, native: Retained<GCController>, callbacks: &Arc<Callbacks>) {
        if self.devices.iter().any(|device| device.is_native(&native)) {
            return;
        }
        // SAFETY: The controller is retained and queried on the main thread.
        let Some(profile) = (unsafe { native.extendedGamepad() }) else {
            return;
        };
        if self.devices.len() >= self.max_devices {
            self.capacity_exceeded = true;
            if !std::mem::replace(&mut self.capacity_warned, true) {
                warn(format_args!("native gamepad device capacity was exceeded"));
            }
            return;
        }
        let id = self.next_id;
        let Some(next_id) = id.checked_add(1) else {
            return;
        };
        let Some(device) = Device::bind(id, native, &profile, callbacks, self.force_feedback)
        else {
            return;
        };
        self.next_id = next_id;
        self.events
            .push(BackendEvent::Connected(device.state.info.clone()));
        for kind in device.state.input.changes_since(InputState::default()) {
            self.events.push(BackendEvent::Input(id, kind));
        }
        self.devices.push(device);
    }

    fn disconnect(&mut self, native: &GCController) {
        if let Some(index) = self
            .devices
            .iter()
            .position(|device| device.is_native(native))
        {
            let device = self.devices.remove(index);
            self.events
                .push(BackendEvent::Disconnected(device.state.info.id));
        }
    }

    fn input(&mut self, id: DeviceId, kind: GamepadInputKind) {
        // A retained block from a disconnected controller carries the old connection ID.
        if let Some(device) = self
            .devices
            .iter_mut()
            .find(|device| device.state.info.id == id)
            && device.state.input.apply(kind)
        {
            self.events.push(BackendEvent::Input(id, kind));
        }
    }

    fn haptics(&mut self, id: DeviceId) -> Option<&mut Haptics> {
        self.devices
            .iter_mut()
            .find(|device| device.state.info.id == id)?
            .haptics
            .as_mut()
    }
}

struct DeviceState {
    info: DeviceInfo,
    input: InputState,
}

#[derive(Clone, Copy, Default)]
struct InputState {
    pressed: u32,
    axes: [AxisValue; GamepadAxis::DPadY.code() as usize + 1],
}

impl InputState {
    fn apply(&mut self, kind: GamepadInputKind) -> bool {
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

    fn changes_since(self, previous: Self) -> impl Iterator<Item = GamepadInputKind> {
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

#[derive(PartialEq, Eq)]
enum QueueLoss {
    None,
    Axes,
    Edges,
}

struct Events {
    pending: VecDeque<BackendEvent>,
    recovery: VecDeque<BackendEvent>,
    reported: Vec<(DeviceId, InputState)>,
    limit: usize,
    loss: QueueLoss,
}

impl Events {
    fn new(limit: usize) -> Self {
        Self {
            pending: VecDeque::with_capacity(limit),
            recovery: VecDeque::new(),
            reported: Vec::new(),
            limit,
            loss: QueueLoss::None,
        }
    }

    fn seed_inventory(&mut self, ids: impl Iterator<Item = DeviceId>) {
        // The input plugin registers this inventory before its first poll.
        self.reported
            .extend(ids.map(|id| (id, InputState::default())));
        self.pending
            .retain(|event| !matches!(event, BackendEvent::Connected(_)));
    }

    fn push(&mut self, event: BackendEvent) {
        if self.loss == QueueLoss::Edges {
            return;
        }
        if self.loss == QueueLoss::None && self.pending.len() == self.limit {
            // Coalesce the analog backlog into its eventual state. Free capacity for button
            // and connection edges without changing their relative order.
            self.pending.retain(|event| !is_axis_event(event));
            self.loss = QueueLoss::Axes;
        }
        if self.loss == QueueLoss::Axes && is_axis_event(&event) {
            return;
        }
        if self.pending.len() == self.limit {
            // Pause the FIFO until reconciliation so later edges cannot overtake a lost edge.
            self.loss = QueueLoss::Edges;
            return;
        }
        self.pending.push_back(event);
    }

    fn next<'a>(
        &mut self,
        devices: impl Iterator<Item = &'a DeviceState> + Clone,
    ) -> Option<BackendEvent> {
        if self.loss != QueueLoss::None && self.recovery.is_empty() {
            self.recover(devices);
        }
        let event = self
            .recovery
            .pop_front()
            .or_else(|| self.pending.pop_front())?;
        track_event(&mut self.reported, &event);
        Some(event)
    }

    fn recover<'a>(&mut self, devices: impl Iterator<Item = &'a DeviceState> + Clone) {
        self.loss = QueueLoss::None;
        // Freeze the current FIFO so later callbacks can collect while this batch drains.
        // Reconcile against the state the retained events will leave behind.
        std::mem::swap(&mut self.pending, &mut self.recovery);
        let mut predicted = self.reported.clone();
        for event in &self.recovery {
            track_event(&mut predicted, event);
        }
        for &(id, _) in &predicted {
            if !devices.clone().any(|device| device.info.id == id) {
                self.recovery.push_back(BackendEvent::Disconnected(id));
            }
        }
        for device in devices {
            let id = device.info.id;
            let previous = match predicted.iter().find(|(reported, _)| *reported == id) {
                Some((_, input)) => *input,
                None => {
                    self.recovery
                        .push_back(BackendEvent::Connected(device.info.clone()));
                    InputState::default()
                }
            };
            self.recovery.extend(
                device
                    .input
                    .changes_since(previous)
                    .map(|kind| BackendEvent::Input(id, kind)),
            );
        }
    }
}

fn track_event(reported: &mut Vec<(DeviceId, InputState)>, event: &BackendEvent) {
    match event {
        BackendEvent::Connected(info) => reported.push((info.id, InputState::default())),
        BackendEvent::Disconnected(id) => reported.retain(|(connected, _)| connected != id),
        BackendEvent::Input(id, kind) => {
            if let Some((_, input)) = reported.iter_mut().find(|(connected, _)| connected == id) {
                input.apply(*kind);
            }
        }
    }
}

fn is_axis_event(event: &BackendEvent) -> bool {
    matches!(event, BackendEvent::Input(_, GamepadInputKind::Axis { .. }))
}

struct Device {
    state: DeviceState,
    haptics: Option<Haptics>,
    native: Retained<GCController>,
    inputs: Inputs,
}

impl Device {
    fn bind(
        id: DeviceId,
        native: Retained<GCController>,
        profile: &GCExtendedGamepad,
        callbacks: &Arc<Callbacks>,
        force_feedback: bool,
    ) -> Option<Self> {
        // SAFETY: The retained controller supported this selector and is queried on the main thread.
        if native.respondsToSelector(sel!(handlerQueue))
            && !ptr::eq(&*unsafe { native.handlerQueue() }, DispatchQueue::main())
        {
            return None;
        }
        let inputs = Inputs::new(profile);
        if inputs.has_handlers() {
            return None;
        }
        // SAFETY: This retained controller is being configured on the main thread.
        let name: String = unsafe { native.vendorName() }
            .map(|name| name.to_string().chars().take(128).collect())
            .unwrap_or_else(|| "Game Controller".into());
        let layout = if native.respondsToSelector(sel!(productCategory)) {
            // SAFETY: The retained controller supports this selector and is queried on the main thread.
            let category = unsafe { native.productCategory() };
            super::GamepadLayout::from_name_and_vendor(&category.to_string(), None)
        } else {
            super::GamepadLayout::Generic
        };
        let layout = if layout == super::GamepadLayout::Generic {
            super::GamepadLayout::from_name_and_vendor(&name, None)
        } else {
            layout
        };
        let haptics = if force_feedback {
            Haptics::discover(&native)
        } else {
            None
        };
        let mut device = Self {
            state: DeviceState {
                info: DeviceInfo {
                    id,
                    name,
                    layout,
                    supports_rumble: haptics.is_some(),
                    hardware_deadzones: [0.0; 4],
                },
                input: InputState::default(),
            },
            haptics,
            native,
            inputs,
        };
        device.inputs.bind(id, callbacks);
        device.state.input = device.inputs.snapshot();
        Some(device)
    }

    fn is_native(&self, native: &GCController) -> bool {
        ptr::eq(&*self.native, native)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.inputs.detach();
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

struct Inputs {
    buttons: Vec<(GamepadButton, Button)>,
    triggers: [(GamepadAxis, Button); 2],
    axes: [(GamepadAxis, Axis); 4],
}

impl Inputs {
    fn new(profile: &GCExtendedGamepad) -> Self {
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
                ],
            }
        }
    }

    fn has_handlers(&self) -> bool {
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

    fn bind(&mut self, id: DeviceId, callbacks: &Arc<Callbacks>) {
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

    fn detach(&self) {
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

    fn snapshot(&self) -> InputState {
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

fn button_event(button: GamepadButton, pressed: bool) -> GamepadInputKind {
    GamepadInputKind::Button {
        button,
        phase: if pressed {
            ButtonTransitionPhase::Pressed
        } else {
            ButtonTransitionPhase::Released
        },
    }
}

fn axis_event(axis: GamepadAxis, value: f32) -> GamepadInputKind {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: DeviceId) -> DeviceState {
        DeviceState {
            info: DeviceInfo {
                id,
                name: "Controller".into(),
                layout: crate::GamepadLayout::Generic,
                supports_rumble: false,
                hardware_deadzones: [0.0; 4],
            },
            input: InputState::default(),
        }
    }

    #[test]
    fn a_short_press_keeps_both_edges_in_fifo_order() {
        let mut events = Events::new(2);
        let devices = [device(1)];
        events.seed_inventory([1].into_iter());
        let press = button_event(GamepadButton::South, true);
        let release = button_event(GamepadButton::South, false);
        events.push(BackendEvent::Input(1, press));
        events.push(BackendEvent::Input(1, release));

        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
        );
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
        );
        assert!(events.next(devices.iter()).is_none());
    }

    #[test]
    fn overflow_recovers_a_lost_disconnect_and_connect_in_order() {
        let mut events = Events::new(1);
        events.seed_inventory([1].into_iter());
        let mut devices = [device(2)];
        let press = button_event(GamepadButton::South, true);
        devices[0].input.apply(press);
        events.push(BackendEvent::Input(1, press));
        events.push(BackendEvent::Disconnected(1));
        events.push(BackendEvent::Connected(devices[0].info.clone()));
        events.push(BackendEvent::Input(2, press));

        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
        );
        assert!(matches!(
            events.next(devices.iter()),
            Some(BackendEvent::Disconnected(1))
        ));
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Connected(info)) if info.id == 2)
        );
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(2, kind)) if kind == press)
        );
        assert!(events.next(devices.iter()).is_none());
    }

    #[test]
    fn axis_overflow_keeps_a_short_press_queued_in_order() {
        let mut events = Events::new(4);
        let mut devices = [device(1)];
        events.seed_inventory([1].into_iter());
        let final_axis = axis_event(GamepadAxis::LeftStickX, 0.4);
        for value in [0.1, 0.2, 0.3, 0.4] {
            let sample = axis_event(GamepadAxis::LeftStickX, value);
            devices[0].input.apply(sample);
            events.push(BackendEvent::Input(1, sample));
        }
        let press = button_event(GamepadButton::South, true);
        let release = button_event(GamepadButton::South, false);
        events.push(BackendEvent::Input(1, press));
        events.push(BackendEvent::Input(1, release));

        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
        );
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
        );
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == final_axis)
        );
        assert!(events.next(devices.iter()).is_none());
    }

    #[test]
    fn axis_recovery_delivers_neutral_before_edges_from_later_polls() {
        let mut events = Events::new(2);
        let mut devices = [device(1)];
        events.seed_inventory([1].into_iter());
        let moving = axis_event(GamepadAxis::LeftStickX, 1.0);
        devices[0].input.apply(moving);
        events.push(BackendEvent::Input(1, moving));
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == moving)
        );

        let press = button_event(GamepadButton::South, true);
        let release = button_event(GamepadButton::South, false);
        devices[0].input.apply(press);
        events.push(BackendEvent::Input(1, press));
        for value in [0.75, 0.5, 0.0] {
            let sample = axis_event(GamepadAxis::LeftStickX, value);
            devices[0].input.apply(sample);
            events.push(BackendEvent::Input(1, sample));
        }
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
        );

        devices[0].input.apply(release);
        events.push(BackendEvent::Input(1, release));
        let neutral = axis_event(GamepadAxis::LeftStickX, 0.0);
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == neutral)
        );
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
        );
        assert!(events.next(devices.iter()).is_none());
    }

    #[test]
    fn short_press_after_an_overflow_poll_keeps_both_edges() {
        let mut events = Events::new(2);
        let mut devices = [device(1)];
        events.seed_inventory([1].into_iter());
        let press = button_event(GamepadButton::South, true);
        let release = button_event(GamepadButton::South, false);
        for kind in [press, release, press] {
            devices[0].input.apply(kind);
            events.push(BackendEvent::Input(1, kind));
        }
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
        );

        let later_press = button_event(GamepadButton::East, true);
        let later_release = button_event(GamepadButton::East, false);
        for kind in [later_press, later_release] {
            devices[0].input.apply(kind);
            events.push(BackendEvent::Input(1, kind));
        }
        for expected in [release, press, later_press, later_release] {
            assert!(
                matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == expected)
            );
        }
        assert!(events.next(devices.iter()).is_none());
    }

    #[test]
    fn recovery_keeps_held_buttons_and_delivers_releases_and_neutral_axes() {
        let mut events = Events::new(4);
        let mut devices = [device(1)];
        events.seed_inventory([1].into_iter());
        for kind in [
            button_event(GamepadButton::South, true),
            button_event(GamepadButton::East, true),
            axis_event(GamepadAxis::LeftStickX, 0.75),
        ] {
            devices[0].input.apply(kind);
            events.push(BackendEvent::Input(1, kind));
            assert!(
                matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, observed)) if observed == kind)
            );
        }

        let release = button_event(GamepadButton::East, false);
        let neutral = axis_event(GamepadAxis::LeftStickX, 0.0);
        devices[0].input.apply(release);
        devices[0].input.apply(neutral);
        events.loss = QueueLoss::Edges;
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
        );

        let press = button_event(GamepadButton::East, true);
        devices[0].input.apply(press);
        events.push(BackendEvent::Input(1, press));
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == neutral)
        );
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
        );
        assert!(events.next(devices.iter()).is_none());
    }
}
