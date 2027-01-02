//! Persistent offscreen qualification runs for the showcase.

#[path = "frametime.rs"]
mod frametime;
use frametime::{BenchmarkReport, Samples};

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_core::ImageTargetState,
    render_wgpu::{
        OffscreenRunnerConfig, RenderFrameOutput, SteadyStateBudget, TextureReadback,
        WgpuImageOutput, wgpu, write_rgba8_png,
    },
};

use crate::{
    DemoResult, ShowcaseQuality,
    seasons::{SeasonController, SeasonId, TimeOfDay},
    setup_world,
    showcase_verify::submission_timeout,
    sync_world_now,
    world_layout::CameraShotKind,
};

pub const WARMUP_FRAMES: u64 = 16;
const CPU_WARMUP_FRAMES: u64 = 8;
const SETTLE_FRAMES: u64 = 8;
const CPU_SETTLE_FRAMES: u64 = 3;
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

#[derive(Clone, Copy)]
struct Preset {
    season: f32,
    time: TimeOfDay,
    shot: CameraShotKind,
    raw: bool,
}

impl Preset {
    const fn new(season: SeasonId, time: TimeOfDay, shot: CameraShotKind) -> Self {
        Self {
            season: season.season_t(),
            time,
            shot,
            raw: false,
        }
    }

    fn apply(self, ctrl: &mut SeasonController) {
        ctrl.snap_to(self.season, self.time);
        ctrl.active_shot = self.shot;
        ctrl.painterly_enabled = !self.raw;
        ctrl.ink_enabled = !self.raw;
    }
}

pub fn run_verify(
    out_dir: Option<&Path>,
    quality: ShowcaseQuality,
    report: Option<&Path>,
) -> DemoResult<()> {
    use CameraShotKind::{CreekWalk, HeroPanorama, SeasonWitness};
    use SeasonId::{Autumn, Spring, Summer, Winter};
    use TimeOfDay::{BlueHour, GoldenHour, Noon};

    let start = Instant::now();
    let spring = Preset::new(Spring, Noon, HeroPanorama);
    let captures = [
        ("ghibli_spring_panorama.png", spring),
        (
            "ghibli_summer_creek.png",
            Preset::new(Summer, Noon, CreekWalk),
        ),
        (
            "ghibli_autumn_maple.png",
            Preset::new(Autumn, GoldenHour, HeroPanorama),
        ),
        (
            "ghibli_winter_twilight.png",
            Preset::new(Winter, BlueHour, HeroPanorama),
        ),
        (
            "ghibli_transition_autumn_winter.png",
            Preset {
                season: 2.55,
                ..Preset::new(Autumn, GoldenHour, SeasonWitness)
            },
        ),
        (
            "ghibli_raw_pbr.png",
            Preset {
                raw: true,
                ..Preset::new(Summer, Noon, HeroPanorama)
            },
        ),
    ];
    prepare_output(out_dir)?;
    let (mut runner, target) = build_runner(EXTENT, spring, quality)?;
    let cpu_device =
        runner.renderer().context().adapter().get_info().device_type == wgpu::DeviceType::Cpu;
    warm_up(&mut runner, spring, cpu_device)?;
    let mut samples = Samples::default();
    let mut frames = Vec::with_capacity(captures.len());
    let mut spans = 0;
    for (name, preset) in captures {
        let (pixels, timed) = capture(
            &mut runner,
            target,
            name,
            preset,
            out_dir,
            cpu_device,
            &mut samples,
        )?;
        spans += timed;
        frames.push(pixels);
    }
    for first in 0..frames.len() {
        for second in first + 1..frames.len() {
            if first != 4 && second != 4 {
                require_distinct(
                    captures[first].0,
                    &frames[first],
                    captures[second].0,
                    &frames[second],
                )?;
            }
        }
    }
    // Read back every scrub frame so a transient black frame cannot hide between stills.
    let scrub_seasons: &[f32] = if cpu_device {
        &[0.0, 1.17, 2.33, 3.50, 2.25, 1.00]
    } else {
        &[
            0.0,
            3.5 / 6.0,
            7.0 / 6.0,
            10.5 / 6.0,
            14.0 / 6.0,
            17.5 / 6.0,
            3.5,
            3.0,
            2.5,
            2.0,
            1.5,
            1.0,
        ]
    };
    for (index, &season) in scrub_seasons.iter().enumerate() {
        let preset = Preset { season, ..spring };
        apply_preset(&mut runner, preset, false)?;
        let output = samples.step(&mut runner, STEP)?;
        let pixels = runner.readback_primary(&output)?;
        verify_pixels(
            &pixels,
            &format!("scrub frame {} at {season:.2}", index + 1),
            true,
        )?;
        if verify_reflection(&runner, &output)? == Some(false) {
            return Err("a season snap reused stale reflection history".into());
        }
        spans += verify_timings(&runner, &output, target, preset)?;
    }
    println!(
        "Verified 6 captures and {} live scrub frames in {:.2}s | {spans} timed GPU pass spans | 0 steady buffers, textures, pipelines",
        scrub_seasons.len(),
        start.elapsed().as_secs_f64()
    );
    let timing = runner.timing_summary();
    let info = runner.renderer().context().adapter().get_info();
    runner.finish()?;
    BenchmarkReport {
        scenario: "ghibli_seasons/verify",
        adapter: &info,
        quality: quality.tier.as_str(),
        ablations: &quality.ablations(),
        extent: EXTENT,
        target_fps: None,
        warmup_frames: if cpu_device {
            CPU_WARMUP_FRAMES
        } else {
            WARMUP_FRAMES
        },
        samples: &samples,
        timing: &timing,
    }
    .emit(report)?;
    Ok(())
}

