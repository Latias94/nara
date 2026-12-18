use std::{fs, path::Path};

use nara::{
    prelude::*,
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, SteadyStateBudget, write_rgba8_png},
};

use crate::{DemoResult, install_app, save_state, simulation};

pub const WARMUP_FRAMES: u64 = 16;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

pub fn run_verify(out_dir: Option<&Path>) -> DemoResult {
    verify_simulation_state()?;
    if let Some(out_dir) = out_dir {
        fs::create_dir_all(out_dir)?;
    }
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    println!(
        "GPU: {} ({:?}, {:?})",
        info.name, info.backend, info.device_type
    );
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let defaults = OffscreenRunnerConfig::default();
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP_FRAMES,
        assert_zero_steady_allocations: true,
        steady_state_budget: SteadyStateBudget {
            max_pipeline_creations: 0,
            ..Default::default()
        },
        gpu_timeout: crate::showcase_verify::submission_timeout(
            info.device_type,
            defaults.gpu_timeout,
        ),
        readback_timeout: crate::showcase_verify::submission_timeout(
            info.device_type,
            defaults.readback_timeout,
        ),
        diagnostics: true,
        ..defaults
    };
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let image = builder.primary_image();
    install_app(builder.app_mut(), RenderTarget::Image(image.image()), true)?;
    let mut runner = builder.start()?;
    let raster_bytes = u64::from(EXTENT.width) * u64::from(EXTENT.height) * 128;
    runner.renderer_mut().set_idle_texture_budget_bytes(
        raster_bytes.max(nara::render_wgpu::TextureCache::DEFAULT_IDLE_BUDGET_BYTES),
    );
    // Warm up Harbor storm close-up (trees/sky/cull buffers) and Overview within the warmup window.
    runner.runtime_mut().apply_command(|world: &mut World| {
        {
            let mut simulation = world.resource_mut::<simulation::TideportSimulation>();
            simulation.sim_seconds = 560.0;
            simulation.bridge_target = 1.0;
            simulation.lift_progress = 0.5;
            simulation.train_distance = 34.0;
            simulation.ferry_distance = 44.0;
            simulation.bridge_policy = simulation::BRIDGE_RAISED;
            simulation.camera_preset = 1;
        }
        crate::world::update_weather(world, 560.0);
        crate::scene_visuals::sync(world);
        crate::scene_visuals::update_camera(world);
    })?;
    drop(runner.step_frames(4, FixedTime::DEFAULT_TIMESTEP)?);
    runner.runtime_mut().apply_command(|world: &mut World| {
        {
            let mut simulation = world.resource_mut::<simulation::TideportSimulation>();
            simulation.sim_seconds = 0.0;
            simulation.tide_height = 0.0;
            simulation.bridge_target = 0.0;
            simulation.lift_progress = 0.0;
            simulation.train_distance = 0.0;
            simulation.ferry_distance = 0.0;
            simulation.bridge_policy = simulation::BRIDGE_LOWERED;
            simulation.camera_preset = 1;
        }
        simulation::apply_bridge_policy(world, simulation::BRIDGE_LOWERED);
        crate::world::update_weather(world, 0.0);
        crate::scene_visuals::sync(world);
        crate::scene_visuals::update_camera(world);
    })?;
    let overview = runner.step_frames(WARMUP_FRAMES, FixedTime::DEFAULT_TIMESTEP)?;
    let overview_pixels = runner.readback_primary(&overview)?;
    drop(overview);
    save_capture(out_dir, "overview.png", &overview_pixels)?;
    let metrics = runner.runtime().world().resource::<NavStepMetrics3d>();
    let simulation = runner
        .runtime()
        .world()
        .resource::<simulation::TideportSimulation>();
    if metrics.active_agents == 0 || simulation.local_bank_stalls != 0 {
        return Err(format!(
            "navigation steady state failed: active agents {}, local-bank stalls {}",
            metrics.active_agents, simulation.local_bank_stalls
        )
        .into());
    }
    runner.runtime_mut().apply_command(|world: &mut World| {
        {
            let mut simulation = world.resource_mut::<simulation::TideportSimulation>();
            simulation.sim_seconds = 560.0;
            simulation.bridge_target = 1.0;
            simulation.lift_progress = 0.5;
            simulation.train_distance = 34.0;
            simulation.ferry_distance = 44.0;
            simulation.bridge_policy = simulation::BRIDGE_RAISED;
            simulation.camera_preset = 1;
        }
        simulation::apply_bridge_policy(world, simulation::BRIDGE_RAISED);
        crate::world::update_weather(world, 560.0);
        crate::scene_visuals::sync(world);
    })?;
    let bridge = runner.step_frames(8, FixedTime::DEFAULT_TIMESTEP)?;
    let bridge_pixels = runner.readback_primary(&bridge)?;
    save_capture(out_dir, "bridge_action.png", &bridge_pixels)?;
    println!(
        "Verified deterministic 512-resident round trip, Sim-LOD migration, two Vulkan readbacks, and zero steady allocations"
    );
    println!("{}", runner.timing_summary());
    runner.finish()?;
    Ok(())
}

