//! Headless verification and per-pass timing on the same scene used by the windowed host.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::{GpuContext, OffscreenRunnerBuilder, OffscreenRunnerConfig, write_rgba8_png},
};

use crate::{
    DemoResult,
    scene::{self, Ocean, Preset, SceneHandles},
    showcase_verify::submission_timeout,
    verification::{verify_origin_rebase, verify_temporal_shimmer},
};

pub const WARMUP_FRAMES: u64 = 30;
pub const VERIFY_FRAMES: u64 = 8;
pub const GPU_TIMEOUT: Duration = Duration::from_secs(10);
pub const SOFTWARE_GPU_TIMEOUT: Duration = Duration::from_secs(180);

pub fn gpu_timeout(device_type: nara::render_wgpu::wgpu::DeviceType) -> Duration {
    if device_type == nara::render_wgpu::wgpu::DeviceType::Cpu {
        SOFTWARE_GPU_TIMEOUT
    } else {
        GPU_TIMEOUT
    }
}

pub fn run_verify(out_dir: Option<&Path>) -> DemoResult {
    let start = Instant::now();
    let extent = Extent2d::new(1280, 720).expect("valid 720p extent");
    let glb = scene::export_tree()?;
    verify_glb_container(&glb)?;
    let glb_repeat = scene::export_tree()?;
    if glb != glb_repeat {
        return Err("Sakura GLB export is non-deterministic across repeated calls".into());
    }
    println!(
        "GLB v2 container & determinism verified ({} bytes)",
        glb.len()
    );
    let gpu = request_gpu(extent)?;
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
    }

    let cases = [
        (Preset::Dawn, Ocean::Fft, "archipelago_dawn.png"),
        (Preset::Noon, Ocean::Fft, "archipelago_noon.png"),
        (Preset::Sunset, Ocean::Fft, "archipelago_sunset_godrays.png"),
        (Preset::Night, Ocean::Fft, "archipelago_starry_night.png"),
        (
            Preset::Noon,
            Ocean::Gerstner,
            "archipelago_gerstner_ocean.png",
        ),
    ];
    let mut captures = Vec::with_capacity(cases.len());
    for (preset, ocean, filename) in cases {
        let start_case = Instant::now();
        let image = offscreen_session(&gpu, extent, preset, ocean, Session::Verify(out_dir))?;
        verify_image(filename, &image)?;
        save_capture(out_dir, filename, extent, &image)?;
        println!(
            "Capture verified in {:.3} s",
            start_case.elapsed().as_secs_f64()
        );
        captures.push(image);
    }
    verify_difference(
        "Noon FFT vs noon Gerstner",
        &captures[1],
        &captures[4],
        1.5,
        0.035,
    )?;
    verify_origin_rebase(&gpu, extent, &captures[1], out_dir)?;
    verify_difference(
        "Noon FFT vs starry night",
        &captures[1],
        &captures[3],
        18.0,
        0.50,
    )?;
    println!(
        "Verified five 1280x720 frames, {VERIFY_FRAMES} steady submissions per case, in {:.3} s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

pub fn run_bench(extent: Extent2d, frames: u64, preset: Preset, ocean: Ocean) -> DemoResult {
    let gpu = request_gpu(extent)?;
    offscreen_session(&gpu, extent, preset, ocean, Session::Bench(frames))?;
    Ok(())
}

fn request_gpu(extent: Extent2d) -> DemoResult<GpuContext> {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    let limit = gpu.device().limits().max_texture_dimension_2d;
    if extent.width > limit || extent.height > limit {
        return Err(format!(
            "{}x{} exceeds device texture dimension limit {limit}",
            extent.width, extent.height
        )
        .into());
    }
    println!(
        "Backend: {:?} | {} | {}x{}",
        info.backend, info.name, extent.width, extent.height
    );
    Ok(gpu)
}

enum Session<'a> {
    Verify(Option<&'a Path>),
    Bench(u64),
}

pub fn save_capture(
    out_dir: Option<&Path>,
    filename: &str,
    extent: Extent2d,
    pixels: &[u8],
) -> DemoResult {
    if let Some(dir) = out_dir {
        let path = dir.join(filename);
        write_rgba8_png(&path, extent.width, extent.height, pixels)?;
        println!("Saved {}", path.display());
    }
    Ok(())
}

pub fn offscreen_scene(
    gpu: &GpuContext,
    extent: Extent2d,
    preset: Preset,
    ocean: Ocean,
    diagnostics: bool,
) -> DemoResult<(OffscreenRunnerBuilder, SceneHandles)> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let device_type = gpu.adapter().get_info().device_type;
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP_FRAMES,
        assert_zero_steady_allocations: true,
        gpu_timeout: gpu_timeout(device_type),
        readback_timeout: submission_timeout(
            device_type,
            OffscreenRunnerConfig::default().readback_timeout,
        ),
        diagnostics,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu.clone(), app, extent, config)?;
    let image = builder.primary_image();
    let scene = scene::setup(
        builder.app_mut(),
        RenderTarget::Image(image.image()),
        preset,
        ocean,
        false,
    )?;
    Ok((builder, scene))
}