pub fn run_full_matrix(out_dir: Option<&Path>) -> DemoResult<()> {
    use CameraShotKind::{HeroPanorama, IntimateCloseup, SeasonWitness};
    use TimeOfDay::{BlueHour, GoldenHour, Noon};

    let start = Instant::now();
    let initial = Preset::new(SeasonId::Spring, Noon, HeroPanorama);
    prepare_output(out_dir)?;
    let (mut runner, target) = build_runner(EXTENT, initial, ShowcaseQuality::default())?;
    let cpu_device =
        runner.renderer().context().adapter().get_info().device_type == wgpu::DeviceType::Cpu;
    warm_up(&mut runner, initial, cpu_device)?;
    let mut samples = Samples::default();
    for season in SeasonId::ALL {
        for time in [Noon, GoldenHour, BlueHour] {
            for shot in [HeroPanorama, IntimateCloseup] {
                let name = format!(
                    "matrix_{}_{}_{}.png",
                    season.slug(),
                    time.slug(),
                    shot.slug()
                );
                capture(
                    &mut runner,
                    target,
                    &name,
                    Preset::new(season, time, shot),
                    out_dir,
                    cpu_device,
                    &mut samples,
                )?;
            }
        }
    }
    for (i, from) in SeasonId::ALL.into_iter().enumerate() {
        let to = SeasonId::ALL[(i + 1) % SeasonId::ALL.len()];
        for percent in [25, 50, 75] {
            let name = format!(
                "matrix_transition_{}_{}_{percent}.png",
                from.slug(),
                to.slug()
            );
            let preset = Preset {
                season: from.season_t() + percent as f32 / 100.0,
                ..Preset::new(from, GoldenHour, SeasonWitness)
            };
            capture(
                &mut runner,
                target,
                &name,
                preset,
                out_dir,
                cpu_device,
                &mut samples,
            )?;
        }
    }
    for season in [SeasonId::Spring, SeasonId::Winter] {
        let name = format!("matrix_raw_pbr_{}.png", season.slug());
        let preset = Preset {
            raw: true,
            ..Preset::new(season, Noon, HeroPanorama)
        };
        capture(
            &mut runner,
            target,
            &name,
            preset,
            out_dir,
            cpu_device,
            &mut samples,
        )?;
    }
    println!(
        "Verified 38 matrix captures in {:.2}s",
        start.elapsed().as_secs_f64()
    );
    Ok(runner.finish()?)
}

pub struct Benchmark {
    pub extent: Extent2d,
    pub frames: u64,
    pub season: SeasonId,
    pub time: TimeOfDay,
    pub shot: CameraShotKind,
    pub raw_pbr: bool,
    pub quality: ShowcaseQuality,
}

