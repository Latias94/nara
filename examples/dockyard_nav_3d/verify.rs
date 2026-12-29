use crate::{
    DemoResult, STEP, proofs,
    scene::{Frame, Scene, View},
    showcase_verify,
    sim::Yard,
};
use nara::{
    prelude::*,
    render_wgpu::{OffscreenRunnerConfig, SteadyStateBudget, write_rgba8_png},
};
use std::{fs, path::Path};
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};
const WARMUP: u64 = 16;

fn qualify() -> DemoResult<[Frame; 4]> {
    proofs::cargo()?;
    proofs::hazard()?;
    proofs::doorway()?;
    proofs::ferry()?;
    let mut y = Yard::new()?;
    for _ in 0..16 {
        y.step()?;
    }
    let overview = Frame::sample(&y, View::Overview, true, false);
    let mut y = proofs::rollback()?;
    let causeways = Frame::sample(&y, View::Causeways, true, true);
    let gate = Frame::sample(&y, View::Doorway, true, true);
    for _ in 0..12 {
        y.step()?;
    }
    let boarding = Frame::sample(&y, View::Boarding, true, true);
    println!("All five Ironquay fixed-world checks passed");
    Ok([overview, causeways, boarding, gate])
}
pub fn run(dir: Option<&Path>) -> DemoResult {
    let shots = qualify()?.map(std::sync::Arc::new);
    let (gpu, defaults) = showcase_verify::request_offscreen()?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP,
        assert_zero_steady_allocations: true,
        steady_state_budget: SteadyStateBudget {
            max_pipeline_creations: 0,
            ..Default::default()
        },
        diagnostics: true,
        ..defaults
    };
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    Scene::build(builder.app_mut().world_mut()?, target)?;
    shots[0].apply(builder.app_mut().world_mut()?);
    let mut runner = builder.start()?;
    for frame in &shots {
        let frame = frame.clone();
        runner
            .runtime_mut()
            .apply_command(move |w: &mut World| frame.apply(w))?;
        runner.step_frames(WARMUP / 4, STEP)?;
    }
    if let Some(dir) = dir {
        fs::create_dir_all(dir)?;
    }
    for (shot, name) in shots.into_iter().zip([
        "dockyard_overview.png",
        "dockyard_carve_and_hazard.png",
        "dockyard_boarding_rollback.png",
    ]) {
        runner
            .runtime_mut()
            .apply_command(move |w: &mut World| shot.apply(w))?;
        runner.step_frames(2, STEP)?;
        let output = runner.step(STEP)?;
        let rgba = runner.readback_primary(&output)?;
        if rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0].max(p[1]).max(p[2]) > 20)
            .count()
            < 1280 * 720 * 9 / 10
        {
            return Err(format!("{name} is underexposed").into());
        }
        if let Some(dir) = dir {
            write_rgba8_png(dir.join(name), EXTENT.width, EXTENT.height, &rgba)?;
        }
        println!("Captured {name}");
    }
    runner.finish()?;
    Ok(())
}