fn offscreen_session(
    gpu: &GpuContext,
    extent: Extent2d,
    preset: Preset,
    ocean: Ocean,
    session: Session<'_>,
) -> DemoResult<Vec<u8>> {
    let measured_frames = match session {
        Session::Verify(_) => VERIFY_FRAMES,
        Session::Bench(frames) => frames,
    };
    let total_frames = WARMUP_FRAMES
        .checked_add(measured_frames)
        .ok_or("frame count overflows with warmup")?;
    println!(
        "\n{} / {} | warmup {WARMUP_FRAMES}, measure {measured_frames}",
        preset.label(),
        ocean.label()
    );
    let capture = matches!(session, Session::Verify(_));
    let (builder, scene) = offscreen_scene(gpu, extent, preset, ocean, !capture)?;
    let image = builder.primary_image();
    let mut runner = builder.start()?;
    let boat_start = hull_position(runner.runtime().world(), scene.sailboat)?;
    let skiff_start = hull_position(runner.runtime().world(), scene.skiff)?;
    let target = RenderFrameTarget::Image(image);
    let output = runner.step_frames(total_frames, FixedTime::DEFAULT_TIMESTEP)?;
    println!(
        "Draws: {} | recorded world instances: {}",
        output.report.draw_calls(target),
        output.report.world_instances(target)
    );
    let pixels = if capture {
        runner.readback_primary(&output)?
    } else {
        Vec::new()
    };
    drop(output);

    println!("{}", runner.timing_summary());
    println!("Steady allocations: 0 buffer calls, 0 texture calls ({measured_frames} frames)");
    if let Session::Verify(out_dir) = session {
        verify_boats(runner.runtime().world(), &scene, boat_start, skiff_start)?;
        if preset == Preset::Noon && matches!(ocean, Ocean::Fft) {
            verify_temporal_shimmer(&mut runner, image, &scene, out_dir)?;
            verify_live_transitions(&mut runner, &scene, &pixels)?;
        }
        if preset == Preset::Noon {
            verify_lagoon_circuit(runner.runtime_mut(), &scene, skiff_start)?;
        }
    }
    runner.finish()?;
    Ok(pixels)
}

fn hull_position(world: &World, hull: Entity) -> DemoResult<Vec3> {
    Ok(world
        .get::<Transform>(hull)
        .ok_or("missing hull pose")?
        .translation)
}

