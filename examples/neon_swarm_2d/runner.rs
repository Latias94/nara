use super::*;
use nara::render_wgpu::{GpuContext, OffscreenRunner, OffscreenRunnerConfig};
use std::{path::Path, time::Duration};

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const WARMUP: u64 = 120;
const FRAMES: u64 = 60;

fn setup(bench: bool) -> DemoResult<(GpuContext, OffscreenRunnerConfig)> {
    let (gpu, defaults) = showcase_verify::request_offscreen()?;
    let info = gpu.adapter().get_info();
    println!(
        "adapter={:?} backend={:?} device_type={:?}",
        info.name, info.backend, info.device_type
    );
    let config = OffscreenRunnerConfig {
        warmup_frames: WARMUP,
        collect_timings: bench,
        #[cfg(feature = "debug-hud")]
        diagnostics: bench,
        ..defaults
    };
    Ok((gpu, config))
}

fn build(
    gpu: GpuContext,
    config: OffscreenRunnerConfig,
    preset: Preset,
) -> DemoResult<OffscreenRunner> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target, preset, true)?;
    Ok(builder.start()?)
}

fn check_scene(runner: &OffscreenRunner, preset: Preset) -> DemoResult {
    let world = runner.runtime().world();
    let game = world.resource::<Game>();
    let diagnostics = world.resource::<LightingDiagnostics2d>().views();
    let stats = diagnostics.first().ok_or("no 2D lighting pass")?.counts;
    let instances: usize = world
        .try_query::<&MultiMesh2d>()
        .ok_or("missing meshes")?
        .iter(world)
        .map(|m| m.visible_instances().len())
        .sum();
    let particles: usize = world
        .try_query::<&ParticleEmitterState2d>()
        .ok_or("missing sparks")?
        .iter(world)
        .map(ParticleEmitterState2d::particle_count)
        .sum();
    let trails = world
        .try_query::<&Trail2dState>()
        .ok_or("missing trails")?
        .iter(world)
        .filter(|trail| trail.point_count() > 1)
        .count();
    let landed = world
        .try_query::<(&NavAgent2d, &Transform2d)>()
        .ok_or("missing agents")?
        .iter(world)
        .filter(|(_, t)| t.translation.x <= 36.)
        .count();
    println!(
        "instances={instances} particles={particles} trails={trails} landed={landed} bridge={} hits={} lighting={stats:?}",
        game.saw_bridge, game.score
    );
    if stats.has_overflow()
        || stats.occluders.applied == 0
        || stats.spot_lights.applied == 0
        || stats.point_lights.applied == 0
        || !game.saw_bridge
        || instances != preset.count()
        || particles == 0
        || trails < 2
        || landed == 0
        || game.score == 0
    {
        return Err("incomplete swarm, effects, lighting, bridge traversal or combat".into());
    }
    Ok(())
}

pub fn verify(dir: &Path) -> DemoResult {
    std::fs::create_dir_all(dir)?;
    let (gpu, config) = setup(false)?;
    for (preset, name, ticks) in [
        (Preset::Swarm, "action", 135),
        (Preset::Lights, "lights", 120),
        (Preset::Extreme, "extreme", 162),
    ] {
        let mut runner = build(gpu.clone(), config, preset)?;
        // Advance simulation without rasterizing intermediate frames on software adapters.
        for _ in 0..ticks - 3 {
            runner.runtime_mut().drive(STEP)?;
        }
        let frame = runner.step_frames(3, STEP)?;
        check_scene(&runner, preset)?;
        let rgba = runner.readback_primary(&frame)?;
        let bright = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0].max(p[1]).max(p[2]) > 200)
            .count();
        if !(2000..500_000).contains(&bright) {
            return Err(format!("{name} has {bright} highlight pixels").into());
        }
        let path = dir.join(format!("neon_swarm_{name}.png"));
        // The harbor has an opaque clear, so the validated pixels are already straight RGBA.
        if rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255) {
            return Err("transparent harbor capture".into());
        }
        nara::render_wgpu::write_rgba8_png(&path, EXTENT.width, EXTENT.height, &rgba)?;
        println!("capture={} highlights={bright}", path.display());
        runner.finish()?;
    }
    Ok(())
}

pub fn stress() -> DemoResult {
    for preset in [Preset::Swarm, Preset::Extreme] {
        let (gpu, config) = setup(true)?;
        let mut runner = build(gpu, config, preset)?;
        runner.step_frames(WARMUP, STEP)?;
        let before = runner
            .residency_snapshot()
            .ok_or("GPU allocator statistics unavailable")?;
        let mut peak = before.active_bytes;
        let mut uploads = 0;
        for _ in 0..FRAMES {
            uploads += runner.step(STEP)?.report.work.total_uploaded_bytes;
            peak = peak.max(
                runner
                    .residency_snapshot()
                    .ok_or("GPU allocator statistics unavailable")?
                    .active_bytes,
            );
        }
        let after = runner
            .residency_snapshot()
            .ok_or("GPU allocator statistics unavailable")?;
        let timing = runner.timing_summary();
        println!(
            "benchmark=neon_swarm_2d size={}x{} warmup={WARMUP} frames={FRAMES} instances={} uploaded_bytes={uploads}",
            EXTENT.width,
            EXTENT.height,
            preset.count()
        );
        for (unit, summary) in [("cpu", timing.cpu), ("gpu", timing.gpu)] {
            let s = summary.ok_or_else(|| format!("{unit} timestamps unavailable"))?;
            println!(
                "clock={unit} samples={} p50_ms={:.6} p95_ms={:.6} p99_ms={:.6}",
                s.samples,
                s.median.as_secs_f64() * 1000.,
                s.p95.as_secs_f64() * 1000.,
                s.p99.as_secs_f64() * 1000.
            );
            if s.samples != FRAMES as usize {
                return Err("incomplete timing samples".into());
            }
        }
        let active = i128::from(after.active_bytes) - i128::from(before.active_bytes);
        let reserved = i128::from(after.reserved_bytes) - i128::from(before.reserved_bytes);
        println!(
            "residency_before={before:?} residency_after={after:?} active_delta_bytes={active} reserved_delta_bytes={reserved} peak_active_bytes={peak}"
        );
        check_scene(&runner, preset)?;
        runner.finish()?;
    }
    Ok(())
}
