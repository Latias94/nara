use std::error::Error;

use nara::{
    prelude::*,
    render_core::graph::PassId,
    render_wgpu::{RenderPass, RenderPassContext, RenderPassRegistry, WgpuRenderError},
};

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(not(target_arch = "wasm32"))]
    let verify = match std::env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [flag] if flag == "--verify-first-present" => true,
        _ => return Err("Usage: windowed_clear [--verify-first-present]".into()),
    };
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Nara windowed clear"))?;
    let world = app.world_mut()?;
    world.init_non_send::<RenderPassRegistry>();
    world
        .non_send_mut::<RenderPassRegistry>()
        .register_overlay(PassId("demo.clear"), ClearWindow)?;
    #[cfg(not(target_arch = "wasm32"))]
    if verify {
        use nara::{render_wgpu::desktop::DesktopPresentation, window::WindowId};
        use std::time::{Duration, Instant};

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
        return Ok(());
    }
    app.run()?;
    Ok(())
}

struct ClearWindow;

impl RenderPass for ClearWindow {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        context.clear(Color::rgb(0.08, 0.1, 0.13));
        Ok(())
    }
}
