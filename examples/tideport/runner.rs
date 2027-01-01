use std::{fs, path::Path, time::Instant};

use nara::{
    prelude::*,
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, SteadyStateBudget, write_rgba8_png},
};

use crate::{DemoResult, install_app, save_state, simulation};

#[path = "../ghibli_seasons/frametime.rs"]
mod frametime;
use frametime::{BenchmarkReport as TideportBenchmarkReport, Samples};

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
        #[cfg(feature = "debug-hud")]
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
    // Warm every camera preset and weather combination within the initial 16 submissions.
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state(world, true, 2);
    })?;
    runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state(world, false, 3);
    })?;
    runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state(world, false, 4);
    })?;
    runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state(world, true, 1);
    })?;
    runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state(world, false, 1);
    })?;
    // Finish the remaining warmup submissions on overview before steady-state measurement.
    runner.step_frames(WARMUP_FRAMES - 12, FixedTime::DEFAULT_TIMESTEP)?;
    let mut samples = Samples::default();
    let overview = samples.steps(&mut runner, 8, FixedTime::DEFAULT_TIMESTEP)?;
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
        set_capture_state(world, true, 1);
    })?;
    let bridge = samples.steps(&mut runner, 8, FixedTime::DEFAULT_TIMESTEP)?;
    let bridge_pixels = runner.readback_primary(&bridge)?;
    save_capture(out_dir, "bridge_action.png", &bridge_pixels)?;
    drop(bridge);
    runner.runtime_mut().apply_command(|world: &mut World| {
        world
            .resource_mut::<simulation::TideportSimulation>()
            .camera_preset = 2;
    })?;
    let harbor = samples.steps(&mut runner, 8, FixedTime::DEFAULT_TIMESTEP)?;
    let pixels = runner.readback_primary(&harbor)?;
    save_capture(out_dir, "harbor_closeup.png", &pixels)?;
    drop(harbor);
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state_at(world, 380.0, false, 3);
    })?;
    let shoreline = samples.steps(&mut runner, 8, FixedTime::DEFAULT_TIMESTEP)?;
    let shoreline_pixels = runner.readback_primary(&shoreline)?;
    save_capture(out_dir, "shoreline_quay.png", &shoreline_pixels)?;
    drop(shoreline);
    runner.runtime_mut().apply_command(|world: &mut World| {
        world
            .resource_mut::<simulation::TideportSimulation>()
            .camera_preset = 4;
        crate::scene_visuals::update_camera(world);
    })?;
    let vessels = samples.steps(&mut runner, 8, FixedTime::DEFAULT_TIMESTEP)?;
    let vessels_pixels = runner.readback_primary(&vessels)?;
    save_capture(out_dir, "harbor_vessels.png", &vessels_pixels)?;
    drop(vessels);
    runner.runtime_mut().apply_command(|world: &mut World| {
        set_capture_state(world, false, 5);
    })?;
    for _ in 0..150 {
        runner.runtime_mut().drive(FixedTime::DEFAULT_TIMESTEP)?;
    }
    let boarding = samples.steps(&mut runner, 3, FixedTime::DEFAULT_TIMESTEP)?;
    let world = runner.runtime().world();
    let ferry = world.resource::<crate::ferry::Ferry>();
    if !ferry.riders.iter().any(|&e| {
        world
            .get::<NavAgent3d>(e)
            .unwrap()
            .active_off_mesh_link()
            .is_some_and(|link| link.id == ferry.plank)
    }) {
        return Err("no passenger on the gangplank".into());
    }
    save_capture(
        out_dir,
        "ferry_boarding.png",
        &runner.readback_primary(&boarding)?,
    )?;
    drop(boarding);
    runner.runtime_mut().apply_command(|world: &mut World| {
        let mut state = world.resource_mut::<simulation::TideportSimulation>();
        state.sim_seconds = 510.;
        state.bridge.target_closed = true;
        state.time_scale = 4.;
    })?;
    // Keep these passengers live across the departure instead of seeking the spline.
    let mut draining = false;
    for _ in 0..300 {
        runner.runtime_mut().drive(FixedTime::DEFAULT_TIMESTEP)?;
        let world = runner.runtime().world();
        let plank = world.resource::<crate::ferry::Ferry>().plank;
        draining |= world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(plank)
            == Some(OffMeshLinkPolicy::DrainOnly);
        if world
            .resource::<simulation::TideportSimulation>()
            .ferry
            .distance
            >= 15.5
        {
            break;
        }
    }
    runner.runtime_mut().apply_command(|world: &mut World| {
        world
            .resource_mut::<simulation::TideportSimulation>()
            .time_scale = 1.;
    })?;
    let sailing = samples.steps(&mut runner, 8, FixedTime::DEFAULT_TIMESTEP)?;
    let world = runner.runtime().world();
    let ferry = world.resource::<crate::ferry::Ferry>();
    if !draining
        || world
            .resource::<simulation::TideportSimulation>()
            .ferry
            .distance
            < 15.5
        || world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(ferry.plank)
            != Some(OffMeshLinkPolicy::Closed)
        || !ferry
            .riders
            .iter()
            .all(|&e| crate::ferry::aboard(world.get::<NavAgent3d>(e).unwrap()))
    {
        return Err("incomplete ferry departure".into());
    }
    save_capture(
        out_dir,
        "ferry_sailing.png",
        &runner.readback_primary(&sailing)?,
    )?;
    println!(
        "Verified deterministic 512-resident round trip, Sim-LOD migration, seven readbacks, and steady-state zero new buffers/textures/pipelines"
    );
    let timing = runner.timing_summary();
    println!("{timing}");
    runner.finish()?;
    let path = out_dir.map(|dir| dir.join("tideport-benchmark.json"));
    TideportBenchmarkReport {
        scenario: "tideport/verify",
        adapter: &info,
        quality: "high",
        ablations: &[],
        extent: EXTENT,
        target_fps: None,
        warmup_frames: WARMUP_FRAMES,
        samples: &samples,
        timing: &timing,
    }
    .emit(path.as_deref())?;
    Ok(())
}