pub fn run_bench(bench: Benchmark, report: Option<&Path>) -> DemoResult<()> {
    let Benchmark {
        extent,
        frames,
        season,
        time,
        shot,
        raw_pbr,
        quality,
    } = bench;
    let preset = Preset {
        raw: raw_pbr,
        ..Preset::new(season, time, shot)
    };
    let (mut runner, target) = build_runner(extent, preset, quality)?;
    let cpu_device =
        runner.renderer().context().adapter().get_info().device_type == wgpu::DeviceType::Cpu;
    let warmup_frames = if cpu_device {
        CPU_WARMUP_FRAMES
    } else {
        WARMUP_FRAMES
    };
    println!(
        "Benchmark {} | {} | {} | {}x{} | quality={} | raw PBR={raw_pbr} | {frames} frames",
        season.label(),
        time.label(),
        shot.label(),
        extent.width,
        extent.height,
        quality.tier,
    );
    // The host can defer image uploads across intermediate warmup submissions.
    runner.step_frames(warmup_frames, STEP)?;
    if quality.dyn_res {
        admission::verify(&runner, target, extent)?;
    }
    let mut totals = [0; 5];
    let mut peaks = [0; 5];
    let mut samples = Samples::default();
    let mut measured_extent = extent;
    let mut intervals = Vec::new();
    let mut refreshed = Vec::new();
    let mut retained = Vec::new();
    for index in 0..frames {
        let start = Instant::now();
        let output = runner.step(STEP)?;
        let elapsed = start.elapsed();
        samples.record(elapsed, &output);
        intervals.push(elapsed);
        if quality.reflections_enabled() {
            if reflection(&runner, &output)?.is_some() {
                refreshed.push(elapsed);
            } else {
                retained.push(elapsed);
            }
        }
        if quality.dyn_res {
            measured_extent = admission::verify(&runner, target, extent)?;
        }
        let work = output.report.work;
        let counts = [
            work.created_buffer_calls,
            work.created_texture_calls,
            work.created_pipeline_calls,
            work.total_bind_group_calls(),
            work.total_uploaded_bytes,
        ];
        for ((total, peak), count) in totals.iter_mut().zip(&mut peaks).zip(counts) {
            *total += count;
            *peak = (*peak).max(count);
        }
        if index + 1 == frames && std::env::var("NARA_RENDER_STATS").as_deref() == Ok("1") {
            print_frame_stats(&mut runner, &output);
        }
    }
    for (label, times) in [
        ("all", intervals),
        ("refresh", refreshed),
        ("retained", retained),
    ] {
        if let Some(stats) = nara::render_wgpu::OffscreenDurationSummary::from_samples(&times) {
            println!(
                "offscreen_step={label} frames={} mean_ms={:.3} p50_ms={:.3} p95_ms={:.3}",
                stats.samples,
                stats.mean_ms,
                stats.median.as_secs_f64() * 1000.,
                stats.p95.as_secs_f64() * 1000.
            );
        } else {
            println!("offscreen_step={label} frames=0");
        }
    }
    for report in runner.renderer().admission_reports() {
        let r = report.resolution.render_rect.extent();
        let d = report.resolution.display_rect.extent();
        println!(
            "view={:?} R={}x{} D={}x{} mode={:?} fallback={:?} versions={} active_submission_bytes={}",
            report.view_id,
            r.width,
            r.height,
            d.width,
            d.height,
            report.resolved.reconstruction,
            report.reason,
            report.resolved.history.version_count(),
            report.bytes
        );
    }
    let timing = runner.timing_summary();
    println!("Offscreen | {timing}");
    if let Some(gpu) = timing.gpu.filter(|gpu| !gpu.median.is_zero()) {
        let gpu_ms = gpu.median.as_secs_f64() * 1000.0;
        println!(
            "gpu_equivalent_fps={:.2} (1000 / GPU timestamp P50 ms, offscreen throughput)",
            1000.0 / gpu_ms
        );
    } else {
        println!("gpu_equivalent_fps=unavailable (no positive GPU timestamp P50)");
    }
    println!(
        "windowed_present_p50_ms=n/a windowed_present_p95_ms=n/a (no swapchain). Run interactively with NARA_RENDER_STATS=1 for Present pacing."
    );
    for ((label, total), peak) in [
        "buffers",
        "textures",
        "pipelines",
        "bind_groups",
        "uploaded_bytes",
    ]
    .into_iter()
    .zip(totals)
    .zip(peaks)
    {
        println!("  {label}: {total} total, {peak} peak/frame");
    }
    let info = runner.renderer().context().adapter().get_info();
    let excluded = runner.frame_index() - frames;
    runner.finish()?;
    let mut ablations = quality.ablations();
    if quality.reflection_every_frame {
        ablations.push("reflection-cadence");
    }
    if raw_pbr {
        ablations.push("raw-pbr");
    }
    BenchmarkReport {
        scenario: &format!(
            "ghibli_seasons/bench/{}/{}/{}",
            season.slug(),
            time.slug(),
            shot.slug()
        ),
        adapter: &info,
        quality: quality.tier.as_str(),
        ablations: &ablations,
        extent: measured_extent,
        target_fps: quality.dyn_res.then_some(quality.target_fps),
        warmup_frames: excluded,
        samples: &samples,
        timing: &timing,
    }
    .emit(report)?;
    Ok(())
}

