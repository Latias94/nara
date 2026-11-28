//! Native controller polling for desktop games.

use std::{
    cell::RefCell,
    fmt,
    io::{self, Write},
    panic::catch_unwind,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use gilrs::{
    Axis, EventType, Filter, Gamepad, Gilrs, GilrsBuilder,
    ev::filter::{axis_dpad_to_button, deadzone},
};
use nara_app::{
    App, CoreStage, FrameCleanup, FrameIntent, FrameIntentSet, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, RuntimeCloseContext, RuntimeCloseParticipant,
    RuntimeCloseParticipantError, RuntimeCloseParticipantId, RuntimeCloseProgress,
    RuntimeFaultDetail, StartupStage,
};
use nara_ecs::{
    NonSendMut, ResMut,
    bevy_ecs::{error::BevyError, message::Messages},
    schedule::IntoScheduleConfigs,
};

use crate::{
    AxisValue, ButtonTransitionPhase, GamepadInputKind, INPUT_PLUGIN_ID, InputEdge, InputEdgeKind,
    InputSeatId, InputSet, InputWindowId,
    actions::resolve_actions,
    plugin::{clear_frame, needs_input_projection},
};

mod controls;
mod devices;
mod rumble;
#[cfg(test)]
mod tests;

use controls::{axis_from_native, button_from_native};
use devices::InventoryState;
pub use devices::{
    GamepadAssignmentError, GamepadRoute, GilrsDevice, GilrsDeviceToken, GilrsDevices,
};
use rumble::{FF_CLOSE_GRACE, NativeRumble, apply_native_rumble};

pub const GILRS_INPUT_PLUGIN_ID: PluginId = PluginId::new("nara.gilrs");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(GILRS_INPUT_PLUGIN_ID, PluginCategory::Input)
        .requires_plugins(&[INPUT_PLUGIN_ID]);
const MAX_DEVICES: usize = 64;
const PRIMARY_ROUTE: GamepadRoute = GamepadRoute::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY);
static PROCESS_BACKEND_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Polls Gilrs before input projection. The default is reusable Windows Gaming Input
/// with the primary game seat assigned and force feedback disabled.
#[derive(Debug, Clone, Copy)]
pub struct GilrsInputPlugin {
    pub default_route: Option<GamepadRoute>,
    pub max_devices: usize,
    pub max_events_per_frame: usize,
    ownership: BackendOwnership,
}

#[derive(Debug, Clone, Copy)]
enum BackendOwnership {
    Reusable,
    Process { force_feedback: bool },
}

impl GilrsInputPlugin {
    /// Configures reusable Windows Gaming Input with a custom initial route. On Linux and macOS,
    /// this configuration leaves the native backend unavailable.
    #[must_use]
    pub const fn new(default_route: Option<GamepadRoute>) -> Self {
        Self {
            default_route,
            max_devices: 16,
            max_events_per_frame: 256,
            ownership: BackendOwnership::Reusable,
        }
    }

    /// Selects the desktop backend for a standalone application process. Use it once per process.
    /// The pinned Gilrs force-feedback worker and the Linux and macOS input workers rely on
    /// process exit for final shutdown. Set `force_feedback` to enable rumble on capable devices.
    /// Gilrs rounds native pulses to its 50 ms tick with a minimum of two ticks.
    #[must_use]
    pub const fn process_owned(force_feedback: bool) -> Self {
        Self {
            ownership: BackendOwnership::Process { force_feedback },
            ..Self::new(Some(PRIMARY_ROUTE))
        }
    }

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
        open: impl Fn(BackendOwnership) -> Result<Gilrs, String> + Send + Sync + 'static,
    ) -> Result<(), PluginError> {
        let setup = |message: String| PluginError::SetupFailed {
            plugin: GILRS_INPUT_PLUGIN_ID,
            message,
        };
        if !(1..=MAX_DEVICES).contains(&self.max_devices)
            || !(1..=4096).contains(&self.max_events_per_frame)
        {
            return Err(setup(
                "Gilrs requires 1..=64 devices and 1..=4096 events per frame".into(),
            ));
        }
        let owner = Arc::new(());
        let devices = GilrsDevices {
            owner: Arc::clone(&owner),
            devices: Vec::new(),
            state: InventoryState::Pending,
            capacity_warned: false,
        };
        let native = NativeGilrs(Rc::new(RefCell::new(Native {
            gilrs: None,
            owner,
            next_id: 1,
            started: false,
            config: self,
            rumble: NativeRumble::default(),
            close_after: None,
        })));
        app.register_close_participant(
            RuntimeCloseParticipantId::new("nara.gilrs.native"),
            native.clone(),
        )?;
        app.insert_resource(devices)?;
        app.world_mut()?.insert_non_send(native);
        app.add_systems(
            StartupStage::Platform,
            move |native: NonSendMut<NativeGilrs>, devices: ResMut<GilrsDevices>| {
                initialize_native(native, devices, &open)
            },
        )?
        .add_systems(
            CoreStage::First,
            poll_native
                .before(InputSet::ProjectInput)
                .run_if(needs_input_projection),
        )?
        .add_systems(
            FrameIntent,
            poll_native
                .in_set(FrameIntentSet::Prepare)
                .before(InputSet::ProjectInput)
                .run_if(needs_input_projection),
        )?;
        if self.force_feedback() {
            app.add_systems(
                FrameCleanup,
                apply_native_rumble
                    .after(resolve_actions)
                    .before(clear_frame),
            )?;
        }
        Ok(())
    }
}