fn set_capture_state(world: &mut World, raised: bool, preset: u8) {
    let seconds = if raised { 555.0 } else { 0.0 };
    set_capture_state_at(world, seconds, raised, preset);
}

fn set_capture_state_at(world: &mut World, seconds: f32, raised: bool, preset: u8) {
    {
        let mut simulation = world.resource_mut::<simulation::TideportSimulation>();
        simulation.sim_seconds = seconds;
        simulation.tide_height = (seconds / 720.0).clamp(0.0, 1.0);
        simulation.bridge.target_closed = raised;
        simulation
            .bridge
            .set_progress(if raised { 1.0 } else { 0.0 });
        simulation.train.distance = if raised {
            simulation::TRAIN_HOLD_DISTANCE
        } else {
            22.0
        };
        simulation.ferry.distance = if raised { 15.5 } else { 0.0 };
        simulation.train_status = if raised {
            simulation::TRAIN_WAITING
        } else {
            simulation::TRAIN_APPROACHING
        };
        simulation.ferry_status = if raised {
            simulation::FERRY_SAILING
        } else {
            simulation::FERRY_WAITING
        };
        simulation.camera_preset = preset;
    }
    simulation::step_bridge(world, 0.0);
    crate::world::update_weather(world, seconds);
    crate::ferry::Boarding::stage(world, world.resource(), None).expect("capture ferry staging")(
        world,
    );
    crate::scene_visuals::sync(world);
    crate::scene_visuals::update_camera(world);
}

