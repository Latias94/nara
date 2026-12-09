//! Headless verification and per-pass timing on the same scene used by the windowed host.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::{ExtractedViews, RenderFrameBuilder, RenderFrameTarget},
    render_wgpu::{
        GpuContext, RenderDiagnostics, RenderFrameOutput, RenderPassRegistry, Renderer, poll_gpu,
        readback_rgba8, wgpu, write_rgba8_png,
    },
    world3d::{Water3d, WaterFloater3d, WorldInteractorState3d},
};

use crate::{
    DemoResult,
    scene::{self, Ocean, Preset, SceneHandles},
};

const WARMUP_FRAMES: u64 = 30;
const VERIFY_FRAMES: u64 = 8;
const GPU_TIMEOUT: Duration = Duration::from_secs(10);

pub fn run_verify(out_dir: &Path) -> DemoResult {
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
    fs::create_dir_all(out_dir)?;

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
        let image = offscreen_session(&gpu, extent, VERIFY_FRAMES, preset, ocean, true)?;
        verify_image(filename, &image)?;
        let path = out_dir.join(filename);
        write_rgba8_png(&path, extent.width, extent.height, &image)?;
        println!(
            "Saved {} ({:.3} s)",
            path.display(),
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
    offscreen_session(&gpu, extent, frames, preset, ocean, false)?;
    Ok(())
}

fn request_gpu(extent: Extent2d) -> DemoResult<GpuContext> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let gpu = GpuContext::request(instance, None)?;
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

fn offscreen_session(
    gpu: &GpuContext,
    extent: Extent2d,
    measured_frames: u64,
    preset: Preset,
    ocean: Ocean,
    capture: bool,
) -> DemoResult<Vec<u8>> {
    let total_frames = WARMUP_FRAMES
        .checked_add(measured_frames)
        .ok_or("frame count overflows with warmup")?;
    let label = format!("{} / {}", preset.label(), ocean.label());
    println!("\n{label} | warmup {WARMUP_FRAMES}, measure {measured_frames}");
    let mut renderer = Renderer::new(gpu.clone());
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;

    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    app.world_mut()?
        .resource_mut::<RenderImageTargets>()
        .insert(image);
    let mut diagnostics = RenderDiagnostics::default();
    diagnostics.set_enabled(true);
    app.insert_resource(diagnostics)?;
    let scene = scene::setup(
        &mut app,
        RenderTarget::Image(image.image()),
        preset,
        ocean,
        false,
    )?;
    *renderer.passes_mut() = app
        .world_mut()?
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;

    let mut runtime = RuntimeInstance::start(app)?;
    let boat_start = hull_position(runtime.world(), scene.sailboat)?;
    let skiff_start = hull_position(runtime.world(), scene.skiff)?;
    let mut pixels = Vec::new();
    let mut samples = FrameSamples::default();
    let target = RenderFrameTarget::Image(image);
    for index in 1..=total_frames {
        let start = Instant::now();
        runtime.drive(FixedTime::DEFAULT_TIMESTEP)?;
        let output = render(&mut renderer, &runtime, index)?;
        let cpu_time = start.elapsed();
        if index > WARMUP_FRAMES {
            let work = output.report.work;
            if work.created_buffer_calls != 0 || work.created_texture_calls != 0 {
                return Err(format!(
                    "{label}: steady frame {index} allocated GPU resources: {work:?}"
                )
                .into());
            }
        }

        poll_gpu(gpu, Some(output.report.submission.clone()), GPU_TIMEOUT)?;
        renderer.poll_gpu()?;
        if index > WARMUP_FRAMES {
            samples.record(&renderer, index, cpu_time, !capture);
        }
        if index == total_frames {
            println!(
                "Draws: {} | recorded world instances: {}",
                output.report.draw_calls(target),
                output.report.world_instances(target)
            );
            if capture {
                let (_, result) = output
                    .images
                    .iter()
                    .find(|(packet, _)| packet.image() == image.image())
                    .ok_or("missing offscreen output")?;
                pixels = readback_rgba8(
                    gpu,
                    result.native_texture().ok_or("GPU lost during readback")?,
                )?;
            }
        }
    }

    renderer.check_errors()?;
    samples.print();
    println!("Steady allocations: 0 buffer calls, 0 texture calls ({measured_frames} frames)");
    if capture {
        verify_boats(runtime.world(), &scene, boat_start, skiff_start)?;
        if preset == Preset::Noon && matches!(ocean, Ocean::Fft) {
            verify_live_transitions(
                gpu,
                &mut renderer,
                &mut runtime,
                &scene,
                image,
                &pixels,
                total_frames,
            )?;
        }
        if preset == Preset::Noon {
            verify_lagoon_circuit(&mut runtime, &scene, skiff_start)?;
        }
    }
    runtime.finish()?;
    Ok(pixels)
}

fn render(
    renderer: &mut Renderer,
    runtime: &RuntimeInstance,
    frame_index: u64,
) -> DemoResult<RenderFrameOutput> {
    let world = runtime.world();
    let views = world.resource::<ExtractedViews>();
    let mut builder = RenderFrameBuilder::new(runtime.generation().into(), frame_index, views);
    builder.add_image_targets(views.image_targets());
    Ok(renderer.render_frame(world, &builder.build()?, &[])?)
}

fn hull_position(world: &World, hull: Entity) -> DemoResult<Vec3> {
    Ok(world
        .get::<Transform3d>(hull)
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
    let pose = world.get::<Transform3d>(hull).ok_or("missing hull pose")?;
    let floater = world
        .get::<WaterFloater3d>(hull)
        .ok_or("missing hull flotation probes")?;
    let water = world.get::<Water3d>(scene.water).ok_or("missing ocean")?;
    let transform = world
        .get::<GlobalTransform3d>(scene.water)
        .ok_or("missing ocean pose")?;
    let time = world.resource::<FixedTime>().elapsed().as_secs_f64();
    let wind = WorldWind3d::from_world(world).ok_or("missing world wind")?;
    let (height_sum, samples) = floater
        .sample_points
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
    if samples == 0 || samples < floater.sample_points.len().div_ceil(2) {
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
    gpu: &GpuContext,
    renderer: &mut Renderer,
    runtime: &mut RuntimeInstance,
    image: RenderImagePacket,
    frame_index: &mut u64,
    label: &str,
    (warmup, steady): (u64, u64),
) -> DemoResult<Vec<u8>> {
    let mut last_pixels = Vec::new();
    for step in 1..=(warmup + steady) {
        *frame_index += 1;
        runtime.drive(FixedTime::DEFAULT_TIMESTEP)?;
        let output = render(renderer, runtime, *frame_index)?;
        if step > warmup {
            let work = output.report.work;
            if work.created_buffer_calls != 0 || work.created_texture_calls != 0 {
                return Err(format!(
                    "live transition `{label}` frame {step} allocated GPU resources: {work:?}"
                )
                .into());
            }
        }
        poll_gpu(gpu, Some(output.report.submission.clone()), GPU_TIMEOUT)?;
        renderer.poll_gpu()?;
        if step == warmup + steady {
            let (_, result) = output
                .images
                .iter()
                .find(|(packet, _)| packet.image() == image.image())
                .ok_or("missing offscreen output during live transition")?;
            last_pixels = readback_rgba8(
                gpu,
                result.native_texture().ok_or("GPU lost during readback")?,
            )?;
        }
    }
    renderer.check_errors()?;
    Ok(last_pixels)
}

fn verify_live_transitions(
    gpu: &GpuContext,
    renderer: &mut Renderer,
    runtime: &mut RuntimeInstance,
    scene: &SceneHandles,
    image: RenderImagePacket,
    noon_fft_pixels: &[u8],
    mut frame_index: u64,
) -> DemoResult {
    // 1. Live FFT -> Gerstner ocean toggle on the active scene.
    runtime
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
    let gerstner_pixels = step_transition(
        gpu,
        renderer,
        runtime,
        image,
        &mut frame_index,
        "FFT->Gerstner",
        (6, 4),
    )?;
    verify_difference(
        "Live toggle FFT -> Gerstner",
        noon_fft_pixels,
        &gerstner_pixels,
        1.5,
        0.035,
    )?;
    verify_floating(runtime.world(), scene, scene.sailboat)?;

    // 2. Live Gerstner -> FFT ocean restore.
    runtime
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
    let _restored_fft = step_transition(
        gpu,
        renderer,
        runtime,
        image,
        &mut frame_index,
        "Gerstner->FFT",
        (6, 4),
    )?;
    verify_floating(runtime.world(), scene, scene.sailboat)?;

    // 3. Fixed-camera live Noon -> Night transition (isolating lighting + auto-exposure delta).
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            let mut query = world.query::<(&mut Camera3d, &mut DayNightCycle3d)>();
            for (mut camera, mut cycle) in query.iter_mut(world) {
                cycle.time_of_day_hours = Preset::Night.hour();
                camera.reset_history();
            }
        });
    })?;
    let fixed_night_pixels = step_transition(
        gpu,
        renderer,
        runtime,
        image,
        &mut frame_index,
        "Noon->Night fixed camera",
        (16, 4),
    )?;
    verify_difference(
        "Fixed-camera live Noon -> Night",
        noon_fft_pixels,
        &fixed_night_pixels,
        12.0,
        0.35,
    )?;

    // Restore Noon before proceeding to the 25 s physics circuit.
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            let mut query = world.query::<(&mut Camera3d, &mut DayNightCycle3d)>();
            for (mut camera, mut cycle) in query.iter_mut(world) {
                cycle.time_of_day_hours = Preset::Noon.hour();
                camera.reset_history();
            }
        });
    })?;
    let _ = step_transition(
        gpu,
        renderer,
        runtime,
        image,
        &mut frame_index,
        "Night->Noon restore",
        (8, 2),
    )?;
    println!(
        "Live state transitions passed: FFT<->Gerstner & fixed-camera Noon->Night (0 steady allocations)"
    );
    Ok(())
}

