//! Platform gamepads and their input routes.

use std::{
    cell::RefCell,
    fmt,
    io::{self, Write},
    rc::Rc,
    sync::Arc,
};

use nara_app::{
    App, CoreStage, FrameIntent, FrameIntentSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RuntimeCloseContext, RuntimeCloseParticipant,
    RuntimeCloseParticipantError, RuntimeCloseParticipantId, RuntimeCloseProgress,
    RuntimeFaultDetail, StartupStage,
};
use nara_ecs::{Messages, NonSendMut, ResMut, error::BevyError, schedule::IntoScheduleConfigs};

use crate::{
    GamepadInputKind, GamepadLayout, INPUT_PLUGIN_ID, InputEdge, InputEdgeKind, InputSeatId,
    InputSet, InputWindowId, plugin::needs_input_projection,
};
use {crate::plugin::clear_frame, nara_app::FrameCleanup};

#[cfg(target_os = "macos")]
mod apple;
#[cfg(any(windows, target_os = "linux"))]
mod controls;
mod devices;
mod dispatcher;
#[cfg(any(windows, target_os = "linux"))]
mod gilrs;
mod rumble;
#[cfg(any(test, target_arch = "wasm32"))]
mod sampling;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(target_os = "macos")]
use apple::{Backend, DeviceId};
use devices::InventoryState;
pub use devices::{
    GamepadAssignmentError, GamepadDevice, GamepadDeviceToken, GamepadDevices, GamepadRoute,
};
#[cfg(any(windows, target_os = "linux"))]
use gilrs::{Backend, DeviceId};
#[cfg(target_arch = "wasm32")]
use web::{Backend, DeviceId};

pub const GAMEPAD_PLUGIN_ID: PluginId = PluginId::new("nara.gamepad");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(GAMEPAD_PLUGIN_ID, PluginCategory::Input)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
        .requires_plugins(&[INPUT_PLUGIN_ID]);
const MAX_DEVICES: usize = 64;
const PRIMARY_ROUTE: GamepadRoute = GamepadRoute::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY);

#[cfg_attr(target_os = "macos", derive(Clone))]
struct DeviceInfo {
    id: DeviceId,
    name: String,
    layout: GamepadLayout,
    supports_rumble: bool,
    hardware_deadzones: [f32; 4],
}

enum BackendEvent {
    Connected(DeviceInfo),
    Disconnected(DeviceId),
    Input(DeviceId, GamepadInputKind),
    #[cfg(any(windows, target_os = "linux"))]
    Skipped,
}

/// Polls platform gamepads before input projection and assigns new connections to the primary seat.
/// The default uses Windows Gaming Input, macOS GameController, or the browser Gamepad API.
/// On Linux, standalone games select process ownership.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct GamepadPlugin {
    pub default_route: Option<GamepadRoute>,
    pub max_devices: usize,
    pub max_events_per_frame: usize,
    #[cfg(not(target_arch = "wasm32"))]
    ownership: BackendOwnership,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy)]
enum BackendOwnership {
    Reusable,
    Process { force_feedback: bool },
}

impl GamepadPlugin {
    /// Configures the reusable backend with a custom initial route.
    #[must_use]
    pub const fn new(default_route: Option<GamepadRoute>) -> Self {
        Self {
            default_route,
            max_devices: 16,
            max_events_per_frame: 256,
            #[cfg(not(target_arch = "wasm32"))]
            ownership: BackendOwnership::Reusable,
        }
    }