impl Default for GilrsInputPlugin {
    fn default() -> Self {
        Self::new(Some(PRIMARY_ROUTE))
    }
}

impl Plugin for GilrsInputPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        self.install(app, open_native)
    }
}

struct Native {
    gilrs: Option<Gilrs>,
    owner: Arc<()>,
    next_id: u64,
    started: bool,
    config: GilrsInputPlugin,
    rumble: NativeRumble,
    close_after: Option<Instant>,
}

#[derive(Clone)]
struct NativeGilrs(Rc<RefCell<Native>>);

fn open_native(ownership: BackendOwnership) -> Result<Gilrs, String> {
    let force_feedback = match ownership {
        BackendOwnership::Reusable if cfg!(windows) => false,
        BackendOwnership::Reusable => {
            return Err("the native backend requires process ownership on this platform".into());
        }
        BackendOwnership::Process { force_feedback } => {
            if PROCESS_BACKEND_CLAIMED.swap(true, Ordering::Relaxed) {
                return Err("a process-owned native backend was already started".into());
            }
            force_feedback
        }
    };
    // Native handler registration and worker creation can panic inside Gilrs.
    catch_unwind(|| {
        GilrsBuilder::new()
            .with_force_feedback(force_feedback)
            .with_default_filters(false)
            .set_update_state(false)
            .build()
            .map_err(|error| error.to_string())
    })
    .map_err(|_| "Gilrs panicked during initialization".to_owned())?
}

