use std::{
    collections::BTreeSet,
    sync::mpsc,
    time::{Duration, Instant},
};

use nara::{
    app::FixedTime,
    input::ButtonTransitionPhase,
    prelude::*,
    render_core::{ExtractedViews, RenderFrameBuilder, RenderFrameTarget},
    render_wgpu::{
        GpuContext, RenderFrameOutput, Renderer,
        desktop::{DesktopPresentation, DesktopPresentedFrame},
        wgpu,
    },
    scene::animation::graph::AnimationGraphPlayer,
};

use crate::{
    GameResult, install_game,
    pilot::PilotRig,
    simulation::{Run, key_edge},
};

const STEP: Duration = Duration::from_millis(17);
const GPU_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_WARM_FRAMES: usize = 8;

pub(crate) fn install_window(app: &mut App) -> GameResult<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last: Option<DesktopPresentedFrame> = None;
    let mut warm_frames = 0;
    app.add_systems(
        Last,
        move |presentation: Res<DesktopPresentation>, mut exit: ResMut<AppExitRequests>| {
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
            _ => {}
        }
        runtime.drive(STEP)?;
        let world = runtime.world();
        let rig = world.resource::<PilotRig>();
        let player = world
            .get::<AnimationGraphPlayer>(rig.player)
            .ok_or("pilot animation graph player is missing")?;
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
                return Err(format!(
                    "Relay Vault allocated GPU resources on steady frame {frame_index}: {work:?}"
                )
                .into());
            }
            consecutive_warm += 1;
        }
        if frame_index == 17 {
            rest = read(&gpu, &output)?;
            let colors = rest.iter().collect::<BTreeSet<_>>();
            if colors.len() < 96 || rest.iter().any(|pixel| pixel[3] != 255) {
                return Err(format!(
                    "Relay Vault produced only {} distinct pixels or incomplete coverage",
                    colors.len()
                )
                .into());
            }
        } else if frame_index == 35 {
            let moving = read(&gpu, &output)?;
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
                // The cooked run stride bends a knee well beyond the idle cycle's range.
                let stride = rest_joints.iter().zip(&pose).any(|(rest, running)| {
                    rest.rotation.dot(running.rotation).abs() < 10_f32.to_radians().cos()
                });
                if state != "Run" || !stride {
                    return Err("the cooked pilot did not sample its Run stride before Jump".into());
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
        {
            break;
        }
    }
    if consecutive_warm < MIN_WARM_FRAMES
        || changed_pixels < 300
        || motion_states.len() != 3
        || !airborne
        || pose_changes < 2
    {
        return Err(format!("Relay Vault GPU probe: {consecutive_warm} consecutive warm frames, {changed_pixels} changed pixels, states {motion_states:?}, airborne {airborne}, {pose_changes} changed joint poses").into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: Relay Vault rendered Idle, Run, and Jump, with {pose_changes} changed joint poses, {changed_pixels} changed pixels, and {consecutive_warm} consecutive frames without new GPU buffers or textures",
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

fn read(gpu: &GpuContext, output: &RenderFrameOutput) -> GameResult<Vec<[u8; 4]>> {
    let [(_, image)] = output.images.as_slice() else {
        return Err("expected one Relay Vault image".into());
    };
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
