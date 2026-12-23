//! Hosts native NDC1 development sessions independently of the presentation backend.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod launch;
mod protocol;
mod simulation;

pub use launch::{DevLaunchConfig, DevLaunchPlugin, launch_mode};
pub use nara_dev_protocol::dev_channel::{
    DevAudioMode, DevLaunchConfig as DevLaunchSettings, DevLaunchMode, DevSafeAreaInsets,
    SessionReadiness,
};
pub use protocol::{DevRuntimeDriver, DevRuntimeHost, MutationLease};
pub use simulation::{SimulationRunner, SimulationRunnerError};

use std::sync::Arc;

use nara_app::{App, CoreStage, PluginError};
use nara_ecs::{Resource, World};

/// Reports whether the initial content owned by a subsystem is ready to use.
pub trait DevRuntimeObservationProvider: Send + Sync + 'static {
    fn content_ready(&self, world: &World) -> bool;
}

impl<F: Fn(&World) -> bool + Send + Sync + 'static> DevRuntimeObservationProvider for F {
    fn content_ready(&self, world: &World) -> bool {
        self(world)
    }
}

/// Pumps subsystem work on the runtime thread, including during paused frames.
pub trait DevRuntimeControlProvider: Send + Sync + 'static {
    fn maintain(&self, world: &mut World);
}

impl<F: Fn(&mut World) + Send + Sync + 'static> DevRuntimeControlProvider for F {
    fn maintain(&self, world: &mut World) {
        self(world);
    }
}

/// Returns a unique frame index for the currently valid primary presentation.
pub trait DevRuntimeOutputDriver: Send + Sync + 'static {
    fn presented_frame(&self, world: &World) -> Option<u64>;
}

impl<F: Fn(&World) -> Option<u64> + Send + Sync + 'static> DevRuntimeOutputDriver for F {
    fn presented_frame(&self, world: &World) -> Option<u64> {
        self(world)
    }
}

#[derive(Default, Resource)]
pub struct DevRuntimeProviders {
    observations: Vec<Box<dyn DevRuntimeObservationProvider>>,
    maintenance: Vec<Arc<dyn DevRuntimeControlProvider>>,
    output: Option<Box<dyn DevRuntimeOutputDriver>>,
}

impl DevRuntimeProviders {
    pub fn observe(&mut self, provider: impl DevRuntimeObservationProvider) {
        self.observations.push(Box::new(provider));
    }

    pub fn maintain(&mut self, provider: impl DevRuntimeControlProvider) {
        self.maintenance.push(Arc::new(provider));
    }

    pub fn set_output(&mut self, driver: impl DevRuntimeOutputDriver) {
        self.output = Some(Box::new(driver));
    }

    pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Self>()?;
        app.add_systems(CoreStage::TaskUpdate, pump_maintenance)?;
        Ok(())
    }
}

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
pub fn run_app(app: &mut App) -> Result<nara_app::AppExit, nara_app::AppRunError> {
    app.run()
}

fn pump_maintenance(world: &mut World) {
    let providers = world.resource::<DevRuntimeProviders>().maintenance.clone();
    for provider in providers {
        provider.maintain(world);
    }
}