fn verify_boats(
    world: &World,
    scene: &SceneHandles,
    sailboat_start: Vec3,
    skiff_start: Vec3,
) -> DemoResult {
    if !matches!(
        world.get::<Collider3d>(scene.terrain),
        Some(Collider3d::Heightfield { .. })
    ) {
        return Err("terrain heightfield collider was not installed".into());
    }
    let (draft, upright) = verify_floating(world, scene, scene.sailboat)?;
    let (skiff_draft, _) = verify_floating(world, scene, scene.skiff)?;
    let sailboat = hull_position(world, scene.sailboat)?;
    let travelled =
        Vec2::new(sailboat.x - sailboat_start.x, sailboat.z - sailboat_start.z).length();
    let skiff = hull_position(world, scene.skiff)?;
    let drift = Vec2::new(skiff.x - skiff_start.x, skiff.z - skiff_start.z).length();
    let has_wake = world
        .resource::<WorldInteractorState3d>()
        .rows()
        .iter()
        .any(|row| {
            let velocity = Vec3::from_slice(&row.velocity_strength);
            row.params[1] > 0.0 && Vec2::new(velocity.x, velocity.z).length() > 2.0
        });
    if travelled < 1.8 || drift > 0.9 || !has_wake {
        return Err(format!("boat verification failed: sailboat travel {travelled:.3} m, skiff drift {drift:.3} m, moving wake {has_wake}").into());
    }
    println!(
        "Physics: sailboat travelled {travelled:.3} m, waterline offset {draft:+.3} m, upright {upright:.3} | skiff drift {drift:.3} m, waterline offset {skiff_draft:+.3} m"
    );
    Ok(())
}

fn verify_floating(world: &World, scene: &SceneHandles, hull: Entity) -> DemoResult<(f32, f32)> {
    let pose = world.get::<Transform>(hull).ok_or("missing hull pose")?;
    let floater = world
        .get::<WaterFloater3d>(hull)
        .ok_or("missing hull flotation probes")?;
    let water = world.get::<Water3d>(scene.water).ok_or("missing ocean")?;
    let transform = world
        .get::<GlobalTransform>(scene.water)
        .ok_or("missing ocean pose")?;
    let time = world.resource::<FixedTime>().elapsed().as_secs_f64();
    let wind = WorldWind3d::from_world(world).ok_or("missing world wind")?;
    let offsets = floater.probe_offsets();
    let (height_sum, samples) = offsets
        .iter()
        .filter_map(|point| {
            let probe = pose.translation + pose.rotation * *point;
            water.sample_transformed_surface_with_wind(
                transform.affine(),
                Vec2::new(probe.x, probe.z),
                time,
                Some(wind),
            )
        })
        .fold((0.0, 0), |(sum, count), sample| {
            (sum + sample.height, count + 1)
        });
    if samples == 0 || samples < offsets.len().div_ceil(2) {
        return Err(format!(
            "hull {hull:?} has only {samples} solvable flotation probes at {time:.3} s ({:?})",
            pose.translation
        )
        .into());
    }
    let offset = pose.translation.y - height_sum / samples as f32;
    let upright = (pose.rotation * Vec3::Y).y;
    if !(-0.90..=1.25).contains(&offset) || !(0.77..=1.001).contains(&upright) {
        return Err(format!("hull {hull:?} lost flotation at {time:.3} s: waterline offset={offset:.3} m, upright={upright:.3}").into());
    }
    Ok((offset, upright))
}

