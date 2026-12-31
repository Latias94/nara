#![forbid(unsafe_code)]

use super::*;
use nara::{render_core::ExtractedViews, render_wgpu::RenderThreadingMode};
use showcase_capture::{CaptureResult, capture_shot, prepare_output_dir};
use std::{path::Path, time::Duration};

pub const IMPACT_TICKS: usize = 11;
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;

#[derive(Resource, Default)]
pub struct Keys(pub Vec<(KeyCode, ButtonTransitionPhase)>);

pub fn inject(mut keys: ResMut<Keys>, mut edges: MessageWriter<InputEdge>) {
    for (key, phase) in keys.0.drain(..) {
        edges.write(InputEdge::primary(InputEdgeKind::Key { key, phase }));
    }
}

fn tap(runner: &mut OffscreenRunner, key: KeyCode) -> CaptureResult<()> {
    use ButtonTransitionPhase::*;
    let edit = runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world
                .resource_mut::<Keys>()
                .0
                .extend([(key, Pressed), (key, Released)]);
        })
    })?;
    if let Some(fault) = edit.post_operation_fault {
        return Err(format!("input injection failed: {fault:?}").into());
    }
    Ok(())
}

fn shot(
    runner: &mut OffscreenRunner,
    camera: Entity,
    dir: Option<&Path>,
    name: &str,
    gi: bool,
) -> CaptureResult<Vec<u8>> {
    // Keep the exact impact frame for the lighting comparison, including particles and scarf.
    let rgba = capture_shot(runner, EXTENT, 1, Duration::ZERO, dir, name)?;
    let status = runner.threading_status();
    if status.effective != RenderThreadingMode::Pipelined {
        return Err(format!("{name}: {status:?}").into());
    }
    let world = runner.runtime().world();
    let view = world
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|v| v.camera_entity == camera)
        .ok_or("missing cavern view")?;
    let target = world.get::<Camera>(camera).ok_or("missing camera")?.target;
    let info = world
        .resource::<Gi2dDiagnostics>()
        .view(target, view.id)
        .ok_or("missing GI diagnostics")?;
    println!("{name} threading={:?} gi={info:?}", status.effective);
    let expected = if gi {
        info.status.solver == Gi2dSolver::RadianceCascades
            && info.status.fallback.is_none()
            && info.cascade_count >= 4
    } else {
        info.status.fallback == Some(Gi2dFallbackReason::Disabled)
    };
    if !expected
        || world
            .get::<Gi2dSettings>(camera)
            .is_none_or(|s| s.enabled != gi)
    {
        return Err(format!("{name}: unexpected GI state {info:?}").into());
    }
    Ok(rgba)
}

fn check_wall(world: &World, open: bool) -> CaptureResult<()> {
    let wall = world.resource::<cavern::Wall>();
    let map = world.get::<Tilemap>(wall.entity).ok_or("missing masonry")?;
    let solid = map.terrain_at(TileCoord::new(10, -7)).is_some();
    let hit = cavern::wall_ray(world).map_err(|e| -> Box<dyn Error> { e })?;
    if wall.is_open() != open || solid == open || hit.is_some() == open {
        return Err(format!(
            "expected open={open}, route={} solid={solid} hit={hit:?}",
            wall.is_open()
        )
        .into());
    }
    Ok(())
}

// Probe the same world-space patches regardless of the view's magnification.
fn patch(frame: &[u8], preset: Preset, p: Vec2, half: Vec2) -> Vec3 {
    let (origin, zoom) = preset.framing();
    let center = Vec2::new(640., 360.) + (p - origin) * Vec2::new(zoom, -zoom);
    let min = (center - half * zoom).round().as_uvec2();
    let max = (center + half * zoom).round().as_uvec2();
    let mut rgb = Vec3::ZERO;
    for y in min.y..max.y {
        for x in min.x..max.x {
            let i = ((y * EXTENT.width + x) * 4) as usize;
            rgb += Vec3::new(frame[i] as f32, frame[i + 1] as f32, frame[i + 2] as f32);
        }
    }
    rgb / ((max.x - min.x) * (max.y - min.y)) as f32
}

fn warm_transition(runner: &mut OffscreenRunner) -> CaptureResult<()> {
    runner.warm_up_again(1);
    runner.step_frames(1, Duration::ZERO)?;
    Ok(())
}