fn initialize_native(
    native: NonSendMut<NativeGilrs>,
    mut devices: ResMut<GilrsDevices>,
    open: impl FnOnce(BackendOwnership) -> Result<Gilrs, String>,
) -> Result<(), BevyError> {
    let Native {
        gilrs,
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
    match open(config.ownership) {
        Ok(backend) => {
            for (_, gamepad) in backend.gamepads().take(config.max_devices + 1) {
                connect(&mut devices, config, next_id, gamepad).map_err(fault)?;
            }
            *gilrs = Some(backend);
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
    RuntimeFaultDetail::new("gilrs.input", summary, "nara_input")
        .expect("static Gilrs fault metadata is valid")
        .into_bevy_error()
}

fn connect(
    devices: &mut GilrsDevices,
    config: &GilrsInputPlugin,
    next_id: &mut u64,
    gamepad: Gamepad<'_>,
) -> Result<Option<usize>, &'static str> {
    let native = gamepad.id();
    if let Some(index) = devices
        .devices
        .iter()
        .position(|device| device.native == native)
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
    devices.devices.push(GilrsDevice {
        token: GilrsDeviceToken {
            owner: Arc::clone(&devices.owner),
            serial,
        },
        name: gamepad.name().chars().take(128).collect(),
        route: config.default_route,
        emitted_route: None,
        native,
        supports_rumble: config.force_feedback() && gamepad.is_ff_supported(),
    });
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

fn update_route(
    output: &mut Messages<InputEdge>,
    device: &mut GilrsDevice,
    rumble: &mut NativeRumble,
) {
    if device.route == device.emitted_route {
        return;
    }
    if let Some(route) = device.emitted_route {
        rumble.stop(device.id());
        send(output, route, device.id(), GamepadInputKind::Disconnected);
    }
    if let Some(route) = device.route {
        send(output, route, device.id(), GamepadInputKind::Connected);
    }
    device.emitted_route = device.route;
}

fn gamepad_sample(event: EventType, analog_trigger: bool) -> Option<GamepadInputKind> {
    match event {
        EventType::ButtonPressed(button, _) => Some(GamepadInputKind::Button {
            button: button_from_native(button)?,
            phase: ButtonTransitionPhase::Pressed,
        }),
        EventType::ButtonReleased(button, _) => Some(GamepadInputKind::Button {
            button: button_from_native(button)?,
            phase: ButtonTransitionPhase::Released,
        }),
        EventType::AxisChanged(axis, value, _) => {
            let value = AxisValue::new(value).ok()?;
            let value = if analog_trigger {
                let normalized = (value.get() + 1.0) * 0.5;
                // Gilrs offsets the bottom sample by one step for odd native spans such as 255.
                if normalized <= 1.0 / 256.0 {
                    AxisValue::ZERO
                } else {
                    AxisValue::new(normalized).ok()?
                }
            } else {
                value
            };
            Some(GamepadInputKind::Axis {
                axis: axis_from_native(axis)?,
                value,
            })
        }
        _ => None,
    }
}

fn poll_native(
    native: NonSendMut<NativeGilrs>,
    mut devices: ResMut<GilrsDevices>,
    mut output: ResMut<Messages<InputEdge>>,
) -> Result<(), BevyError> {
    let Native {
        gilrs,
        owner,
        next_id,
        started,
        config,
        rumble,
        ..
    } = &mut *native.0.borrow_mut();
    if !Arc::ptr_eq(owner, &devices.owner) {
        return Err(fault("Native gamepad inventory was replaced"));
    }
    let Some(gilrs) = gilrs.as_mut() else {
        return Ok(());
    };
    if !*started {
        for device in &mut devices.devices {
            update_route(&mut output, device, rumble);
        }
        *started = true;
    }
    for _ in 0..config.max_events_per_frame {
        let Some(raw) = gilrs.next_event() else {
            for device in &mut devices.devices {
                update_route(&mut output, device, rumble);
            }
            break;
        };
        // Gilrs centers native axes on zero, including analog triggers whose rest is -1.
        // A button mapped to the same axis already reports 0 on release.
        let analog_trigger = matches!(
            raw.event,
            EventType::AxisChanged(Axis::LeftZ | Axis::RightZ, _, code)
                if gilrs.gamepad(raw.id).deadzone(code).is_some()
        );
        let event = if analog_trigger {
            Some(raw)
        } else {
            Some(raw)
                .filter_ev(&axis_dpad_to_button, gilrs)
                .filter_ev(&deadzone, gilrs)
        };
        let Some(event) = event else {
            continue;
        };
        gilrs.update(&event);
        match event.event {
            EventType::Connected => {
                if let Some(gamepad) = gilrs.connected_gamepad(event.id)
                    && let Some(index) =
                        connect(&mut devices, config, next_id, gamepad).map_err(fault)?
                {
                    update_route(&mut output, &mut devices.devices[index], rumble);
                }
            }
            EventType::Disconnected => {
                if let Some(index) = devices
                    .devices
                    .iter()
                    .position(|device| device.native == event.id)
                {
                    let device = devices.devices.remove(index);
                    rumble.stop(device.id());
                    if let Some(route) = device.emitted_route {
                        send(
                            &mut output,
                            route,
                            device.id(),
                            GamepadInputKind::Disconnected,
                        );
                    }
                    if devices.capacity_warned
                        && let Some((_, waiting)) = gilrs.gamepads().find(|(id, _)| {
                            !devices.devices.iter().any(|device| device.native == *id)
                        })
                        && let Some(index) =
                            connect(&mut devices, config, next_id, waiting).map_err(fault)?
                    {
                        update_route(&mut output, &mut devices.devices[index], rumble);
                    }
                }
            }
            sample => {
                if let Some(kind) = gamepad_sample(sample, analog_trigger)
                    && let Some(device) = devices
                        .devices
                        .iter()
                        .find(|device| device.native == event.id)
                    && let Some(route) = device.emitted_route
                {
                    send(&mut output, route, device.id(), kind);
                }
            }
        }
    }
    gilrs.inc();
    Ok(())
}

impl RuntimeCloseParticipant for NativeGilrs {
    fn begin_close(
        &mut self,
        context: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        let mut native = self.0.borrow_mut();
        if let Ok(Some(mut devices)) = context.get_resource_mut::<GilrsDevices>()
            && Arc::ptr_eq(&devices.owner, &native.owner)
        {
            devices.devices.clear();
            devices.state = InventoryState::Closed;
        }
        if native.rumble.close() {
            native.close_after = Some(Instant::now() + FF_CLOSE_GRACE);
            return Ok(RuntimeCloseProgress::Pending);
        }
        drop(native.gilrs.take());
        Ok(RuntimeCloseProgress::Complete)
    }

    fn poll_close(
        &mut self,
        _context: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        let mut native = self.0.borrow_mut();
        if native
            .close_after
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return Ok(RuntimeCloseProgress::Pending);
        }
        native.close_after = None;
        drop(native.gilrs.take());
        Ok(RuntimeCloseProgress::Complete)
    }
}
