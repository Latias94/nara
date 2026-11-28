use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};

use nara::{
    prelude::*,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
    render3d::geometry,
};

use super::{procedural_cube, render_images, setup_scene};

const GRID_SIZE: u32 = 24;
const SAMPLE_COUNT: u64 = 120;
const WARMUP: u64 = 8;

pub(super) fn run(mut app: App) -> Result<(), Box<dyn Error>> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let context = GpuContext::request(instance, None)?;
    let info = context.adapter().get_info();
    let mut renderer = Renderer::new(context.clone());
    let extent = Extent2d::new(1920, 1080).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let world = app.world_mut()?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    setup_scene(
        world,
        RenderTarget::Image(image.image()),
        &procedural_cube()?,
    )?;
    let mesh = geometry::sphere(0.055, 12, 8)?;
    for row in 0..GRID_SIZE {
        for column in 0..GRID_SIZE {
            let x = (column as f32 - 11.5) * 0.14;
            let y = 0.0;
            let z = (row as f32 - 15.5) * 0.13;
            world.spawn((
                Mesh3d(Arc::clone(&mesh)),
                Transform3d::from_translation(Vec3::new(x, y, z)),
            ));
            let color = Color::rgba(0.4, 0.7, 1.0, 0.18);
            let sprite_position = Vec2::new(x * 0.94, (row as f32 - 11.5) * 0.062);
            world.spawn((
                Sprite::from_color(Vec2::splat(0.042), color),
                Transform2d::from_translation(sprite_position),
            ));
        }
    }
    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    let mut runtime = RuntimeInstance::start(app)?;
    let mut cpu = Vec::with_capacity(SAMPLE_COUNT as usize);
    let mut gpu = Vec::with_capacity(SAMPLE_COUNT as usize);
    for index in 1..=WARMUP + SAMPLE_COUNT {
        let start = Instant::now();
        runtime.drive(Duration::from_millis(17))?;
        let frame = render_images(&mut renderer, &runtime, index)?;
        let cpu_elapsed = start.elapsed();
        if index > WARMUP {
            let work = frame.report.work;
            if work.created_buffer_calls != 0 || work.created_texture_calls != 0 {
                return Err(
                    format!("steady mixed frame {index} allocated resources: {work:?}").into(),
                );
            }
            cpu.push(cpu_elapsed);
        }
        context.device().poll(wgpu::PollType::Wait {
            submission_index: Some(frame.report.submission),
            timeout: Some(Duration::from_secs(10)),
        })?;
        renderer.poll_gpu()?;
        if index > WARMUP
            && let Some(timing) = renderer
                .latest_gpu_timing()
                .filter(|timing| timing.frame_index == index)
        {
            gpu.push(timing.duration);
        }
    }
    runtime.finish()?;
    let measurements = |mut values: Vec<Duration>| {
        values.sort_unstable();
        let count = values.len();
        if count == 0 {
            return String::from("unavailable");
        }
        let millis = |rank: usize| values[rank - 1].as_secs_f64() * 1e3;
        format!(
            "p50={:.3} ms, p99={:.3} ms ({} samples)",
            millis(count.div_ceil(2)),
            millis((count * 99).div_ceil(100)),
            count
        )
    };
    println!(
        "{:?} {}, 1920×1080, {} meshes and {} sprites",
        info.backend,
        info.name,
        GRID_SIZE * GRID_SIZE + 2,
        GRID_SIZE * GRID_SIZE + 1
    );
    println!(
        "CPU drive and submit {}, GPU execution {}, zero steady resource creations",
        measurements(cpu),
        measurements(gpu)
    );
    Ok(())
}