fn print_frame_stats(runner: &mut OffscreenRunner, output: &RenderFrameOutput) {
    use nara::{
        render_core::{RenderFrameTarget, ViewPipelineId},
        render3d::Gpu3dPass,
    };

    if let Some((_, Some(passes))) = runner
        .renderer()
        .gpu_timings_for_submission(output.report.ticket.ticket())
    {
        for scope in passes.scopes().flat() {
            if matches!(scope.kind, nara::GpuScopeKind::Pass(_))
                && let Some(duration) = scope.gpu_duration
            {
                println!(
                    "last_frame target={:?} pass={} gpu_ms={:.3}",
                    scope.target,
                    scope.label,
                    duration.as_secs_f64() * 1000.0
                );
            }
        }
    }
    let Some(pass) = runner
        .renderer_mut()
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
    else {
        return;
    };
    for (image, _) in &output.images {
        let Some(packet) = output
            .report
            .presented_packet(RenderFrameTarget::Image(*image))
        else {
            continue;
        };
        for view in packet.views() {
            if let Some(stats) = pass.cascade_stats(view.id) {
                println!(
                    "last_frame target={:?} view={:?} {stats:?}",
                    view.target, view.id
                );
            }
        }
    }
}

#[path = "../common/admission.rs"]
mod admission;