    /// Selects the native backend for a standalone Windows, Linux, or macOS application.
    /// The pinned Gilrs force-feedback worker and the Linux evdev worker rely on process exit
    /// for final shutdown. Enable force feedback to request rumble on capable devices.
    /// Gilrs rounds pulses to its 50 ms tick with a minimum of two ticks.
    /// On macOS, compatible GameController devices use CoreHaptics when opted in.
    /// On the web, this selects the same input provider as the default and feature-detects dual rumble.
    #[must_use]
    pub const fn process_owned(force_feedback: bool) -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = force_feedback;
            Self::new(Some(PRIMARY_ROUTE))
        }
        #[cfg(not(target_arch = "wasm32"))]
        Self {
            ownership: BackendOwnership::Process { force_feedback },
            ..Self::new(Some(PRIMARY_ROUTE))
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    const fn force_feedback(self) -> bool {
        matches!(
            self.ownership,
            BackendOwnership::Process {
                force_feedback: true
            }
        )
    }

    fn install(
        self,
        app: &mut App,
        open: impl Fn(Self) -> Result<Backend, String> + Send + Sync + 'static,
    ) -> Result<(), PluginError> {
        if !(1..=MAX_DEVICES).contains(&self.max_devices)
            || !(1..=4096).contains(&self.max_events_per_frame)
        {
            return Err(PluginError::SetupFailed {
                plugin: GAMEPAD_PLUGIN_ID,
                message: "Gamepads require 1..=64 devices and 1..=4096 events per frame".into(),
            });
        }
        let owner = Arc::new(());
        let devices = GamepadDevices {
            owner: Arc::clone(&owner),
            devices: Vec::new(),
            state: InventoryState::Pending,
            capacity_warned: false,
        };
        let native = NativeGamepads(Rc::new(RefCell::new(Native {
            backend: None,
            pending: Default::default(),
            owner,
            next_id: 1,
            config: self,
        })));
        app.register_close_participant(
            RuntimeCloseParticipantId::new("nara.gamepad.native"),
            native.clone(),
        )?;
        app.insert_resource(devices)?;
        app.world_mut()?.insert_non_send(native);
        app.add_systems(
            StartupStage::Platform,
            move |native: NonSendMut<NativeGamepads>, devices: ResMut<GamepadDevices>| {
                initialize_native(native, devices, &open)
            },
        )?
        .add_systems(
            CoreStage::First,
            poll_native
                .in_set(InputSet::ProjectInput)
                .after(crate::haptics::begin)
                .before(crate::physical::project_input)
                .run_if(needs_input_projection),
        )?
        .add_systems(
            FrameIntent,
            poll_native
                .in_set(FrameIntentSet::Prepare)
                .in_set(InputSet::ProjectInput)
                .after(crate::haptics::begin)
                .before(crate::physical::project_input)
                .run_if(needs_input_projection),
        )?;
        #[cfg(not(target_arch = "wasm32"))]
        let enable = self.force_feedback();
        #[cfg(target_arch = "wasm32")]
        let enable = true;
        if enable {
            app.add_systems(
                FrameCleanup,
                (
                    rumble::apply_native_rumble
                        .after(crate::haptics::fence_tick)
                        .before(crate::haptics::finish),
                    rumble::dispatch.after(crate::haptics::finish),
                )
                    .before(clear_frame),
            )?;
        }
        Ok(())
    }
}

impl Default for GamepadPlugin {
    fn default() -> Self {
        Self::new(Some(PRIMARY_ROUTE))
    }
}

impl Plugin for GamepadPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        self.install(app, Backend::open)
    }
}

struct Native {
    backend: Option<Backend>,
    pending: dispatcher::Dispatcher,
    owner: Arc<()>,
    next_id: u64,
    config: GamepadPlugin,
}

impl Native {
    fn poll_stop_output(&mut self) -> RuntimeCloseProgress {
        #[cfg(not(target_arch = "wasm32"))]
        let progress = self
            .backend
            .as_mut()
            .map_or(RuntimeCloseProgress::Complete, Backend::poll_stop_output);
        #[cfg(target_arch = "wasm32")]
        let progress = RuntimeCloseProgress::Complete;
        if progress != RuntimeCloseProgress::Pending {
            drop(self.backend.take());
        }
        progress
    }
}

#[derive(Clone)]
struct NativeGamepads(Rc<RefCell<Native>>);

