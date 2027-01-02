use super::*;
use nara::{render_core::RenderFrameTarget, render_wgpu::write_rgba8_png};
use std::{path::PathBuf, time::Duration};

fn tap(runner: &mut OffscreenRunner, keys: &'static [KeyCode]) -> DemoResult {
    use nara::input::{
        ButtonTransitionPhase::{Pressed, Released},
        InputEdge, InputEdgeKind, InputWindowId,
    };
    runner
        .runtime_mut()
        .apply_command(move |world: &mut World| {
            for &key in keys {
                for phase in [Pressed, Released] {
                    world.write_message(InputEdge::new(
                        InputWindowId::UNSPECIFIED,
                        InputSeatId::PRIMARY,
                        InputEdgeKind::Key { key, phase },
                    ));
                }
            }
        })?;
    Ok(())
}

fn inspect(world: &World, count: usize, close: bool) {
    let hero = world.resource::<motion::Hero>();
    let player = world.get::<AnimationGraphPlayer>(hero.owner).unwrap();
    assert!(player.error().is_none(), "{:?}", player.error());
    let buffer = world.get::<SkinPoseBuffer3d>(hero.owner).unwrap();
    let delta = |i: usize| {
        let id = buffer.layout().palette_to_dfs(i).unwrap();
        let raw = buffer.pose().local(id).rotation;
        let solved = world.get::<Transform>(hero.joints[i]).unwrap().rotation;
        raw.angle_between(solved).abs()
    };
    let (ik, spring, hit) = (delta(2), delta(12), delta(7));
    let head = delta(8);
    assert!(head > 0.001, "head did not track the camera: {head}");
    assert_eq!(player.current_state(), Some("parade"));
    let z = world.get::<Transform>(hero.owner).unwrap().translation.z;
    let crowd = world.resource::<Crowd>();
    let skin = world
        .try_query::<&SkinnedMultiMesh3d>()
        .unwrap()
        .iter(world)
        .next()
        .unwrap();
    println!(
        "agents={count} lod={:?} palettes={} shared={} head={head:.5} ik={ik:.5} spring={spring:.5} hit={hit:.5} warp_z={z:.3}",
        crowd.tiers,
        skin.palettes.palette_count(),
        crowd.shared
    );
    assert_eq!(crowd.tiers.iter().sum::<usize>(), count);
    assert_eq!(skin.palettes.instance_palette_slots().len(), count);
    assert!(crowd.shared > 0 && crowd.shared < crowd.tiers[2]);
    assert!(crowd.tiers.iter().all(|&n| n > 0));
    for (joint, height) in [(3, 0.22), (6, 0.08)] {
        let foot = world
            .get::<GlobalTransform>(hero.joints[joint])
            .unwrap()
            .translation();
        assert!(
            (foot.y - height).abs() < 0.015,
            "foot {joint} missed the step: {foot:?}"
        );
    }
    assert!(ik > 0.001 && spring > 0.001);
    if close {
        assert!(hit > 0.001 && (z - 0.59).abs() < 0.001);
        assert!(
            world
                .get::<HitReaction3d>(hero.owner)
                .unwrap()
                .pending_impulses
                .is_empty()
        );
    }
}