fn verify_lagoon_circuit(
    runtime: &mut RuntimeInstance,
    scene: &SceneHandles,
    skiff_start: Vec3,
) -> DemoResult {
    let start = Instant::now();
    let field = &runtime
        .world()
        .get::<nara::world3d::Terrain3d>(scene.terrain)
        .ok_or("missing island")?
        .heightfield;
    let field = field.clone();
    let mut previous_boat = hull_position(runtime.world(), scene.sailboat)?;
    let mut total_distance = 0.0_f32;
    // The route takes about 24.6 virtual seconds to complete at its authored angular speed.
    for _ in 0..300 {
        runtime.drive(FixedTime::DEFAULT_TIMESTEP * 5)?;
        let world = runtime.world();
        verify_floating(world, scene, scene.sailboat)?;
        verify_floating(world, scene, scene.skiff)?;
        let boat = hull_position(world, scene.sailboat)?;
        total_distance += Vec2::new(boat.x - previous_boat.x, boat.z - previous_boat.z).length();
        previous_boat = boat;
        let skiff = hull_position(world, scene.skiff)?;
        let bed = field
            .sample_height(boat.x, boat.z)
            .ok_or("sailboat left the lagoon grid")?;
        let drift = Vec2::new(skiff.x - skiff_start.x, skiff.z - skiff_start.z).length();
        if bed > -1.15 || drift > 1.65 {
            return Err(format!("lagoon circuit grounded or broke mooring at {boat:?}: bed {bed:.3} m, skiff drift {drift:.3} m").into());
        }
    }
    if total_distance < 40.0 {
        return Err(format!(
            "sailboat stalled during 25 s circuit: only travelled {total_distance:.2} m"
        )
        .into());
    }
    println!(
        "25 s physics circuit passed ({total_distance:.1} m sailed, {:.3} s wall)",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn verify_glb_container(glb: &[u8]) -> DemoResult {
    if glb.len() < 28 || !glb.starts_with(b"glTF") {
        return Err("GLB missing glTF magic or header".into());
    }
    let version = u32::from_le_bytes(glb[4..8].try_into().unwrap());
    let total_len = u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize;
    let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    if version != 2
        || total_len != glb.len()
        || &glb[16..20] != b"JSON"
        || 20 + json_len > glb.len()
    {
        return Err(format!(
            "invalid GLB v2 layout: version={version}, declared={total_len}, actual={}, json_len={json_len}",
            glb.len()
        )
        .into());
    }
    let json = std::str::from_utf8(&glb[20..20 + json_len])?;
    if !json.contains("\"meshes\"")
        || !json.contains("\"materials\"")
        || !json.contains("image/png")
    {
        return Err(
            "GLB JSON chunk missing expected meshes, materials, or embedded PNG textures".into(),
        );
    }
    Ok(())
}

fn step_transition(
    runner: &mut OffscreenRunner,
    label: &str,
    (warmup, steady): (u64, u64),
) -> DemoResult<Vec<u8>> {
    runner.warm_up_again(warmup);
    let output = runner
        .step_frames(warmup + steady, FixedTime::DEFAULT_TIMESTEP)
        .map_err(|error| format!("live transition `{label}`: {error}"))?;
    Ok(runner.readback_primary(&output)?)
}

fn verify_live_transitions(
    runner: &mut OffscreenRunner,
    scene: &SceneHandles,
    noon_fft_pixels: &[u8],
) -> DemoResult {
    // 1. Live FFT -> Gerstner ocean toggle on the active scene.
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| -> DemoResult {
                let mut water = world
                    .get_mut::<Water3d>(scene.water)
                    .ok_or("missing ocean during live transition")?;
                water.wave_model = Ocean::Gerstner.model();
                Ok(())
            })
        })?
        .output?;
    let gerstner_pixels = step_transition(runner, "FFT->Gerstner", (6, 4))?;
    verify_difference(
        "Live toggle FFT -> Gerstner",
        noon_fft_pixels,
        &gerstner_pixels,
        1.5,
        0.035,
    )?;
    verify_floating(runner.runtime().world(), scene, scene.sailboat)?;

    // 2. Live Gerstner -> FFT ocean restore.
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| -> DemoResult {
                let mut water = world
                    .get_mut::<Water3d>(scene.water)
                    .ok_or("missing ocean during FFT restore")?;
                water.wave_model = Ocean::Fft.model();
                Ok(())
            })
        })?
        .output?;
    let _restored_fft = step_transition(runner, "Gerstner->FFT", (6, 4))?;
    verify_floating(runner.runtime().world(), scene, scene.sailboat)?;

    // 3. Fixed-camera live Noon -> Night transition (isolating lighting + auto-exposure delta).
    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            let mut query = world.query::<(&mut Camera, &mut DayNightCycle3d)>();
            for (mut camera, mut cycle) in query.iter_mut(world) {
                cycle.time_of_day_hours = Preset::Night.hour();
                camera.reset_history();
            }
        });
    })?;
    let fixed_night_pixels = step_transition(runner, "Noon->Night fixed camera", (16, 4))?;
    verify_difference(
        "Fixed-camera live Noon -> Night",
        noon_fft_pixels,
        &fixed_night_pixels,
        12.0,
        0.35,
    )?;

    // Restore Noon before proceeding to the 25 s physics circuit.
    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            let mut query = world.query::<(&mut Camera, &mut DayNightCycle3d)>();
            for (mut camera, mut cycle) in query.iter_mut(world) {
                cycle.time_of_day_hours = Preset::Noon.hour();
                camera.reset_history();
            }
        });
    })?;
    let _ = step_transition(runner, "Night->Noon restore", (8, 2))?;
    println!(
        "Live state transitions passed: FFT<->Gerstner & fixed-camera Noon->Night (0 steady allocations)"
    );
    Ok(())
}