fn build_runner(
    extent: Extent2d,
    preset: Preset,
    quality: ShowcaseQuality,
) -> DemoResult<(OffscreenRunner, RenderTarget)> {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    println!(
        "GPU: {} ({:?}, {:?})",
        info.name, info.backend, info.device_type
    );
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let warmup_frames = if info.device_type == wgpu::DeviceType::Cpu {
        CPU_WARMUP_FRAMES
    } else {
        WARMUP_FRAMES
    };
    let defaults = OffscreenRunnerConfig::default();
    let config = OffscreenRunnerConfig {
        warmup_frames,
        assert_zero_steady_allocations: true,
        steady_state_budget: SteadyStateBudget {
            max_pipeline_creations: 0,
            ..Default::default()
        },
        gpu_timeout: submission_timeout(info.device_type, defaults.gpu_timeout),
        readback_timeout: submission_timeout(info.device_type, defaults.readback_timeout),
        diagnostics: true,
        ..defaults
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let mut ctrl = SeasonController::at(preset.season, preset.time);
    preset.apply(&mut ctrl);
    setup_world(
        builder.app_mut(),
        target,
        quality.reflection_extent(),
        ctrl,
        quality,
        false,
    )?;
    let runner = builder.start_with(|renderer, world| -> DemoResult<()> {
        // Only large HDR targets need extra retention. The renderer-local cap can only lower it.
        let pixels = u64::from(extent.width) * u64::from(extent.height);
        if pixels > 1920 * 1080 {
            let mut budget = renderer.effective_memory_budget(world);
            let raster_bytes = pixels.saturating_mul(128);
            if raster_bytes > budget.idle_texture_budget_bytes {
                budget.idle_texture_budget_bytes = raster_bytes;
                world.insert_resource(budget);
            }
        }
        Ok(())
    })?;
    Ok((runner, target))
}

fn warm_up(runner: &mut OffscreenRunner, final_preset: Preset, cpu_device: bool) -> DemoResult<()> {
    // Each first-use branch and both LUT pairs are exercised inside the one warmup window.
    let presets = [
        Preset::new(
            SeasonId::Summer,
            TimeOfDay::Noon,
            CameraShotKind::IntimateCloseup,
        ),
        Preset::new(
            SeasonId::Summer,
            TimeOfDay::Noon,
            CameraShotKind::HeroPanorama,
        ),
        Preset {
            raw: true,
            ..Preset::new(
                SeasonId::Winter,
                TimeOfDay::BlueHour,
                CameraShotKind::HeroPanorama,
            )
        },
        // Warm the transition shot last so every camera shot and peak summer blade tier
        // stay resident inside the retention window through all seasonal captures.
        Preset::new(
            SeasonId::Autumn,
            TimeOfDay::GoldenHour,
            CameraShotKind::SeasonWitness,
        ),
    ];
    let per_preset = if cpu_device { 1 } else { 2 };
    let warmup_frames = if cpu_device {
        CPU_WARMUP_FRAMES
    } else {
        WARMUP_FRAMES
    };
    for preset in presets {
        apply_preset(runner, preset, false)?;
        runner.step_frames(per_preset, STEP)?;
    }
    apply_preset(runner, final_preset, true)?;
    runner.step_frames(warmup_frames - per_preset * presets.len() as u64, STEP)?;
    Ok(())
}

fn apply_preset(
    runner: &mut OffscreenRunner,
    preset: Preset,
    reset_particles: bool,
) -> DemoResult<()> {
    runner
        .runtime_mut()
        .apply_command(move |world: &mut World| {
            let climate = {
                let mut ctrl = world.resource_mut::<SeasonController>();
                preset.apply(&mut ctrl);
                ctrl.climate()
            };
            sync_world_now(world);
            if reset_particles {
                crate::ecosystem::reset_particles_for_climate(world, &climate);
            }
        })?;
    Ok(())
}

fn prepare_output(out_dir: Option<&Path>) -> DemoResult<()> {
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn capture(
    runner: &mut OffscreenRunner,
    target: RenderTarget,
    name: &str,
    preset: Preset,
    out_dir: Option<&Path>,
    cpu_device: bool,
    samples: &mut Samples,
) -> DemoResult<(Vec<u8>, usize)> {
    apply_preset(runner, preset, true)?;
    // Advance surface accumulation toward seasonal equilibrium before the 60 Hz temporal settle.
    let (accum_steps, accum_dt, settle_frames) = if cpu_device {
        (2, Duration::from_millis(400), CPU_SETTLE_FRAMES)
    } else {
        (4, Duration::from_millis(200), SETTLE_FRAMES)
    };
    // A snap starts a refresh cycle. Check two complete
    // cycles even on the shorter CPU path, without holding leases across steps.
    let quality = *runner.runtime().world().resource::<ShowcaseQuality>();
    let total = accum_steps + settle_frames;
    for frame in 0..4 {
        let dt = if frame < accum_steps { accum_dt } else { STEP };
        let output = samples.step(runner, dt)?;
        let refreshed = verify_reflection(runner, &output)?;
        let expected = quality.reflection_every_frame || frame % 2 == 0;
        if quality.reflections_enabled() && refreshed != Some(expected) {
            return Err(format!("unexpected reflection cadence at step {} after snap: expected refresh={expected}, got {refreshed:?}", frame + 1).into());
        }
    }
    let output = samples.steps(runner, total - 4, STEP)?;
    let refreshed = verify_reflection(runner, &output)?;
    if quality.reflections_enabled()
        && refreshed != Some(quality.reflection_every_frame || total % 2 == 1)
    {
        return Err("unexpected reflection cadence on the settled frame".into());
    }
    let pixels = runner.readback_primary(&output)?;
    let spans = verify_timings(runner, &output, target, preset)?;
    verify_pixels(&pixels, name, true)?;
    if let Some(dir) = out_dir {
        let path = dir.join(name);
        write_rgba8_png(&path, EXTENT.width, EXTENT.height, &pixels)?;
        println!("Saved {}", path.display());
    }
    Ok((pixels, spans))
}

impl ShowcaseQuality {
    fn reflections_enabled(self) -> bool {
        !self.skip_water && !self.skip_reflection && self.tier.planar_reflection_enabled()
    }
}

fn verify_reflection(
    runner: &OffscreenRunner,
    output: &RenderFrameOutput,
) -> DemoResult<Option<bool>> {
    let world = runner.runtime().world();
    let quality = world.resource::<ShowcaseQuality>();
    if !quality.reflections_enabled() {
        let rig = world
            .try_query::<&WaterPlanarReflectionRig3d>()
            .is_some_and(|mut rigs| rigs.iter(world).next().is_some());
        let pond = world
            .try_query::<&Water3d>()
            .is_some_and(|mut ponds| ponds.iter(world).next().is_some());
        if quality.skip_water {
            if rig
                || pond
                || world
                    .try_query::<&River3d>()
                    .is_some_and(|mut rivers| rivers.iter(world).any(|river| !river.hydrology_only))
            {
                return Err("water ablation left a surface or reflection rig active".into());
            }
        } else if rig || !pond {
            return Err("reflection ablation requires a pond without a reflection rig".into());
        }
        return Ok(None);
    }
    if let Some(image) = reflection(runner, output)? {
        verify_finite_reflection(runner, image)?;
        Ok(Some(true))
    } else {
        Ok(Some(false))
    }
}

fn reflection<'a>(
    runner: &OffscreenRunner,
    output: &'a RenderFrameOutput,
) -> DemoResult<Option<&'a WgpuImageOutput>> {
    let rig_image = runner
        .runtime()
        .world()
        .try_query::<&WaterPlanarReflectionRig3d>()
        .and_then(|mut q| {
            q.iter(runner.runtime().world())
                .next()
                .map(|r| r.target.image())
        })
        .ok_or("missing WaterPlanarReflectionRig3d in showcase world")?;
    let world = runner.runtime().world();
    let state = world.resource::<RenderImageTargets>().state(rig_image);
    if state == ImageTargetState::Retained {
        if world.resource::<ShowcaseQuality>().reflection_every_frame
            || output
                .images
                .iter()
                .any(|(packet, _)| packet.image() == rig_image)
        {
            return Err("unexpected retained reflection or duplicate reflection packet".into());
        }
        return Ok(None);
    }
    if state != ImageTargetState::Active {
        return Err("inactive reflection target".into());
    }
    output
        .images
        .iter()
        .find_map(|(packet, image)| {
            let texture = image.native_texture()?;
            (packet.image() == rig_image
                && texture.format() == wgpu::TextureFormat::Rgba16Float
                && image.producer()?.ticket() == output.report.ticket.ticket())
            .then_some(image)
        })
        .map(Some)
        .ok_or_else(|| "the HDR planar reflection is missing from the main submission".into())
}