fn initialize_native(
    native: NonSendMut<NativeGamepads>,
    mut devices: ResMut<GamepadDevices>,
    open: impl FnOnce(GamepadPlugin) -> Result<Backend, String>,
) -> Result<(), BevyError> {
    let Native {
        backend,
        owner,
        config,
        next_id,
        ..
    } = &mut *native.0.borrow_mut();
    if !Arc::ptr_eq(owner, &devices.owner) {
        return Err(fault("Native gamepad inventory was replaced"));
    }
    if devices.state != InventoryState::Pending {
        return Ok(());
    }
    match open(*config) {
        Ok(opened) => {
            for info in opened.connected().take(config.max_devices + 1) {
                admit_device(&mut devices, config, next_id, info, |id| {
                    opened.snapshot(id)
                })
                .map_err(fault)?;
            }
            *backend = Some(opened);
            devices.state = InventoryState::Active;
        }
        Err(error) => {
            devices.state = InventoryState::Unavailable;
            warn(format_args!("native gamepad input unavailable: {error}"));
        }
    }
    Ok(())
}

fn warn(message: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "nara_input: warning: {message}");
}

fn fault(summary: &'static str) -> BevyError {
    RuntimeFaultDetail::new("gamepad.input", summary, "nara_input")
        .expect("static gamepad fault metadata is valid")
        .into_bevy_error()
}

// Enumeration and promotion must restore controls already held at admission.
// Live connection edges are followed by their own ordered input events.
fn admit_device<I: IntoIterator<Item = GamepadInputKind>>(
    devices: &mut GamepadDevices,
    config: &GamepadPlugin,
    next_id: &mut u64,
    info: DeviceInfo,
    snapshot: impl FnOnce(DeviceId) -> I,
) -> Result<Option<usize>, &'static str> {
    if let Some(index) = devices
        .devices
        .iter()
        .position(|device| device.native == info.id)
    {
        return Ok(Some(index));
    }
    if devices.devices.len() >= config.max_devices {
        if !std::mem::replace(&mut devices.capacity_warned, true) {
            warn(format_args!("native gamepad device capacity was exceeded"));
        }
        return Ok(None);
    }
    let serial = *next_id;
    *next_id = next_id
        .checked_add(1)
        .ok_or("Native gamepad connection ID was exhausted")?;
    let mut device = GamepadDevice {
        token: GamepadDeviceToken {
            owner: Arc::clone(&devices.owner),
            serial,
        },
        name: info.name,
        layout: info.layout,
        route: config.default_route,
        emitted_route: None,
        pending_stop: Default::default(),
        native: info.id,
        active: Vec::new(),
        supports_rumble: info.supports_rumble,
        hardware_deadzones: info.hardware_deadzones,
    };
    device.active.extend(snapshot(device.native));
    devices.devices.push(device);
    Ok(Some(devices.devices.len() - 1))
}

fn send(
    output: &mut Messages<InputEdge>,
    route: GamepadRoute,
    gamepad: u64,
    kind: GamepadInputKind,
) {
    output.write(InputEdge::new(
        route.window,
        route.seat,
        InputEdgeKind::Gamepad { gamepad, kind },
    ));
}

fn announce_route(
    output: &mut Messages<InputEdge>,
    route: GamepadRoute,
    gamepad: u64,
    snapshot: impl IntoIterator<Item = GamepadInputKind>,
) {
    send(output, route, gamepad, GamepadInputKind::Connected);
    for kind in snapshot {
        send(output, route, gamepad, kind);
    }
}

fn update_route(
    output: &mut Messages<InputEdge>,
    device: &mut GamepadDevice,
    backend: &mut Backend,
    mixer: &mut crate::HapticsMixer,
) {
    if device.route == device.emitted_route {
        return;
    }
    if let Some(route) = device.emitted_route {
        mixer.disconnect(device.id(), device.id());
        // A logical route change must not retire the physical actuator.
        device.pending_stop.request();
        if device.pending_stop.take_live(mixer.suppressed()) {
            backend.stop_rumble(device);
        }
        send(output, route, device.id(), GamepadInputKind::Disconnected);
    }
    if let Some(route) = device.route {
        announce_route(output, route, device.id(), device.active.iter().copied());
    }
    device.emitted_route = device.route;
}

