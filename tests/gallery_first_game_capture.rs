#![cfg(all(feature = "full-2d", not(target_arch = "wasm32")))]

use nara::prelude::*;
use std::{error::Error, path::PathBuf, time::Duration};

#[path = "../examples/common/showcase_verify.rs"]
mod showcase_verify;

mod game {
    include!("../examples/first_game.rs");

    pub(super) fn player_x(world: &mut World) -> Result<f32, Box<dyn Error>> {
        let _ = main;
        Ok(world
            .query_filtered::<&Transform2d, With<Player>>()
            .single(world)?
            .translation
            .x)
    }
}

#[test]
#[ignore = "requires a GPU adapter and NARA_GALLERY_OUTPUT_DIR"]
fn capture_first_game_gallery() -> Result<(), Box<dyn Error>> {
    use nara::render_wgpu::{OffscreenRunner, OffscreenRunnerConfig};

    let dir = std::env::var_os("NARA_GALLERY_OUTPUT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .ok_or("set NARA_GALLERY_OUTPUT_DIR to the gallery capture directory")?;
    std::fs::create_dir_all(&dir)?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    game::configure(&mut app)?;
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let timeout = showcase_verify::submission_timeout(
        gpu.adapter().get_info().device_type,
        std::time::Duration::from_secs(30),
    );
    let config = OffscreenRunnerConfig {
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    let extent = Extent2d::new(1280, 720).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut()?;
    world.query::<&mut Camera2d>().single_mut(world)?.target = target;
    world.query::<&mut UiOverlay>().single_mut(world)?.target = target;
    let start_x = game::player_x(world)?;
    builder.app_mut().add_systems(
        First,
        (|mut input: MessageWriter<InputEdge>, mut pressed: Local<bool>| {
            if !*pressed {
                input.write(InputEdge::primary(InputEdgeKind::Key {
                    key: KeyCode::KeyD,
                    phase: ButtonTransitionPhase::Pressed,
                }));
                *pressed = true;
            }
        })
        .before(InputSet::ProjectInput),
    )?;
    let mut runner = builder.start()?;
    let step = Duration::from_nanos(16_666_667);
    for _ in 0..35 {
        runner.runtime_mut().drive(step)?;
    }
    let frame = runner.step(step)?;
    let x = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(game::player_x))?
        .output?;
    assert!(x > start_x, "scripted movement did not advance the player");
    let rgba = runner.readback_primary(&frame)?;
    let mut player_pixels = 0usize;
    let mut wall_pixels = 0usize;
    for px in rgba.chunks_exact(4) {
        let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
        if a > 200 && g > 170 && b > 140 && b.saturating_sub(r) > 20 {
            player_pixels += 1;
        }
        if a > 200 && r > 170 && r.saturating_sub(b) > 80 && g > 60 && g < 180 {
            wall_pixels += 1;
        }
    }
    assert!(
        player_pixels >= 200,
        "expected visible player sprite pixels in First Game capture, got {player_pixels}"
    );
    assert!(
        wall_pixels >= 500,
        "expected visible coral wall pixels in First Game capture, got {wall_pixels}"
    );
    runner.write_primary_png(&frame, dir.join("first_game.png"))?;
    runner.finish()?;
    Ok(())
}
