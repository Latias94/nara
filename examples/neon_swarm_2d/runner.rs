use super::*;
use nara::render_wgpu::{GpuContext, OffscreenRunner, OffscreenRunnerConfig};
use nara::scene::spatial::SpatialConsumerSet;
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Resource, Default, Clone, Copy)]
struct SpatialTimings {
    start: Option<Instant>,
    propagation: Duration,
    extract: Duration,
    publications: u64,
    frames: u64,
}

fn start_timer(mut timing: ResMut<SpatialTimings>) {
    timing.start = Some(Instant::now());
}

fn finish_propagation(mut timing: ResMut<SpatialTimings>) {
    let elapsed = timing.start.take().unwrap().elapsed();
    timing.propagation += elapsed;
    timing.publications += 1;
}

fn finish_extract(mut timing: ResMut<SpatialTimings>) {
    // Paused frames skip PostUpdate, so they have no matching start.
    let Some(start) = timing.start.take() else {
        return;
    };
    timing.extract += start.elapsed();
    timing.frames += 1;
}

// Bracket initial spatial publication and the full Extract stage. Start after the
// last spatial consumer and stop before image preparation so the Extract measurement
// includes sprite extraction, late propagation and schedule dispatch.
fn install_spatial_timings(app: &mut App) -> DemoResult {
    app.init_resource::<SpatialTimings>()?
        .add_systems(
            PostUpdate,
            (
                start_timer
                    .after(SpatialSet::Restore)
                    .before(SpatialSet::SpatialPropagateInitial),
                finish_propagation
                    .after(SpatialSet::SpatialPropagateInitial)
                    .before(SpatialSet::CameraRig),
            ),
        )?
        .add_systems(
            PostUpdate,
            start_timer.after(SpatialConsumerSet::FloatingText),
        )?
        .add_systems(
            CoreStage::Prepare,
            finish_extract.before(nara::render_core::image::prepare_images),
        )?;
    Ok(())
}

pub(super) fn check_spatial_storage(world: &World) -> DemoResult {
    fn count<T: Component>(world: &World) -> usize {
        let Some(id) = world.component_id::<T>() else {
            return 0;
        };
        world
            .archetypes()
            .iter()
            .filter(|a| a.contains(id))
            .map(|a| a.entities().len())
            .sum()
    }
    let local = count::<RenderOrder2d>(world);
    let global = count::<GlobalRenderOrder2d>(world);
    println!(
        "entities={} transforms={} global_transforms={} transform_bytes={} global_transform_bytes={} render_order_2d={local} global_render_order_2d={global}",
        world.entity_count(),
        count::<Transform>(world),
        count::<GlobalTransform>(world),
        size_of::<Transform>(),
        size_of::<GlobalTransform>()
    );
    if (local, global) != (0, 0) {
        return Err("orderless swarm acquired painter order components".into());
    }
    Ok(())
}

#[test]
fn spatial_probes_cover_each_frame_and_reject_order_storage() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)?;
    install_spatial_timings(&mut app)?;
    let entity = app.world_mut()?.spawn(Transform::IDENTITY).id();
    for frame in 1..=3 {
        app.update_with_delta(STEP)?;
        let timing = app.world().resource::<SpatialTimings>();
        assert_eq!((timing.publications, timing.frames), (frame, frame));
    }
    app.world_mut()?
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    app.update_with_delta(STEP)?;
    assert_eq!(app.world().resource::<SpatialTimings>().frames, 3);
    app.world_mut()?
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    check_spatial_storage(app.world())?;
    app.world_mut()?
        .entity_mut(entity)
        .insert((Disabled, RenderOrder2d::default()));
    assert!(check_spatial_storage(app.world()).is_err());
    app.world_mut()?
        .entity_mut(entity)
        .remove::<RenderOrder2d>();
    assert!(check_spatial_storage(app.world()).is_err());
    app.update_with_delta(STEP)?;
    check_spatial_storage(app.world())?;
    Ok(())
}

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
        warmup_frames: if bench { WARMUP } else { 2 },
        assert_zero_steady_allocations: true,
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
    if config.collect_timings {
        install_spatial_timings(&mut app)?;
    }
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target, preset, true)?;
    Ok(builder.start()?)
}