fn verify_finite_reflection(
    runner: &OffscreenRunner,
    reflection: &WgpuImageOutput,
) -> DemoResult<()> {
    let gpu = runner.renderer().context();
    let texture = reflection
        .native_texture()
        .ok_or("reflection texture expired")?;
    let mut encoder = gpu
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ghibli reflection verification"),
        });
    let readback = TextureReadback::record(gpu, &mut encoder, texture)?;
    gpu.submit([encoder.finish()], std::slice::from_ref(reflection))?;
    let timeout = submission_timeout(
        gpu.adapter().get_info().device_type,
        OffscreenRunnerConfig::default().readback_timeout,
    );
    let radiance = readback.read_timeout(gpu, timeout)?;
    let mut nonzero_texels = 0usize;
    for chunk in radiance.as_chunks::<8>().0 {
        let r = u16::from_le_bytes([chunk[0], chunk[1]]);
        let g = u16::from_le_bytes([chunk[2], chunk[3]]);
        let b = u16::from_le_bytes([chunk[4], chunk[5]]);
        let a = u16::from_le_bytes([chunk[6], chunk[7]]);
        if [r, g, b, a].into_iter().any(|h| h & 0x7c00 == 0x7c00) {
            return Err("the linear HDR planar reflection contains NaN or infinity".into());
        }
        if (r & 0x7fff) > 0x2000 || (g & 0x7fff) > 0x2000 || (b & 0x7fff) > 0x2000 {
            nonzero_texels += 1;
        }
    }
    if nonzero_texels < 256 {
        return Err(format!(
            "the linear HDR planar reflection rendered empty/black ({nonzero_texels} lit texels)"
        )
        .into());
    }
    Ok(())
}

