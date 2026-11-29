use std::{sync::mpsc, time::Duration};

use nara::{
    prelude::*,
    render_core::{
        ExtractedViews, RenderWindowPacket, build_image_render_frame_packet,
        runtime_integration::build_window_overlay_frame_packet,
    },
    render_wgpu::{GpuContext, RenderInput, Renderer, WgpuImageOutput, wgpu},
    window::{WindowId, WindowResolution},
};

use crate::{BridgeResult, FretBridge, SharedUi, setup_scene};

const TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn verify() -> BridgeResult<()> {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let extent = Extent2d::new(480, 320).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let target = RenderTarget::Image(image.image());
    let mut app = App::new();
    let plugins = DefaultPlugins::headless().build();
    #[cfg(feature = "stock-ui")]
    let plugins = plugins.disable::<nara::ui::UiPlugin>();
    app.add_plugins(plugins)?
        .add_plugin(RenderPlugin::default())?
        .add_plugin(FretBridge {
            source: None,
            target,
        })?;
    let world = app.world_mut()?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.insert_resource(ClearColor(Color::rgb(0.01, 0.015, 0.025)));
    let camera = setup_scene(world, target)?;
    let mut renderer = Renderer::new(gpu.clone());
    renderer.adopt_passes(world)?;
    let mut runtime = RuntimeInstance::start(app)?;

    let mut captures = Vec::with_capacity(2);
    let mut frame_index = 0;
    for menu in [false, true] {
        if menu {
            runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.despawn(camera);
                })
            })?;
        }
        for warm_frame in 0..10 {
            frame_index += 1;
            runtime.drive(Duration::from_millis(16))?;
            let world = runtime.world();
            let views = world.resource::<ExtractedViews>();
            let packet = if menu {
                if !views.as_slice().is_empty() {
                    return Err("menu probe has a world camera".into());
                }
                build_window_overlay_frame_packet(
                    runtime.generation(),
                    frame_index,
                    RenderWindowPacket {
                        id: WindowId::PRIMARY,
                        resolution: WindowResolution::new(extent.width, extent.height),
                        present_mode: Default::default(),
                    },
                    None,
                )
                .ok_or("missing menu frame")?
                .with_image_target(image)?
            } else {
                build_image_render_frame_packet(
                    runtime.generation().into(),
                    frame_index,
                    views,
                    image,
                )?
                .ok_or("missing PBR camera frame")?
            };
            let input = RenderInput::capture(world, packet);
            let (output, report) = renderer.render_to_image(world, &input)?;
            let fret = world.non_send::<SharedUi>().borrow().last_work;
            if fret.draw_calls == 0
                || report.world_instances(input.packet().target()) != usize::from(!menu)
            {
                return Err(
                    format!("unexpected draw counts for menu={menu}, Fret {fret:?}").into(),
                );
            }
            if warm_frame >= 2
                && (!fret.is_steady()
                    || report.work.created_buffer_calls != 0
                    || report.work.created_texture_calls != 0)
            {
                return Err(format!(
                    "warmed menu={menu} allocated resources, Fret {fret:?}, Nara {:?}",
                    report.work
                )
                .into());
            }
            gpu.device().poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission),
                timeout: Some(TIMEOUT),
            })?;
            if warm_frame == 9 {
                captures.push(read_image(&gpu, &output)?);
            }
        }
    }
    let [scene, menu] = captures.as_slice() else {
        return Err("incomplete Fret readback".into());
    };
    let background = menu.last().ok_or("empty Fret menu readback")?;
    let mut overlay_pixels = 0;
    let mut changed_background = 0;
    for (scene, menu) in scene.iter().zip(menu) {
        let distinctive = menu[..3]
            .iter()
            .zip(&background[..3])
            .any(|(a, b)| a.abs_diff(*b) >= 24);
        if distinctive && scene == menu {
            overlay_pixels += 1;
        } else if !distinctive && scene != menu {
            changed_background += 1;
        }
    }
    if overlay_pixels < 256 || changed_background < 256 {
        return Err(format!("expected a retained HUD over both PBR and menu, got {overlay_pixels} matching HUD pixels and {changed_background} changing background pixels").into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: {overlay_pixels} common HUD pixels over PBR and the zero-camera menu, {changed_background} changing background pixels, eight warmed frames per mode without GPU buffer or texture growth",
        gpu.adapter().get_info().backend,
    );
    Ok(())
}

fn read_image(gpu: &GpuContext, output: &WgpuImageOutput) -> BridgeResult<Vec<[u8; 4]>> {
    let texture = output
        .native_texture()
        .ok_or("Fret readback output was lost")?;
    let extent = output.extent();
    let row = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("fret bridge readback"),
        size: u64::from(row) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (send, receive) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = send.send(result);
        });
    gpu.device().poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(TIMEOUT),
    })?;
    receive.recv_timeout(TIMEOUT)??;
    let bytes = buffer.slice(..).get_mapped_range()?;
    Ok(bytes
        .chunks_exact(row as usize)
        .flat_map(|row| row[..extent.width as usize * 4].chunks_exact(4))
        .map(|pixel| pixel.try_into().unwrap())
        .collect())
}
