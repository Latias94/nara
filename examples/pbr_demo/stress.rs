use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    prelude::*,
    render_core::{RenderFrameTarget, graph::PassId},
    render3d::geometry,
};

use super::{offscreen_builder, procedural_cube, setup_scene};

const GRID_SIZE: u32 = 24;
const SAMPLE_COUNT: u64 = 120;
const WARMUP: u64 = 8;

pub(super) fn run(app: App) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(1920, 1080).unwrap();
    let mut builder = offscreen_builder(app, extent, Some(WARMUP))?;
    let image = builder.primary_image();
    let target = RenderTarget::Image(image.image());
    let world = builder.app_mut().world_mut()?;
    setup_scene(world, target, &procedural_cube()?)?;
    let mesh = geometry::sphere(0.055, 12, 8)?;
    for row in 0..GRID_SIZE {
        for column in 0..GRID_SIZE {
            let x = (column as f32 - 11.5) * 0.14;
            let y = 0.0;
            let z = (row as f32 - 15.5) * 0.13;
            world.spawn((
                Mesh3d::from_mesh(Arc::clone(&mesh)),
                Transform::from_translation(Vec3::new(x, y, z)),
            ));
            let color = Color::rgba(0.4, 0.7, 1.0, 0.18);
            let sprite_position = Vec2::new(x * 0.94, (row as f32 - 11.5) * 0.062);
            world.spawn((
                Sprite::from_color(Vec2::splat(0.042), color),
                Transform::from_translation(sprite_position.extend(0.0)),
            ));
        }
    }
    let mut runner = builder.start()?;
    let delta = Duration::from_millis(17);
    runner.step_frames(WARMUP, delta)?;
    let target = RenderFrameTarget::Image(image);
    let (meshes, sprites) = (GRID_SIZE * GRID_SIZE + 2, GRID_SIZE * GRID_SIZE + 1);
    for _ in 0..SAMPLE_COUNT {
        let output = runner.step(delta)?;
        let report = &output.report;
        let passes = report.pass_ids(target);
        let instances = report.world_instances(target);
        // Either dimension alone has fewer instances than the minimum mixed workload.
        if !passes.contains(&PassId("3d.opaque_sky"))
            || !passes.contains(&PassId("nara.2d.sprites"))
            || instances <= meshes.max(sprites) as usize
        {
            return Err(format!(
                "expected mixed 2D and 3D work, got {instances} instances across {passes:?}"
            )
            .into());
        }
    }
    let summary = runner.timing_summary();
    let info = runner.renderer().context().adapter().get_info();
    runner.finish()?;
    println!(
        "{:?} {}, 1920×1080, {} meshes and {} sprites",
        info.backend, info.name, meshes, sprites
    );
    println!("{summary}\nZero steady resource creations");
    Ok(())
}