pub fn verify_image(label: &str, rgba: &[u8]) -> DemoResult {
    let (pixels, []) = rgba.as_chunks::<4>() else {
        return Err(format!("{label}: incomplete RGBA8 readback").into());
    };
    if pixels.len() != 1280 * 720 {
        return Err(format!("{label}: expected 921600 pixels, read {}", pixels.len()).into());
    }
    let mut histogram = [0usize; 256];
    let (mut chromatic, mut opaque) = (0, 0);
    for &[r, g, b, a] in pixels {
        let luma = (54 * usize::from(r) + 183 * usize::from(g) + 19 * usize::from(b)) / 256;
        histogram[luma] += 1;
        chromatic += usize::from(r.max(g).max(b) - r.min(g).min(b) >= 20);
        opaque += usize::from(a >= 250);
    }
    let n = pixels.len() as f64;
    let ratio = |count: usize| count as f64 / n;
    let black = ratio(histogram[..=6].iter().sum());
    let white = ratio(histogram[246..].iter().sum());
    let p10 = luminance_percentile(&histogram, pixels.len() / 10);
    let p90 = luminance_percentile(&histogram, pixels.len() * 9 / 10);
    let chromatic = ratio(chromatic);
    println!(
        "{label}: luma p10={p10}, p90={p90}, near-black={:.2}%, near-white={:.2}%, chromatic={:.2}%",
        black * 100.0,
        white * 100.0,
        chromatic * 100.0
    );
    if black > 0.60 || white > 0.22 || p90 - p10 < 23 || chromatic < 0.075 || ratio(opaque) < 0.99 {
        return Err(format!("{label}: insufficient exposure, color, or coverage").into());
    }
    Ok(())
}

fn luminance_percentile(histogram: &[usize; 256], rank: usize) -> usize {
    let mut accumulated = 0;
    for (value, count) in histogram.iter().enumerate() {
        accumulated += count;
        if accumulated >= rank {
            return value;
        }
    }
    255
}

fn verify_difference(
    label: &str,
    first: &[u8],
    second: &[u8],
    min_mae: f64,
    min_changed: f64,
) -> DemoResult {
    let count = first.len() / 4;
    let (mut total, mut changed, mut maximum) = (0u64, 0usize, 0u8);
    for (a, b) in first
        .as_chunks::<4>()
        .0
        .iter()
        .zip(second.as_chunks::<4>().0)
    {
        let diffs = [
            a[0].abs_diff(b[0]),
            a[1].abs_diff(b[1]),
            a[2].abs_diff(b[2]),
        ];
        let peak = diffs[0].max(diffs[1]).max(diffs[2]);
        total += diffs.into_iter().map(u64::from).sum::<u64>();
        changed += usize::from(peak > 12);
        maximum = maximum.max(peak);
    }
    let mae = total as f64 / (3.0 * count as f64);
    let changed_ratio = changed as f64 / count as f64;
    println!(
        "{label}: RGB MAE={mae:.3}/255, max={maximum}, pixels with a channel delta >12 = {changed}/{count} ({:.3}%)",
        100.0 * changed_ratio
    );
    if mae < min_mae || changed_ratio < min_changed {
        return Err(format!("{label}: captures are too similar").into());
    }
    Ok(())
}
