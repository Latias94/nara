//! Hosts native NDC1 development sessions independently of the presentation backend.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod bindings;
pub use bindings::ObservedEngineHealth;
pub use bindings::faults::LifecycleTestHost;
mod launch;
mod protocol;
pub mod providers;
mod simulation;

#[cfg(feature = "net")]
pub use bindings::{ObservedNetworkTelemetry, publish_network_telemetry};
pub use launch::{DevLaunchConfig, DevLaunchPlugin, launch_mode};
pub use nara_dev_protocol::dev_channel::{
    DevAudioMode, DevLaunchConfig as DevLaunchSettings, DevLaunchMode, DevSafeAreaInsets,
    SessionReadiness,
};
pub use nara_dev_protocol::{dev_channel, session_rpc};
pub use protocol::{DevRuntimeDriver, DevRuntimeHost, MutationLease};
pub use providers::{
    DEV_RUNTIME_BINDINGS_PLUGIN_ID, DevOutputStatus, DevRuntimeBindingsPlugin,
    DevRuntimeControlProvider, DevRuntimeObservationProvider, DevRuntimeOutputDriver,
    DevRuntimeProviders, DevSyncPoll, EventBatch, EventBudget,
};
pub use simulation::{SimulationRunner, SimulationRunnerError};

use nara_ecs::World;

/// Queues input in logical coordinates for the virtual primary window.
pub fn queue_virtual_input(
    world: &mut World,
    seat: nara_input::InputSeatId,
    kind: nara_input::InputEdgeKind,
) -> bool {
    world
        .get_resource::<DevLaunchConfig>()
        .is_some_and(|launch| launch.mode == DevLaunchMode::Offscreen)
        && world
            .write_message(nara_input::InputEdge::new(
                nara_input::InputWindowId::PRIMARY,
                seat,
                kind,
            ))
            .is_some()
}

/// Runs the app through the runner selected during plugin expansion.
pub fn run_app(app: &mut nara_app::App) -> Result<nara_app::AppExit, nara_app::AppRunError> {
    app.run()
}