fn poll_native(
    native: NonSendMut<NativeGamepads>,
    mut devices: ResMut<GamepadDevices>,
    mut output: ResMut<Messages<InputEdge>>,
    mut mixer: ResMut<crate::HapticsMixer>,
) -> Result<(), BevyError> {
    let Native {
        backend,
        pending,
        owner,
        next_id,
        config,
        ..
    } = &mut *native.0.borrow_mut();
    if !Arc::ptr_eq(owner, &devices.owner) {
        return Err(fault("Native gamepad inventory was replaced"));
    }
    let Some(backend) = backend.as_mut() else {
        return Ok(());
    };
    #[cfg(target_arch = "wasm32")]
    backend.begin_poll();
    for device in &mut devices.devices {
        update_route(&mut output, device, backend, &mut mixer);
    }
    backend.collect(pending, config.max_events_per_frame);
    let mut promote_slots = 0usize;
    for _ in 0..config.max_events_per_frame {
        let event = pending.next();
        match event {
            Some(BackendEvent::Connected(info)) => {
                if let Some(index) =
                    admit_device(&mut devices, config, next_id, info, |_| std::iter::empty())
                        .map_err(fault)?
                {
                    update_route(
                        &mut output,
                        &mut devices.devices[index],
                        backend,
                        &mut mixer,
                    );
                }
            }
            Some(BackendEvent::Disconnected(id)) => {
                if let Some(index) = devices
                    .devices
                    .iter()
                    .position(|device| device.native == id)
                {
                    let device = devices.devices.remove(index);
                    mixer.disconnect(device.id(), device.id());
                    if !mixer.suppressed() {
                        backend.stop_rumble(&device);
                    }
                    #[cfg(target_arch = "wasm32")]
                    backend.retire(&device);
                    if let Some(route) = device.emitted_route {
                        send(
                            &mut output,
                            route,
                            device.id(),
                            GamepadInputKind::Disconnected,
                        );
                    }
                    if devices.capacity_warned {
                        promote_slots += 1;
                    }
                }
            }
            Some(BackendEvent::Input(id, kind)) => {
                if let Some(device) = devices
                    .devices
                    .iter_mut()
                    .find(|device| device.native == id)
                {
                    device.observe(kind);
                    if let Some(route) = device.emitted_route {
                        send(&mut output, route, device.id(), kind);
                    }
                }
            }
            #[cfg(any(windows, target_os = "linux"))]
            Some(BackendEvent::Skipped) => (),
            None => break,
        }
    }
    // Defer waiting-device promotion until queued frame events are drained and drop any
    // remaining queued batches for the promoted device so `backend.snapshot(id)` cannot
    // be double-delivered or clobbered by stale pending events.
    for _ in 0..promote_slots {
        let waiting = backend.connected().find(|info| {
            !devices
                .devices
                .iter()
                .any(|device| device.native == info.id)
        });
        let Some(info) = waiting else { break };
        pending.discard(info.id);
        if let Some(index) = admit_device(&mut devices, config, next_id, info, |id| {
            backend.snapshot(id)
        })
        .map_err(fault)?
        {
            update_route(
                &mut output,
                &mut devices.devices[index],
                backend,
                &mut mixer,
            );
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    backend.finish_poll();
    for device in &devices.devices {
        let id = device.id();
        #[cfg(target_arch = "wasm32")]
        let capability = backend.capability(device, !mixer.suppressed());
        if let Some(route) = device.emitted_route {
            #[cfg(not(target_arch = "wasm32"))]
            let capability = if device.supports_rumble() {
                crate::HapticCapability::Available
            } else {
                crate::HapticCapability::Unsupported
            };
            mixer.route_device(id, id, route.seat, capability);
        } else {
            mixer.disconnect(id, id);
        }
    }
    Ok(())
}

impl RuntimeCloseParticipant for NativeGamepads {
    fn begin_close(
        &mut self,
        context: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        let mut native = self.0.borrow_mut();
        if let Ok(Some(mut mixer)) = context.get_resource_mut::<crate::HapticsMixer>() {
            mixer.retire_devices();
        }
        if let Ok(Some(mut devices)) = context.get_resource_mut::<GamepadDevices>()
            && Arc::ptr_eq(&devices.owner, &native.owner)
        {
            devices.devices.clear();
            devices.state = InventoryState::Closed;
        }
        if let Some(backend) = &mut native.backend {
            backend.begin_stop_output();
        }
        Ok(native.poll_stop_output())
    }

    fn poll_close(
        &mut self,
        _context: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        Ok(self.0.borrow_mut().poll_stop_output())
    }
}
