use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use nara::{
    animation::graph::{AnimationEvent, AnimationGraphPlayer},
    app::FixedTime,
    ecs::{
        NonSend,
        bevy_ecs::message::{MessageCursor, Messages},
    },
    input::ButtonTransitionPhase,
    pbr_shader::PsoManifest,
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::{
        OffscreenRunner, OffscreenRunnerConfig, RenderPassRegistry, WgpuNativeWorkStats,
        desktop::{DesktopPresentation, DesktopPresentedFrame},
        wgpu,
    },
    render3d::configure_pso_prewarm,
    scene::spatial::MorphWeights3d,
};

use crate::{
    GameResult,
    drone::MaintenanceDrone,
    install_game,
    pilot::PilotRig,
    presentation::{ObjectiveMask, PulseSparks},
    simulation::{Phase, Run, key_edge},
};

const STEP: Duration = Duration::from_millis(17);
const GPU_TIMEOUT: Duration = Duration::from_secs(30);
const SOFTWARE_GPU_TIMEOUT: Duration = Duration::from_secs(180);
const MIN_WARM_FRAMES: usize = 8;

mod terminal;

// The cooked route uses one bind group at rest and up to three during movement.
// Account for every category, including transient geometry after a pulse.
fn steady_gpu_work(work: WgpuNativeWorkStats) -> bool {
    work.created_buffer_calls == 0
        && work.created_texture_calls == 0
        && work.created_pipeline_calls == 0
        && work.total_bind_group_calls() <= 3
}

#[test]
fn steady_gpu_budget_rejects_cold_pipelines_and_combined_bind_group_churn() {
    let mut work = WgpuNativeWorkStats {
        created_other_bind_group_calls: 3,
        ..Default::default()
    };
    assert!(steady_gpu_work(work));
    work.created_geometry_bind_group_calls = 1;
    assert!(!steady_gpu_work(work));
    work.created_geometry_bind_group_calls = 0;
    work.created_pipeline_calls = 1;
    assert!(!steady_gpu_work(work));
}

pub(crate) fn install_window(app: &mut App) -> GameResult<()> {
    terminal::install(app)?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last: Option<DesktopPresentedFrame> = None;
    let mut warm_frames = 0;
    app.add_systems(
        Last,
        move |presentation: Res<DesktopPresentation>,
              terminal: Res<terminal::TerminalProbe>,
              ui: NonSend<Ui>,
              surfaces: Res<crate::presentation::hud::VaultUi>,
              mut exit: ResMut<AppExitRequests>| {
            if !terminal.passed() {
                if Instant::now() >= deadline {
                    exit.request_exit();
                }
                return;
            }
            if let Some(frame) = presentation.latest().filter(|frame| Some(*frame) != last) {
                if !last.is_some_and(|previous| {
                    previous.frame_index.checked_add(1) == Some(frame.frame_index)
                        && previous.surface_generation == frame.surface_generation
                        && previous.extent == frame.extent
                }) {
                    warm_frames = 0;
                }
                last = Some(frame);
                if frame.direct_surface
                    && frame.world_instances > 10
                    && steady_gpu_work(frame.work)
                    && surfaces.hud.is_some_and(|hud| {
                        [surfaces.terminal, hud].into_iter().all(|id| {
                            ui.presentation(id).is_some_and(|surface| {
                                let work = surface.work;
                                surface.window == frame.window
                                    && surface.frame_index == frame.frame_index
                                    && work.new_buffers == 0
                                    && work.new_textures == 0
                                    && work.instance_upload_bytes == 0
                                    && work.atlas_upload_bytes == 0
                            })
                        })
                    })
                {
                    warm_frames += 1;
                } else {
                    warm_frames = 0;
                }
                if warm_frames == MIN_WARM_FRAMES {
                    exit.request_success();
                }
            }
            if Instant::now() >= deadline {
                eprintln!(
                    "Relay Vault window steady timeout: warm_frames={warm_frames}, last={last:?}, hud={:?}, terminal={:?}",
                    surfaces.hud.and_then(|id| ui.presentation(id)),
                    ui.presentation(surfaces.terminal),
                );
                exit.request_exit();
            }
        },
    )?;
    Ok(())
}