pub fn run_bench(extent: Extent2d, frames: u64) -> DemoResult {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    println!(
        "GPU: {} ({:?}, {:?})",
        info.name, info.backend, info.device_type
    );
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(
        gpu,
        app,
        extent,
        OffscreenRunnerConfig {
            warmup_frames: WARMUP_FRAMES,
            assert_zero_steady_allocations: true,
            ..Default::default()
        },
    )?;
    let image = builder.primary_image();
    install_app(builder.app_mut(), RenderTarget::Image(image.image()), false)?;
    let mut runner = builder.start()?;
    let raster_bytes = u64::from(extent.width) * u64::from(extent.height) * 128;
    runner.renderer_mut().set_idle_texture_budget_bytes(
        raster_bytes.max(nara::render_wgpu::TextureCache::DEFAULT_IDLE_BUDGET_BYTES),
    );
    let output = runner.step_frames(frames, FixedTime::DEFAULT_TIMESTEP)?;
    let timing = runner.timing_summary();
    println!("{timing}");
    #[cfg(feature = "gpu-timestamps")]
    if let Some(gpu) = timing.gpu {
        println!("gpu_equivalent_fps={:.2}", 1.0 / gpu.median.as_secs_f64());
    }
    #[cfg(not(feature = "gpu-timestamps"))]
    println!("gpu_equivalent_fps=unavailable (GPU timestamps disabled)");
    drop(output);
    runner.finish()?;
    Ok(())
}

fn save_capture(out_dir: Option<&Path>, name: &str, pixels: &[u8]) -> DemoResult {
    if let Some(out_dir) = out_dir {
        let path = out_dir.join(name);
        write_rgba8_png(&path, EXTENT.width, EXTENT.height, pixels)?;
        println!("Saved {}", path.display());
    }
    Ok(())
}

fn verify_simulation_state() -> DemoResult {
    let simulation = simulation::create_mid_bridge_state();
    if !simulation::has_all_residents(&simulation) {
        return Err("Tideport did not create exactly 512 deterministic residents".into());
    }
    let snapshot = save_state::snapshot(&simulation);
    let restored = save_state::memory_round_trip(&snapshot)?;
    if restored != snapshot {
        return Err("nara_save changed the mid-bridge snapshot during round trip".into());
    }
    if (restored.lift_progress - 0.5).abs() > f32::EPSILON
        || restored.residents.len() != crate::sim_lod::RESIDENT_COUNT
    {
        return Err("mid-bridge snapshot lost exact bridge or resident state".into());
    }
    let mut world = World::new();
    world.insert_resource(simulation::TideportSimulation::default());
    world.insert_resource(crate::sim_lod::ResidentEntities::default());
    crate::sim_lod::spawn_initial_live_residents(&mut world)?;
    crate::sim_lod::reconcile_for_focus(&mut world, 2);
    if crate::sim_lod::live_count(world.resource::<simulation::TideportSimulation>()) != 512 {
        return Err("far-island focus did not promote the full 512-resident live tier".into());
    }
    crate::sim_lod::reconcile_for_focus(&mut world, 0);
    let migrated = world.resource::<simulation::TideportSimulation>();
    if migrated.promotions == 0
        || migrated.demotions == 0
        || migrated.residents.len() != crate::sim_lod::RESIDENT_COUNT
    {
        return Err("Sim-LOD migration did not preserve 512 resident ownership".into());
    }
    Ok(())
}