#[derive(Default)]
struct FrameSamples {
    cpu: Vec<Duration>,
    gpu: Vec<Duration>,
    pass_order: Vec<&'static str>,
    passes: BTreeMap<&'static str, Vec<Duration>>,
}

impl FrameSamples {
    fn record(&mut self, renderer: &Renderer, frame_index: u64, cpu: Duration, per_pass: bool) {
        self.cpu.push(cpu);
        if let Some(timing) = renderer
            .latest_gpu_timing()
            .filter(|timing| timing.frame_index == frame_index)
        {
            self.gpu.push(timing.duration);
        }
        if per_pass
            && let Some(timing) = renderer
                .latest_gpu_pass_timings()
                .filter(|timing| timing.frame.frame_index == frame_index)
        {
            for pass in timing.passes.iter() {
                if let Some(duration) = pass.duration {
                    let key = pass.id.0;
                    self.passes
                        .entry(key)
                        .or_insert_with(|| {
                            self.pass_order.push(key);
                            Vec::new()
                        })
                        .push(duration);
                }
            }
        }
    }

    fn print(&mut self) {
        println!(
            "CPU frame: {} | GPU total: {}",
            timings(&mut self.cpu),
            timings(&mut self.gpu)
        );
        for key in &self.pass_order {
            if let Some(pass) = self.passes.get_mut(key) {
                println!("  {key:<32} {}", timings(pass));
            }
        }
    }
}

fn timings(samples: &mut [Duration]) -> String {
    if samples.is_empty() {
        return "unavailable".into();
    }
    samples.sort_unstable();
    let count = samples.len();
    let mean = samples.iter().map(Duration::as_secs_f64).sum::<f64>() * 1000.0 / count as f64;
    let percentile = |q: usize| samples[(count * q).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    format!(
        "mean={mean:.3} ms, p50={:.3} ms, p95={:.3} ms, p99={:.3} ms (n={count})",
        percentile(50),
        percentile(95),
        percentile(99)
    )
}

fn verify_image(label: &str, rgba: &[u8]) -> DemoResult {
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