fn offscreen(
    source: RuntimeAssetSource,
    manifest: Option<PsoManifest>,
    extent: Extent2d,
    gallery: bool,
) -> GameResult<(OffscreenRunner, RenderFrameTarget)> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let gpu = if let Some(passes) = app.world().get_non_send::<RenderPassRegistry>() {
        OffscreenRunner::request_gpu_for_passes(None, None, passes)?
    } else {
        OffscreenRunner::request_gpu(None, None)?
    };
    let adapter_info = gpu.adapter().get_info();
    let timeout = if adapter_info.device_type == wgpu::DeviceType::Cpu {
        SOFTWARE_GPU_TIMEOUT
    } else {
        GPU_TIMEOUT
    };
    let config = OffscreenRunnerConfig {
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let image = builder.primary_image();
    install_game(
        builder.app_mut(),
        RenderTarget::Image(image.image()),
        &source,
        false,
    )?;
    if builder
        .app_mut()
        .has_plugin(nara::render_core::RENDER_PLUGIN_ID)
    {
        configure_pso_prewarm(builder.app_mut().world_mut()?, manifest, &source)?;
    }
    if gallery {
        use crate::presentation::hud;
        let world = builder.app_mut().world_mut()?;
        let id = hud::mount_hud(world, RenderTarget::Image(image.image()))?;
        world.resource_mut::<hud::VaultUi>().hud = Some(id);
    }
    Ok((builder.start()?, RenderFrameTarget::Image(image)))
}

pub(crate) fn verify_gallery(
    source: RuntimeAssetSource,
    manifest: Option<PsoManifest>,
    dir: &std::path::Path,
) -> GameResult<()> {
    use crate::presentation::{TERMINAL_POSITION, look_rotation};
    std::fs::create_dir_all(dir)?;
    let (mut runner, _) = offscreen(source, manifest, Extent2d::new(1280, 720).unwrap(), true)?;
    // Move the pilot into the vault before framing the gate and the patrol.
    key(
        runner.runtime_mut(),
        KeyCode::KeyW,
        ButtonTransitionPhase::Pressed,
    )?;
    for _ in 0..16 {
        runner.runtime_mut().drive(STEP)?;
    }
    key(
        runner.runtime_mut(),
        KeyCode::KeyW,
        ButtonTransitionPhase::Released,
    )?;
    let overview = runner.step_frames(2, STEP)?;
    runner.write_primary_png(&overview, dir.join("relay_vault.png"))?;

    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.resource_mut::<Run>().phase = Phase::ChargeGate;
                let camera = world
                    .query::<(Entity, &Camera)>()
                    .iter(world)
                    .filter(|(_, camera)| camera.pbr().is_some())
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>();
                let [camera] = camera.as_slice() else {
                    return Err("expected one PBR camera".into());
                };
                let camera = *camera;
                let offset = Vec3::new(-0.72, 0.33, 2.55);
                world
                    .entity_mut(camera)
                    .remove::<(SpringArm3d, CameraFollowTarget)>()
                    .insert(Transform {
                        translation: TERMINAL_POSITION + offset,
                        rotation: look_rotation(-offset),
                        ..Default::default()
                    });
                Ok::<_, Box<dyn std::error::Error>>(())
            })
        })?
        .output?;
    let terminal = runner.step_frames(2, STEP)?;
    runner.write_primary_png(&terminal, dir.join("relay_vault_terminal.png"))?;
    runner.finish()?;
    Ok(())
}