pub fn run(dir: Option<PathBuf>) -> DemoResult {
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir)?;
    }
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    println!("adapter={}", gpu.adapter().get_info().name);
    config.warmup_frames = 10;
    config.assert_zero_steady_allocations = true;
    let mut images: Vec<Vec<u8>> = Vec::new();
    for (name, shot, night, count) in [
        ("mtoon_crowd_parade", 0, false, 5000),
        ("mtoon_hero_kinematics", 1, false, 5000),
        ("mtoon_twilight_rim", 0, true, 5000),
        ("mtoon_crowd_dense", 2, false, 10000),
    ] {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen())?;
        let mut builder = OffscreenRunner::builder(gpu.clone(), app, SIZE, config)?;
        let image = builder.primary_image();
        let state = Director::new(shot, night, count);
        configure(builder.app_mut(), RenderTarget::Image(image.image()), state)?;
        let mut runner = builder.start()?;
        let dt = Duration::from_millis(80);
        if shot == 1 {
            // Capture outgoing pose and velocity before triggering the transition.
            runner.step_frames(2, dt)?;
            tap(&mut runner, &[KeyCode::KeyM])?;
            runner.step_frames(2, dt)?;
            let world = runner.runtime().world();
            let player = world
                .get::<AnimationGraphPlayer>(world.resource::<motion::Hero>().owner)
                .unwrap();
            assert_eq!(player.current_state(), Some("vault"));
            assert!(player.is_inertializing());
        }
        runner.step_frames(10, dt)?;
        let palette = |world: &World| {
            let skin = world
                .try_query::<&SkinnedMultiMesh3d>()
                .unwrap()
                .iter(world)
                .next()
                .unwrap();
            let slot = skin.palettes.instance_palette_slots()[50] as usize;
            skin.palettes.matrices()[slot * skin.palettes.joints_per_instance() as usize + 1]
        };
        let before = palette(runner.runtime().world());
        if shot == 1 {
            tap(&mut runner, &[KeyCode::KeyH])?;
        }
        let frame = runner.step_frames(3, dt)?;
        let work = &frame.report.work;
        let instances = frame
            .report
            .world_instances(RenderFrameTarget::Image(image));
        println!(
            "{name}.png 1280x720 instances={instances} buffers={} textures={}",
            work.created_buffer_calls, work.created_texture_calls
        );
        assert!(instances >= count);
        assert_ne!(
            before,
            palette(runner.runtime().world()),
            "frozen front rank"
        );
        inspect(runner.runtime().world(), count, shot == 1);
        let pixels = runner.readback_primary(&frame)?;
        if let Some(dir) = &dir {
            write_rgba8_png(
                dir.join(format!("{name}.png")),
                SIZE.width,
                SIZE.height,
                &pixels,
            )?;
        }
        assert_eq!(pixels.len(), 1280 * 720 * 4);
        // Measure below the overlay so the HUD alone cannot satisfy either check.
        let scene = &pixels[180 * 1280 * 4..];
        let luma = scene
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| (p[0] as f64 + p[1] as f64 + p[2] as f64) / 3.);
        let mean = luma.clone().sum::<f64>() / luma.len() as f64;
        let variance = luma.clone().map(|l| (l - mean).powi(2)).sum::<f64>() / luma.len() as f64;
        assert!(variance > 100., "flat image {variance}");
        for (i, previous) in images.iter().enumerate() {
            let error: u64 = scene
                .iter()
                .zip(previous)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            let mae = error as f64 / (scene.len() / 4 * 3) as f64;
            println!("RGB MAE vs shot {} = {mae:.2}", i + 1);
            assert!(mae > 4.);
        }
        images.push(scene.to_vec());
        if shot == 1 {
            // Isolate the inverted-hull MToon outline effect at a frozen hero close-up.
            runner.warm_up_again(4);
            tap(&mut runner, &[KeyCode::Space, KeyCode::KeyO])?;
            let no_outline_frame = runner.step_frames(2, dt)?;
            runner.runtime_mut().apply_command(|world: &mut World| {
                let mut query = world.query::<(&Paint, &StandardMaterial)>();
                let mut checked = 0usize;
                let outline_off = query
                    .iter(world)
                    .filter(|(role, _)| matches!(role, Paint::Hero | Paint::Court))
                    .all(|(_, mat)| {
                        checked += 1;
                        matches!(
                            &mat.0,
                            AssetSlot::Inline(asset)
                                if asset.descriptor().mtoon.as_deref().is_some_and(|d| {
                                    d.outline_width_mode == MToonOutlineWidthMode::None
                                })
                        )
                    })
                    && checked > 0;
                assert!(outline_off, "toggling O did not disable MToon outlines");
            })?;
            let no_outline_px = runner.readback_primary(&no_outline_frame)?;
            let hero_diff: usize = pixels[180 * 1280 * 4..]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(no_outline_px[180 * 1280 * 4..].as_chunks::<4>().0.iter())
                .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 18))
                .count();
            println!("outline toggle hero_diff_pixels={hero_diff}");
            assert!(
                hero_diff >= 400,
                "expected visible inverted-hull outline delta when toggling O, got {hero_diff}"
            );
        }
        if shot == 2 {
            use KeyCode::*;
            // Changing the HUD and batch size can allocate once. Check steady frames again afterwards.
            runner.warm_up_again(6);
            tap(&mut runner, &[Digit1, KeyC, KeyO, KeyT, Space, F3])?;
            runner.step_frames(2, dt)?;
            let world = runner.runtime().world();
            let state = world.resource::<Director>();
            assert_eq!(
                (state.count, state.shot, state.ink, state.night),
                (1000, 0, false, true)
            );
            assert!(world.resource::<Hud>().metrics);
            let paused = state.time;
            runner.step_frames(1, dt)?;
            assert_eq!(paused, runner.runtime().world().resource::<Director>().time);
            tap(&mut runner, &[Digit2, KeyC, KeyO, KeyT, Space, F3])?;
            runner.step_frames(1, dt)?;
            assert_eq!(
                runner
                    .runtime()
                    .world()
                    .resource::<Crowd>()
                    .tiers
                    .iter()
                    .sum::<usize>(),
                5000
            );
            tap(&mut runner, &[Digit3, KeyC])?;
            runner.step_frames(5, dt)?;
            let world = runner.runtime().world();
            let state = world.resource::<Director>();
            assert_eq!(
                (state.count, state.shot, state.ink, state.night),
                (10000, 2, true, false)
            );
            assert!(state.time > paused && !world.resource::<Hud>().metrics);
            println!("controls passed: 1 2 3 C T O M H Space F3");
        }
        runner.finish()?;
    }
    println!("Celestial Parade verification passed");
    Ok(())
}

