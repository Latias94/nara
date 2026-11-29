use std::{
    error::Error,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::graph::PassId,
    render_wgpu::{
        RenderPass, RenderPassContext, RenderPassRegistry, WgpuRenderError,
        desktop::DesktopPresentation,
    },
    window::WindowId,
};

fn main() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Nara windowed clear"))?;
    let world = app.world_mut()?;
    world.init_non_send::<RenderPassRegistry>();
    world
        .non_send_mut::<RenderPassRegistry>()
        .register_overlay(PassId("demo.clear"), ClearWindow)?;
    if std::env::args_os().any(|argument| argument == "--verify-first-present") {
        let deadline = Instant::now() + Duration::from_secs(15);
        app.add_systems(
            Last,
            move |observation: Res<DesktopPresentation>, mut exit: ResMut<AppExitRequests>| {
                if observation
                    .latest()
                    .is_some_and(|frame| frame.window == WindowId::PRIMARY)
                {
                    exit.request_success();
                } else if Instant::now() >= deadline {
                    exit.request_exit();
                }
            },
        )?;
        if app.run()? != AppExit::Success {
            return Err("the window closed or timed out before its first presentation".into());
        }
        println!("First window frame presented");
    } else {
        app.run()?;
    }
    Ok(())
}

struct ClearWindow;

impl RenderPass for ClearWindow {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        context.clear(Color::rgb(0.08, 0.1, 0.13));
        Ok(())
    }
}