pub(super) fn check_navigation(world: &World) -> DemoResult {
    let nav = world.resource::<NavMesh2dQuery>();
    let (obstacle, pose) = world
        .try_query::<(&NavObstacle2d, &Transform)>()
        .ok_or("missing barge")?
        .single(world)?;
    let axis = (pose.rotation * Vec3::X).truncate();
    if !obstacle.carve
        || nav.view().dirty_tile_count() != 0
        || nav.contains_point(pose.xy() + axis * 40., nav.filter())
        || !nav.contains_point(pose.xy() + axis.perp() * 16., nav.filter())
    {
        return Err("rotated barge failed inside/outside navigation probes".into());
    }
    let bridge = |filter: &NavQueryFilter| {
        nav.find_path(Vec2::new(384., 160.), START, filter)
            .and_then(|path| path.links().first().map(|link| link.tag))
    };
    let mut baseline = nav.filter().clone();
    baseline.set_area_cost(NavAreaId(1), 1.)?;
    if !world.resource::<Game>().surge
        || bridge(&baseline) != Some(1)
        || bridge(nav.filter()) != Some(0)
    {
        return Err("north bridge did not reprice under the active surge".into());
    }
    Ok(())
}

fn check_scene(runner: &OffscreenRunner, preset: Preset) -> DemoResult {
    let world = runner.runtime().world();
    check_spatial_storage(world)?;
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
        .try_query::<(&NavAgent2d, &Transform)>()
        .ok_or("missing agents")?
        .iter(world)
        .filter(|(_, t)| t.translation.x <= 36.)
        .count();
    println!(
        "instances={instances} particles={particles} trails={trails} landed={landed} bridge={} hits={} lighting={stats:?}",
        game.saw_bridge, game.score
    );
    check_navigation(world)?;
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
        let warm = *runner.runtime().world().resource::<SpatialTimings>();
        let before = runner.residency_snapshot();
        let mut peak = before.map(|snap| snap.active_bytes).unwrap_or(0);
        let mut uploads = 0;
        for _ in 0..FRAMES {
            uploads += runner.step(STEP)?.report.work.total_uploaded_bytes;
            if let Some(snap) = runner.residency_snapshot() {
                peak = peak.max(snap.active_bytes);
            }
        }
        let after = runner.residency_snapshot();
        let timing = runner.timing_summary();
        println!(
            "benchmark=neon_swarm_2d size={}x{} warmup={WARMUP} frames={FRAMES} instances={} uploaded_bytes={uploads}",
            EXTENT.width,
            EXTENT.height,
            preset.count()
        );
        let end = runner.runtime().world().resource::<SpatialTimings>();
        let samples = end.frames - warm.frames;
        if samples != FRAMES || end.publications - warm.publications != FRAMES {
            return Err("incomplete spatial timing samples".into());
        }
        println!(
            "clock=wall samples={samples} spatial_initial_propagation_mean_us={:.3} extract_mean_us={:.3}",
            (end.propagation - warm.propagation).as_secs_f64() * 1e6 / samples as f64,
            (end.extract - warm.extract).as_secs_f64() * 1e6 / samples as f64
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
        let idle_bytes = runner.renderer().estimated_idle_texture_bytes();
        let cache = runner.renderer().texture_cache_stats();
        if let (Some(before), Some(after)) = (before, after) {
            let active = i128::from(after.active_bytes) - i128::from(before.active_bytes);
            let reserved = i128::from(after.reserved_bytes) - i128::from(before.reserved_bytes);
            println!(
                "residency_before={before:?} residency_after={after:?} active_delta_bytes={active} reserved_delta_bytes={reserved} peak_active_bytes={peak} idle_texture_bytes={idle_bytes} pool={cache:?}"
            );
        } else {
            println!(
                "residency=unavailable_on_backend idle_texture_bytes={idle_bytes} pool={cache:?} steady_allocations=0"
            );
        }
        check_scene(&runner, preset)?;
        runner.finish()?;
    }
    Ok(())
}