pub const BENCH_WARMUP: u64 = 16;

fn unique_phases_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

#[test]
fn unique_phases_require_explicit_opt_in() {
    for (value, expected) in [
        (None, false),
        (Some("0"), false),
        (Some("false"), false),
        (Some("1"), true),
    ] {
        assert_eq!(unique_phases_enabled(value), expected, "value={value:?}");
    }
}

pub fn bench(extent: Extent2d, frames: u32) -> DemoResult {
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    println!(
        "adapter={} agents=10000 shot=2 size={}x{} warmup={BENCH_WARMUP} frames={frames}",
        gpu.adapter().get_info().name,
        extent.width,
        extent.height
    );
    config.warmup_frames = BENCH_WARMUP;
    config.assert_zero_steady_allocations = true;
    config.collect_timings = true;
    config.diagnostics = true;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let image = builder.primary_image();
    configure(
        builder.app_mut(),
        RenderTarget::Image(image.image()),
        Director::new(2, false, 10_000),
    )?;
    if unique_phases_enabled(std::env::var("NARA_CROWD_UNIQUE").ok().as_deref()) {
        builder
            .app_mut()
            .world_mut()?
            .resource_mut::<Crowd>()
            .unique_phases()?;
        println!("phases=unique lod2_fps=1048576");
    }
    let mut runner = builder.start()?;
    let dt = FixedTime::DEFAULT_TIMESTEP;
    runner.step_frames(BENCH_WARMUP, dt)?;
    let (mut buffers, mut textures, mut pipelines) = (0, 0, 0);
    for _ in 0..frames {
        let frame = runner.step(dt)?;
        assert!(
            frame
                .report
                .world_instances(RenderFrameTarget::Image(image))
                >= 10_000
        );
        buffers += frame.report.work.created_buffer_calls;
        textures += frame.report.work.created_texture_calls;
        pipelines += frame.report.work.created_pipeline_calls;
    }
    let timing = runner.timing_summary();
    for (unit, summary) in [("cpu", timing.cpu), ("gpu", timing.gpu)] {
        let t = summary.ok_or_else(|| format!("{unit} timestamps unavailable"))?;
        assert_eq!(t.samples, frames as usize);
        println!(
            "clock={unit} samples={} p50_ms={:.4} p95_ms={:.4} p99_ms={:.4}",
            t.samples,
            t.median.as_secs_f64() * 1000.,
            t.p95.as_secs_f64() * 1000.,
            t.p99.as_secs_f64() * 1000.
        );
    }
    println!(
        "steady created_buffers={buffers} created_textures={textures} created_pipelines={pipelines}"
    );
    assert_eq!((buffers, textures, pipelines), (0, 0, 0));
    runner.finish()?;
    Ok(())
}
