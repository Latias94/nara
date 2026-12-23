use std::error::Error;

use nara::{
    app::App,
    ecs::World,
    render_wgpu::desktop::DesktopPresentationDriver,
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};

use crate::Round;

use super::{hud_presentation, presented_game};

pub(super) fn run(app: App) -> Result<(), Box<dyn Error>> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if app
        .world()
        .contains_resource::<nara::dev_runtime::DevLaunchConfig>()
    {
        let mut app = app;
        app.run()?;
        return Ok(());
    }
    run_supervised_play(
        app,
        Box::new(DesktopPresentationDriver::default()),
        NightRelayHooks::default(),
    )
}

#[derive(Default)]
struct NightRelayHooks {
    #[cfg(feature = "hot-reload")]
    next_maintenance: Option<std::time::Instant>,
}

impl SupervisedPlayHooks for NightRelayHooks {
    #[cfg(feature = "hot-reload")]
    fn on_running(
        &mut self,
        session: &mut nara::winit::WinitSession,
    ) -> Result<(), Box<dyn Error>> {
        use std::time::{Duration, Instant};

        use nara::app::RuntimeState;

        super::reload::report_presented(session.runtime().world());
        let now = Instant::now();
        if session.runtime().state() == RuntimeState::Paused
            && self.next_maintenance.is_none_or(|deadline| now >= deadline)
        {
            // The project watcher and its I/O completion systems run on App frames.
            session.request_paused_maintenance()?;
            self.next_maintenance = Some(now + Duration::from_millis(75));
        }
        Ok(())
    }

    fn is_ready(&mut self, world: &World) -> bool {
        presented_game(world.resource(), hud_presentation(world)).is_some()
    }

    fn on_ready(&mut self, world: &World) {
        let shields = world.resource::<Round>().shields();
        println!("Night Relay started with {shields} shields");
    }
}