pub fn run_bench(extent: Extent2d, frames: u64, resolution: DynamicResolutionConfig) -> DemoResult {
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
    if resolution.enabled {
        let app = builder.app_mut();
        app.insert_resource(resolution)?
            .insert_resource(DynamicResolutionController::default())?;
        let world = app.world_mut()?;
        let handles = *world.resource::<crate::world::TideportWorld>();
        let request = TemporalUpscaler {
            scale: RenderScalePolicy::Dynamic {
                min: resolution.min_scale,
                max: resolution.max_scale,
            },
            ..Default::default()
        };
        world.entity_mut(handles.camera).insert(request);
        if let Some(rig) = world.get::<WaterPlanarReflectionRig3d>(handles.reflection_rig) {
            let camera = rig.camera_entity;
            world.entity_mut(camera).insert(request);
        }
    }
    let mut runner = builder.start()?;
    let raster_bytes = u64::from(extent.width) * u64::from(extent.height) * 128;
    runner.renderer_mut().set_idle_texture_budget_bytes(
        raster_bytes.max(nara::render_wgpu::TextureCache::DEFAULT_IDLE_BUDGET_BYTES),
    );
    if resolution.enabled {
        adaptive_bench(&mut runner, image, frames, resolution)?;
    } else {
        runner.step_frames(frames, FixedTime::DEFAULT_TIMESTEP)?;
    }
    let timing = runner.timing_summary();
    println!("{timing}");
    #[cfg(feature = "gpu-timestamps")]
    if let Some(gpu) = timing.gpu {
        println!("gpu_equivalent_fps={:.2}", 1.0 / gpu.median.as_secs_f64());
    }
    #[cfg(not(feature = "gpu-timestamps"))]
    println!("gpu_equivalent_fps=unavailable (GPU timestamps disabled)");
    runner.finish()?;
    Ok(())
}

fn adaptive_bench(
    runner: &mut OffscreenRunner,
    image: RenderImagePacket,
    frames: u64,
    resolution: DynamicResolutionConfig,
) -> DemoResult {
    let extent = image.extent();
    let mut controller = DynamicResolutionController::default();
    let mut current = extent;
    let warmup_until = WARMUP_FRAMES;
    let mut measured = 0;
    while measured < frames {
        let start = Instant::now();
        let output = runner.step(FixedTime::DEFAULT_TIMESTEP)?;
        if runner.frame_index() > warmup_until {
            measured += 1;
        }
        // step waits for submission completion, including on untimed adapters.
        #[cfg(feature = "gpu-timestamps")]
        let gpu = runner
            .renderer()
            .gpu_timings_for_submission(output.report.ticket.ticket())
            .map(|(timing, _)| timing.duration)
            .filter(|duration| !duration.is_zero());
        drop(output);
        #[cfg(feature = "gpu-timestamps")]
        let elapsed = gpu.unwrap_or_else(|| start.elapsed());
        #[cfg(not(feature = "gpu-timestamps"))]
        let elapsed = start.elapsed();
        controller.record_gpu_frame_ms(&resolution, elapsed.as_secs_f32() * 1000.0);
        let (width, height) = controller.scaled_extent(extent.width, extent.height);
        let next = Extent2d { width, height };
        if current != next && measured < frames {
            let feedback = controller.clone();
            let change = runner
                .runtime_mut()
                .apply_command(move |world: &mut World| {
                    world.insert_resource(feedback);
                })?;
            if let Some(fault) = change.post_operation_fault {
                return Err(nara::app::RuntimeScopeError::Faulted { fault }.into());
            }
            current = next;
        }
    }
    println!(
        "dyn_res_scale={:.3} ema_gpu_ms={:.2} requested_extent={}x{}",
        controller.current_scale(),
        controller.ema_frame_time_ms().unwrap_or_default(),
        current.width,
        current.height
    );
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
    let mut world = World::new();
    crate::world::install_navigation(&mut world)?;
    world.insert_resource(crate::sim_lod::ResidentEntities::default());
    let snapshot = {
        let mut simulation = world.resource_mut::<simulation::TideportSimulation>();
        simulation.sim_seconds = 560.0;
        simulation.bridge.target_closed = true;
        simulation.bridge.set_progress(0.5);
        simulation.train.distance = 17.25;
        simulation.ferry.distance = 8.75;
        save_state::snapshot(&simulation)?
    };
    if !simulation::has_all_residents(world.resource::<simulation::TideportSimulation>()) {
        return Err("Tideport did not create exactly 512 deterministic residents".into());
    }
    let restored = round_trip_typed_snapshot(&snapshot)?;
    if restored != snapshot {
        return Err("nara_save changed the mid-bridge snapshot during round trip".into());
    }
    if (restored.lift_progress - 0.5).abs() > f32::EPSILON
        || restored.residents.len() != crate::sim_lod::RESIDENT_COUNT
    {
        return Err("mid-bridge snapshot lost exact bridge or resident state".into());
    }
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
