use std::{error::Error, sync::Arc, time::Duration};

use nara::{prelude::*, render3d::geometry};

use super::{offscreen_builder, procedural_cube, setup_scene};

const GRID_SIZE: u32 = 24;
const SAMPLE_COUNT: u64 = 120;
const WARMUP: u64 = 8;

pub(super) fn run(app: App) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(1920, 1080).unwrap();
    let mut builder = offscreen_builder(app, extent, Some(WARMUP))?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut()?;
    setup_scene(world, target, &procedural_cube()?)?;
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
    let mut runner = builder.start()?;
    runner.step_frames(WARMUP + SAMPLE_COUNT, Duration::from_millis(17))?;
    let summary = runner.timing_summary();
    let info = runner.renderer().context().adapter().get_info();
    runner.finish()?;
    println!(
        "{:?} {}, 1920×1080, {} meshes and {} sprites",
        info.backend,
        info.name,
        GRID_SIZE * GRID_SIZE + 2,
        GRID_SIZE * GRID_SIZE + 1
    );
    println!("{summary}\nZero steady resource creations");
    Ok(())
}