pub(crate) fn verify_gpu(
    source: RuntimeAssetSource,
    manifest: Option<PsoManifest>,
) -> GameResult<()> {
    let extent = Extent2d::new(320, 208).ok_or("invalid Relay Vault probe extent")?;
    let (mut runner, target) = offscreen(source, manifest, extent, false)?;
    let backend = runner.renderer().context().adapter().get_info().backend;
    let mut motion_states = BTreeSet::new();
    let mut rest = Vec::new();
    let mut rest_joints = Vec::new();
    let mut airborne = false;
    let mut pose_changes = 0;
    let mut changed_pixels = 0;
    let mut consecutive_warm = 0;
    let mut objective_pixels = 0;
    let mut blink_peak = 0.0_f32;
    let mut footsteps = 0;
    let mut markers = MessageCursor::<AnimationEvent>::default();
    let mut drone_origin = None;
    let mut drone_moved = false;
    let mut pulse_particles = false;
    let mut gpu_sparks_fired = false;
    for frame_index in 1..=80 {
        let runtime = runner.runtime_mut();
        match frame_index {
            18 => key(runtime, KeyCode::KeyW, ButtonTransitionPhase::Pressed)?,
            32 => key(runtime, KeyCode::Space, ButtonTransitionPhase::Pressed)?,
            33 => key(runtime, KeyCode::Space, ButtonTransitionPhase::Released)?,
            36 => key(runtime, KeyCode::KeyW, ButtonTransitionPhase::Released)?,
            42 => {
                runtime.with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world.resource_mut::<Run>().phase = Phase::ChargeGate
                    });
                })?;
                key(runtime, KeyCode::KeyE, ButtonTransitionPhase::Pressed)?;
            }
            43 => key(runtime, KeyCode::KeyE, ButtonTransitionPhase::Released)?,
            _ => {}
        }
        let output = runner.step(STEP)?;
        let world = runner.runtime().world();
        let rig = world.resource::<PilotRig>();
        let player = world
            .get::<AnimationGraphPlayer>(rig.player)
            .ok_or("pilot animation graph player is missing")?;
        let visor = world
            .get::<MorphWeights3d>(rig.visor)
            .and_then(|morph| morph.weights.first())
            .copied()
            .ok_or("the cooked visor has no morph weight")?;
        blink_peak = blink_peak.max(visor);
        footsteps += markers
            .read(world.resource::<Messages<AnimationEvent>>())
            .filter(|event| rig.is_footstep(event))
            .count();
        let mut drone_query = world
            .try_query::<(&MaintenanceDrone, &Transform)>()
            .ok_or("the maintenance drone did not spawn")?;
        let (_, drone_pose) = drone_query.single(world)?;
        let origin = *drone_origin.get_or_insert(drone_pose.translation);
        drone_moved |= origin.distance_squared(drone_pose.translation) > 0.55 * 0.55;
        if let Some(mut emitters) = world.try_query::<(&PulseSparks, &ParticleEmitter3d)>() {
            pulse_particles |= emitters
                .iter(world)
                .any(|(_, emitter)| emitter.live_count() > 0);
        }
        // Only a pulse can request 20 direct births. The initial NVFX burst is 16,
        // and impact births must come from the GPU collision event queue.
        if frame_index >= 42
            && let Some(mut instances) = world.try_query::<&VfxEffect3dInstance>()
        {
            use nara::render_data_3d::gpu_particles3d::GpuParticleSpawnClock;
            gpu_sparks_fired |= instances.iter(world).any(|instance| {
                let Some(sparks) = instance.emitter_by_name("sparks") else {
                    return false;
                };
                let Some(impact) = instance.emitter_by_name("impact") else {
                    return false;
                };
                sparks != impact
                    && world.get::<GpuParticleEmitter3d>(sparks).is_some()
                    && world.get::<GpuParticleEmitter3d>(impact).is_some()
                    && world.get::<GpuParticleTrail3d>(sparks).is_some()
                    && world
                        .get::<GpuParticleSpawnClock>(sparks)
                        .is_some_and(|clock| clock.current == 20)
                    && world
                        .get::<GpuParticleSpawnClock>(impact)
                        .is_some_and(|clock| clock.current == 0)
                    && world
                        .get::<ParticleInteractions3d>(sparks)
                        .is_some_and(|settings| {
                            settings.sub_emitters.iter().any(|rule| {
                                rule.trigger == nara::vfx3d::SubEmitterTrigger3d::OnCollision
                                    && instance.emitters().get(rule.emitter as usize)
                                        == Some(&impact)
                            })
                        })
            });
        }
        if let Some(error) = player.error() {
            return Err(format!("pilot animation graph failed: {error}").into());
        }
        let state = match player.current_state() {
            Some("Idle") => "Idle",
            Some("Run") => "Run",
            Some("Jump") => "Jump",
            unexpected => {
                return Err(format!("unexpected pilot animation state {unexpected:?}").into());
            }
        };
        let age = player.state_elapsed();
        let fixed_step = world.resource::<FixedTime>().delta();
        if motion_states.insert(state) && state == "Jump" && age != Some(fixed_step) {
            return Err(format!(
                "pilot entered Jump with state age {age:?}, expected {fixed_step:?}"
            )
            .into());
        }
        if frame_index >= 32 {
            airborne |= !world.resource::<Run>().grounded;
        }
        if output.report.world_instances(target) < 12 {
            return Err("Relay Vault did not draw its level and rig".into());
        }
        let work = output.report.work;
        // Two-hop async cooked assets (NMAT -> NM3S and NVFX -> child GPU emitters) finish
        // hydrating by frame 5; every steady frame thereafter must allocate zero buffers/textures.
        if frame_index >= 6 {
            if !steady_gpu_work(work) {
                if !(42..=43).contains(&frame_index) {
                    return Err(format!(
                        "Relay Vault exceeded the GPU work budget on steady frame {frame_index}: {work:?}"
                    )
                    .into());
                }
                consecutive_warm = 0;
            } else {
                consecutive_warm += 1;
            }
        }
        if frame_index == 17 {
            rest = runner.readback_primary(&output)?;
            let mask = runner.readback_target(&output, world.resource::<ObjectiveMask>().image)?;
            let mask = mask.as_chunks::<4>().0;
            objective_pixels = mask.iter().filter(|pixel| pixel[0] == 255).count();
            if objective_pixels < 8 || objective_pixels >= mask.len() / 20 {
                return Err(format!(
                    "the objective mask contains {objective_pixels} covered pixels"
                )
                .into());
            }
            let pixels = rest.as_chunks::<4>().0;
            let colors = pixels.iter().collect::<BTreeSet<_>>();
            if colors.len() < 96 || pixels.iter().any(|pixel| pixel[3] != 255) {
                return Err(format!(
                    "Relay Vault produced only {} distinct pixels or incomplete coverage",
                    colors.len()
                )
                .into());
            }
        } else if frame_index == 35 {
            let moving = runner.readback_primary(&output)?;
            changed_pixels = rest
                .as_chunks::<4>()
                .0
                .iter()
                .zip(moving.as_chunks::<4>().0)
                .filter(|(a, b)| a != b)
                .count();
        }
        if matches!(frame_index, 17 | 31 | 35) {
            let pose = rig
                .joints
                .iter()
                .map(|&entity| {
                    world
                        .get::<Transform>(entity)
                        .copied()
                        .ok_or("pilot joint has no local pose")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if frame_index == 17 {
                rest_joints = pose;
            } else if frame_index == 31 {
                let max_angle = rest_joints
                    .iter()
                    .zip(&pose)
                    .map(|(rest, running)| {
                        rest.rotation
                            .dot(running.rotation)
                            .abs()
                            .clamp(0.0, 1.0)
                            .acos()
                            .to_degrees()
                    })
                    .fold(0.0_f32, f32::max);
                let stride = max_angle > 10.0;
                if state != "Run" || !stride {
                    let run = world.resource::<Run>();
                    let pos = world
                        .get::<Transform>(run.actors.player)
                        .map(|t| t.translation);
                    let fwd_fixed = world.resource::<FixedActionState>().button("move-forward");
                    let fwd_live = world
                        .resource::<nara::input::ActionState>()
                        .button("move-forward");
                    let fixed_tick = world.resource::<FixedTime>().tick();
                    return Err(format!(
                        "the cooked pilot did not sample its Run stride before Jump (state={state:?}, elapsed={age:?}, running={}, grounded={}, pos={pos:?}, fwd_fixed={fwd_fixed}, fwd_live={fwd_live}, tick={fixed_tick}, max_angle_deg={max_angle:.2})",
                        run.running, run.grounded
                    )
                    .into());
                }
            } else {
                pose_changes = rest_joints
                    .iter()
                    .zip(&pose)
                    .filter(|(before, after)| {
                        before.rotation.dot(after.rotation).abs() < 0.9999
                            || before.translation.distance_squared(after.translation) > 0.0001
                    })
                    .count();
            }
        }
        if frame_index >= 48
            && consecutive_warm >= MIN_WARM_FRAMES
            && motion_states.len() == 3
            && airborne
            && pulse_particles
            && gpu_sparks_fired
            && drone_moved
        {
            break;
        }
    }
    if consecutive_warm < MIN_WARM_FRAMES
        || changed_pixels < 300
        || motion_states.len() != 3
        || !airborne
        || pose_changes < 2
        || blink_peak < 0.90
        || footsteps == 0
        || !pulse_particles
        || !gpu_sparks_fired
        || !drone_moved
    {
        return Err(format!("Relay Vault GPU probe: {consecutive_warm} consecutive warm frames, {changed_pixels} changed pixels, states {motion_states:?}, airborne {airborne}, {pose_changes} changed joint poses, visor peak {blink_peak}, {footsteps} footsteps, particles {pulse_particles}, gpu_sparks_fired {gpu_sparks_fired}, drone moving {drone_moved}").into());
    }
    verify_quality_transitions(&mut runner)?;
    runner.finish()?;
    println!(
        "{backend:?}: Relay Vault verified Idle, Run and Jump, {pose_changes} changed joint poses, {changed_pixels} changed pixels, visor peak {blink_peak}, {footsteps} footsteps, {objective_pixels} mask pixels, pulse sparks, drone patrol and {consecutive_warm} steady GPU frames",
    );
    Ok(())
}