fn verify_timings(
    runner: &OffscreenRunner,
    output: &RenderFrameOutput,
    target: RenderTarget,
    preset: Preset,
) -> DemoResult<usize> {
    if !runner
        .renderer()
        .context()
        .device()
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        return Ok(0);
    }
    let (timing, passes) = runner
        .renderer()
        .gpu_timings_for_submission(output.report.ticket.ticket())
        .ok_or("GPU timestamp results missing for the completed submission")?;
    let passes = passes.ok_or("GPU timestamp results contain no graph pass spans")?;
    let cpu_device =
        runner.renderer().context().adapter().get_info().device_type == wgpu::DeviceType::Cpu;
    let mut spans = 0;
    let mut main_passes = Vec::new();
    for scope in passes.scopes().flat() {
        if !matches!(scope.kind, nara::GpuScopeKind::Pass(_)) {
            continue;
        }
        let Some((start, duration)) = scope.gpu_start_offset.zip(scope.gpu_duration) else {
            continue;
        };
        if start + duration > timing.duration {
            return Err(format!("GPU pass {} exceeded submission duration", scope.label).into());
        }
        // Submission-level PreVisibility passes have no render target.
        if scope.target == Some(target) && (cpu_device || !duration.is_zero()) {
            main_passes.push(scope.label);
        }
        spans += 1;
    }
    let post = !runner
        .runtime()
        .world()
        .resource::<ShowcaseQuality>()
        .skip_post;
    if main_passes.contains(&"nara.reconstruct") != post
        || main_passes.contains(&"nara.3d.depth_of_field")
            != (post && preset.shot == CameraShotKind::IntimateCloseup)
        || main_passes.contains(&"nara.3d.painterly") != (post && !preset.raw)
        || main_passes.contains(&"nara.3d.ink_crease") != (post && !preset.raw)
    {
        return Err(format!("unexpected main-view GPU pass timings: {main_passes:?}").into());
    }
    Ok(spans)
}

fn verify_pixels(rgba: &[u8], label: &str, require_richness: bool) -> DemoResult<()> {
    let (pixels, tail) = rgba.as_chunks::<4>();
    if !tail.is_empty() || pixels.len() != (EXTENT.width * EXTENT.height) as usize {
        return Err(format!("{label}: incomplete RGBA8 readback").into());
    }
    let mut palette = [false; 4096];
    let mut luma = [0usize; 256];
    let mut valid = 0;
    for &[r, g, b, a] in pixels {
        palette[usize::from(r >> 4) * 256 + usize::from(g >> 4) * 16 + usize::from(b >> 4)] = true;
        let level = (54 * usize::from(r) + 183 * usize::from(g) + 19 * usize::from(b)) / 256;
        luma[level] += 1;
        valid += usize::from(a >= 250 && r.max(g).max(b) > 5);
    }
    let quantile = |percent| {
        let mut seen = 0;
        luma.iter()
            .position(|&count| {
                seen += count;
                seen * 100 >= pixels.len() * percent
            })
            .unwrap_or(255)
    };
    let low = quantile(5);
    let high = quantile(95);
    let colors = palette.into_iter().filter(|&used| used).count();
    println!(
        "{label}: luma p05={low} p95={high}, colors={colors}, valid={valid}/{}",
        pixels.len()
    );
    if high < 30
        || valid * 100 < pixels.len() * 75
        || (require_richness && (high - low < 20 || colors < 48))
    {
        return Err(format!("{label}: insufficient non-black coverage, color or contrast").into());
    }
    Ok(())
}

fn require_distinct(
    first_name: &str,
    first: &[u8],
    second_name: &str,
    second: &[u8],
) -> DemoResult<()> {
    let mut sum = 0u64;
    let mut changed = 0;
    for (a, b) in first
        .as_chunks::<4>()
        .0
        .iter()
        .zip(second.as_chunks::<4>().0)
    {
        let delta = [0, 1, 2].map(|channel| a[channel].abs_diff(b[channel]));
        sum += delta.into_iter().map(u64::from).sum::<u64>();
        changed += usize::from(delta.into_iter().any(|value| value >= 8));
    }
    let pixels = first.len() / 4;
    let mean = sum as f64 / (pixels * 3) as f64;
    let percent = changed as f64 * 100.0 / pixels as f64;
    println!("{first_name} vs {second_name}: RGB delta {mean:.2}, changed {percent:.1}%");
    if mean < 1.7 || percent < 5.0 {
        return Err(format!("{first_name} and {second_name} are too similar").into());
    }
    Ok(())
}
