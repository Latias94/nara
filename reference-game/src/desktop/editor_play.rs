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
    run_supervised_play(
        app,
        Box::new(DesktopPresentationDriver::default()),
        NightRelayHooks,
    )
}

struct NightRelayHooks;

impl SupervisedPlayHooks for NightRelayHooks {
    #[cfg(feature = "hot-reload")]
    fn on_running(
        &mut self,
        session: &mut nara::winit::WinitSession,
    ) -> Result<(), Box<dyn Error>> {
        use nara::{app::RuntimeState, render_wgpu::desktop::DesktopPresentation};

        let world = session.runtime().world();
        if let Some(reload) = world.get_resource::<super::reload::Reload>() {
            reload.observe(
                world.resource::<DesktopPresentation>(),
                hud_presentation(world),
            );
            if session.runtime().state() == RuntimeState::Paused && reload.notified() {
                session.request_paused_maintenance()?;
            }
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
