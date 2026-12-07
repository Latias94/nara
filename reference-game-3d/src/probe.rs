use std::{
    collections::BTreeSet,
    sync::mpsc,
    time::{Duration, Instant},
};

use nara::{
    app::FixedTime,
    ecs::{
        NonSend,
        bevy_ecs::message::{MessageCursor, Messages},
    },
    input::ButtonTransitionPhase,
    prelude::*,
    render_core::{ExtractedViews, RenderFrameBuilder, RenderFrameTarget},
    render_wgpu::{
        GpuContext, RenderFrameOutput, Renderer,
        desktop::{DesktopPresentation, DesktopPresentedFrame},
        wgpu,
    },
    scene::{
        animation::graph::{AnimationEvent, AnimationGraphPlayer},
        spatial::MorphWeights3d,
    },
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
const GPU_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_WARM_FRAMES: usize = 8;

mod terminal;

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
                    && frame.work.created_buffer_calls == 0
                    && frame.work.created_texture_calls == 0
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

pub(crate) fn verify_gpu(source: RuntimeAssetSource) -> GameResult<()> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?
        .add_plugins(RenderPlugin::default())?;
    let extent = Extent2d::new(320, 208).ok_or("invalid Relay Vault probe extent")?;
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    app.world_mut()?
        .resource_mut::<RenderImageTargets>()
        .insert(image);
    install_game(&mut app, RenderTarget::Image(image.image()), &source, false)?;

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let mut renderer = Renderer::new(gpu.clone());
    renderer.adopt_passes(app.world_mut()?)?;
    let mut runtime = RuntimeInstance::start(app)?;
    let target = RenderFrameTarget::Image(image);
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
    for frame_index in 1..=80 {
        match frame_index {
            18 => key(&mut runtime, KeyCode::KeyW, ButtonTransitionPhase::Pressed)?,
            32 => key(&mut runtime, KeyCode::Space, ButtonTransitionPhase::Pressed)?,
            33 => key(
                &mut runtime,
                KeyCode::Space,
                ButtonTransitionPhase::Released,
            )?,
            36 => key(&mut runtime, KeyCode::KeyW, ButtonTransitionPhase::Released)?,
            42 => {
                runtime.with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world.resource_mut::<Run>().phase = Phase::ChargeGate
                    });
                })?;
                key(&mut runtime, KeyCode::KeyE, ButtonTransitionPhase::Pressed)?;
            }
            43 => key(&mut runtime, KeyCode::KeyE, ButtonTransitionPhase::Released)?,
            _ => {}
        }
        runtime.drive(STEP)?;
        let world = runtime.world();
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
            .try_query::<(&MaintenanceDrone, &Transform3d)>()
            .ok_or("the maintenance drone did not spawn")?;
        let (_, drone_pose) = drone_query.single(world)?;
        let origin = *drone_origin.get_or_insert(drone_pose.translation);
        drone_moved |= origin.distance_squared(drone_pose.translation) > 0.55 * 0.55;
        if let Some(mut emitters) = world.try_query::<(&PulseSparks, &ParticleEmitter3d)>() {
            pulse_particles |= emitters
                .iter(world)
                .any(|(_, emitter)| emitter.live_count() > 0);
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
        let output = render(&mut renderer, &runtime, frame_index)?;
        if output.report.world_instances(target) < 12 {
            return Err("Relay Vault did not draw its level and rig".into());
        }
        let work = output.report.work;
        if frame_index >= 3 {
            if work.created_buffer_calls != 0 || work.created_texture_calls != 0 {
                if !(42..=43).contains(&frame_index) {
                    return Err(format!(
                        "Relay Vault allocated GPU resources on steady frame {frame_index}: {work:?}"
                    )
                    .into());
                }
                consecutive_warm = 0;
            } else {
                consecutive_warm += 1;
            }
        }
        if frame_index == 17 {
            rest = read(&gpu, &output, image.image())?;
            let mask = read(&gpu, &output, world.resource::<ObjectiveMask>().image)?;
            objective_pixels = mask.iter().filter(|pixel| pixel[0] == 255).count();
            if objective_pixels < 8 || objective_pixels >= mask.len() / 20 {
                return Err(format!(
                    "the objective mask contains {objective_pixels} covered pixels"
                )
                .into());
            }
            let colors = rest.iter().collect::<BTreeSet<_>>();
            if colors.len() < 96 || rest.iter().any(|pixel| pixel[3] != 255) {
                return Err(format!(
                    "Relay Vault produced only {} distinct pixels or incomplete coverage",
                    colors.len()
                )
                .into());
            }
        } else if frame_index == 35 {
            let moving = read(&gpu, &output, image.image())?;
            changed_pixels = rest
                .iter()
                .zip(moving.iter())
                .filter(|(a, b)| a != b)
                .count();
        } else {
            wait(&gpu, output.report.submission)?;
        }
        if matches!(frame_index, 17 | 31 | 35) {
            let pose = rig
                .joints
                .iter()
                .map(|&entity| {
                    world
                        .get::<Transform3d>(entity)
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
                        .get::<Transform3d>(run.actors.player)
                        .map(|t| t.translation);
                    let fwd_fixed = world
                        .resource::<nara::input::replay::FixedInput>()
                        .button("move-forward");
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
        || !drone_moved
    {
        return Err(format!("Relay Vault GPU probe: {consecutive_warm} consecutive warm frames, {changed_pixels} changed pixels, states {motion_states:?}, airborne {airborne}, {pose_changes} changed joint poses, visor peak {blink_peak}, {footsteps} footsteps, particles {pulse_particles}, drone moving {drone_moved}").into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: Relay Vault verified Idle, Run and Jump, {pose_changes} changed joint poses, {changed_pixels} changed pixels, visor peak {blink_peak}, {footsteps} footsteps, {objective_pixels} mask pixels, pulse sparks, drone patrol and {consecutive_warm} allocation-free GPU frames",
        gpu.adapter().get_info().backend
    );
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

fn render(
    renderer: &mut Renderer,
    runtime: &RuntimeInstance,
    index: u64,
) -> GameResult<RenderFrameOutput> {
    let world = runtime.world();
    let views = world.resource::<ExtractedViews>();
    let mut frame = RenderFrameBuilder::new(runtime.generation().into(), index, views);
    frame.add_image_targets(views.image_targets());
    Ok(renderer.render_frame(world, &frame.build()?, &[])?)
}

fn wait(gpu: &GpuContext, submission: wgpu::SubmissionIndex) -> GameResult<()> {
    gpu.device().poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(GPU_TIMEOUT),
    })?;
    Ok(())
}

fn read(
    gpu: &GpuContext,
    output: &RenderFrameOutput,
    handle: Handle<RenderImage2d>,
) -> GameResult<Vec<[u8; 4]>> {
    let (_, image) = output
        .images
        .iter()
        .find(|(packet, _)| packet.image() == handle)
        .ok_or("Relay Vault did not render the requested image")?;
    let texture = image
        .native_texture()
        .ok_or("Relay Vault image is unavailable")?;
    let size = texture.size();
    let row = (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let gpu_buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("Relay Vault readback"),
        size: u64::from(row) * u64::from(size.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &gpu_buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
        },
        size,
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (send, receive) = mpsc::channel();
    let slice = gpu_buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = send.send(result);
    });
    wait(gpu, submission)?;
    receive.recv_timeout(GPU_TIMEOUT)??;
    let bytes = slice.get_mapped_range()?;
    Ok(bytes
        .chunks_exact(row as usize)
        .flat_map(|row| {
            row[..size.width as usize * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
        })
        .collect())
}