pub fn verify(dir: Option<&Path>) -> CaptureResult<()> {
    let dir = prepare_output_dir(dir)?;
    let dir = dir.as_deref();
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    config.warmup_frames = 1;
    config.assert_zero_steady_allocations = true;
    println!("adapter={:?}", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    app.init_resource::<Keys>()?
        .add_systems(First, inject.before(InputSet::ProjectInput))?;
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let camera = configure(builder.app_mut(), target).map_err(|e| -> Box<dyn Error> { e })?;
    let mut runner = builder.start()?;
    runner.set_threading_mode(RenderThreadingMode::Pipelined)?;
    for _ in 0..19 {
        runner.runtime_mut().drive(STEP)?;
    }
    // The first submission attaches the particle device. The next extraction
    // publishes both compute pools, then the capture checks their steady state.
    runner.step_frames(1, STEP)?;
    warm_transition(&mut runner)?;
    for _ in 0..4 {
        runner.step_frames(1, STEP)?;
    }
    let sealed = shot(&mut runner, camera, dir, "ember_cavern_panorama.png", true)?;
    check_wall(runner.runtime().world(), false)?;
    tap(&mut runner, KeyCode::Space)?;
    for _ in 0..80 {
        runner.runtime_mut().drive(STEP)?;
        if runner
            .runtime()
            .world()
            .resource::<cavern::Wall>()
            .is_open()
        {
            break;
        }
    }
    for _ in 0..IMPACT_TICKS {
        runner.runtime_mut().drive(STEP)?;
    }
    check_wall(runner.runtime().world(), true)?;
    // The breach adds shockwave geometry and opens the guide light.
    warm_transition(&mut runner)?;
    let breached = shot(&mut runner, camera, dir, "ember_cavern_breach_gi.png", true)?;
    tap(&mut runner, KeyCode::KeyG)?;
    let off = shot(&mut runner, camera, dir, "ember_cavern_gi_off.png", false)?;
    tap(&mut runner, KeyCode::KeyG)?;
    tap(&mut runner, KeyCode::KeyR)?;
    for _ in 0..24 {
        runner.runtime_mut().drive(STEP)?;
    }
    // Re-enable the cascade targets after the GI-off comparison.
    warm_transition(&mut runner)?;
    let reset = shot(&mut runner, camera, None, "rewind", true)?;
    check_wall(runner.runtime().world(), false)?;
    tap(&mut runner, KeyCode::Digit3)?;
    // The relief camera adds the close-up lights and crystal meshes.
    warm_transition(&mut runner)?;
    let relief = shot(
        &mut runner,
        camera,
        dir,
        "ember_cavern_normals_split.png",
        true,
    )?;
    runner.finish()?;
    let luma = |v: Vec3| v.dot(Vec3::new(0.2126, 0.7152, 0.0722));
    // The vault pillar's west bevel is inside the hollow ring and faces the aperture.
    let vault = |pixels: &[u8]| {
        luma(patch(
            pixels,
            Preset::Sanctuary,
            Vec2::new(326., -126.),
            Vec2::new(6., 17.),
        ))
    };
    let indirect = |pixels: &[u8]| {
        luma(patch(
            pixels,
            Preset::Sanctuary,
            Vec2::new(99., -83.),
            Vec2::new(50., 46.),
        ))
    };
    let (dark, light, rewound) = (vault(&sealed), vault(&breached), vault(&reset));
    let (on, off) = (indirect(&breached), indirect(&off));
    let face = |dx| {
        patch(
            &relief,
            Preset::Relief,
            cavern::STELE + Vec2::new(dx, 0.),
            Vec2::new(10., 22.),
        )
    };
    let (left, right) = (face(-26.), face(26.));
    println!(
        "vault sealed={dark:.2} breached={light:.2} rewound={rewound:.2} indirect on={on:.2} off={off:.2} left={left:.2} right={right:.2}"
    );
    if light < dark + 8. || light < dark * 1.12 || (rewound - dark).abs() > 3. {
        return Err("insufficient vault lighting change or failed rewind".into());
    }
    if left.x < left.z * 1.25
        || right.z < right.x * 1.25
        || left.x - left.z < 20.
        || right.z - right.x < 20.
    {
        return Err("missing directional warm/cool split".into());
    }
    if on < off + 10. {
        return Err("missing indirect illumination".into());
    }
    Ok(())
}
