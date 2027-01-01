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
mod mapping;
use haptics::{Haptics, merge_stop_progress};
use mapping::{InputState, Inputs};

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

    pub(super) fn snapshot(&self, id: DeviceId) -> impl Iterator<Item = GamepadInputKind> {
        // Initial inputs are still queued. Only restore state already reported by the backend.
        let input = self
            .session
            .borrow()
            .events
            .reported
            .iter()
            .find(|(device, _)| *device == id)
            .map(|(_, input)| *input)
            .unwrap_or_default();
        input.changes_since(InputState::default())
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

#[cfg(test)]
mod tests;