// New attachment sizes can allocate on a transition. Each preset must return
// to the same steady budget, including after revisiting the original tier.
fn verify_quality_transitions(runner: &mut OffscreenRunner) -> GameResult<()> {
    use nara::{core::MemoryPressureLevel, render_wgpu::RenderMemoryPressure};

    let initial = *runner.runtime().world().resource::<RenderQualityTier>();
    for index in 1..=RenderQualityTier::ALL.len() {
        let tiers = RenderQualityTier::ALL;
        let expected = tiers[(initial as usize + index) % tiers.len()];
        key(
            runner.runtime_mut(),
            KeyCode::F6,
            ButtonTransitionPhase::Pressed,
        )?;
        runner.step(STEP)?;
        key(
            runner.runtime_mut(),
            KeyCode::F6,
            ButtonTransitionPhase::Released,
        )?;
        runner.step_frames(4, STEP)?;
        if *runner.runtime().world().resource::<RenderQualityTier>() != expected {
            return Err(format!("quality shortcut did not select {expected}").into());
        }
        for _ in 0..MIN_WARM_FRAMES {
            let work = runner.step(STEP)?.report.work;
            if !steady_gpu_work(work) {
                return Err(
                    format!("{expected} did not return to steady GPU work: {work:?}").into(),
                );
            }
        }
    }
    runner.runtime_mut().with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world.insert_resource(RenderMemoryPressure(MemoryPressureLevel::Critical))
        })
    })?;
    runner.step(STEP)?;
    let world = runner.runtime().world();
    let mut views = world
        .try_query::<(&BloomSettings, &VolumetricFog3d, &SsrSettings)>()
        .ok_or("missing survey camera effects")?;
    let (bloom, fog, ssr) = views.single(world)?;
    if bloom.enabled || fog.enabled || ssr.enabled {
        return Err("critical pressure did not retire optional camera effects".into());
    }
    Ok(())
}

fn key(
    runtime: &mut RuntimeInstance,
    key: KeyCode,
    phase: ButtonTransitionPhase,
) -> GameResult<()> {
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.write_message(key_edge(key, phase)))
        })?
        .output
        .ok_or("could not send Relay Vault probe input")?;
    Ok(())
}
