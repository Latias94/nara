use std::{error::Error, sync::Arc};

use nara::{prelude::*, render3d::geometry};

#[cfg(not(target_arch = "wasm32"))]
use super::{offscreen_builder, read_pixels};
#[cfg(not(target_arch = "wasm32"))]
use nara::render_core::ExtractedViews;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

pub(super) const WINDOW_SIZE: (u32, u32) = (960, 720);
const COLUMNS: [(f32, f32); 3] = [(-1.35, 0.06), (0.0, 0.32), (1.35, 0.85)];
const ROWS: [(f32, f32); 2] = [(0.63, 0.0), (-0.63, 1.0)];

pub(super) fn setup(world: &mut World, target: RenderTarget) -> Result<(), Box<dyn Error>> {
    studio_camera(
        world,
        target,
        Transform::from_translation(5.0 * Vec3::Z),
        CameraProjection::Orthographic {
            height: 3.4,
            zoom: 1.,
            near: 0.1,
            far: 10.0,
        },
    )?;
    let sphere = geometry::sphere(0.51, 64, 32)?;
    for (y, metallic) in ROWS {
        for (x, roughness) in COLUMNS {
            let center = Vec3::new(x, y, 0.0);
            world.spawn((
                Name::new(format!("Metallic {metallic}, roughness {roughness}")),
                Mesh3d::from_mesh(Arc::clone(&sphere)),
                StandardMaterial::from_color(Color::rgb(0.85, 0.49, 0.19))
                    .roughness(roughness)
                    .metallic(metallic),
                Transform::from_translation(center),
                Visibility::Inherited,
            ));
            #[cfg(feature = "debug-draw")]
            if target == RenderTarget::PrimaryWindow {
                let bounds = sphere.bounds();
                let bounds = Aabb3d::new(bounds.min() + center, bounds.max() + center).unwrap();
                world
                    .resource_mut::<DebugDraw3d>()
                    .aabb(bounds, Color::WHITE);
            }
        }
    }
    Ok(())
}

pub(super) fn studio_camera(
    world: &mut World,
    target: RenderTarget,
    transform: Transform,
    projection: CameraProjection,
) -> Result<Entity, Box<dyn Error>> {
    const SIDE: usize = 64;
    let mut faces = std::array::from_fn(|_| vec![[0.028, 0.036, 0.052]; SIDE * SIDE]);
    faces[0].fill([0.48, 0.46, 0.41]);
    faces[2].fill([0.38, 0.40, 0.44]);
    faces[3].fill([0.12, 0.10, 0.08]);
    // The camera sees the dark -Z face. Two softboxes on +Z shape the reflections.
    for row in faces[4]
        .as_chunks_mut::<SIDE>()
        .0
        .iter_mut()
        .take(25)
        .skip(8)
    {
        row[7..25].fill([6.0, 5.1, 4.1]);
    }
    for row in faces[4]
        .as_chunks_mut::<SIDE>()
        .0
        .iter_mut()
        .take(52)
        .skip(20)
    {
        row[42..54].fill([1.3, 2.6, 5.2]);
    }
    let camera = world
        .spawn((
            Camera {
                target,
                projection,
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                ..Camera::pbr_3d()
            },
            transform,
            EnvironmentMap::try_cubemap(SIDE as u32, faces)?,
        ))
        .id();
    Ok(camera)
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    app.add_plugins(DefaultPlugins::offscreen())?;
    let extent = Extent2d::new(320, 240).unwrap();
    let mut builder = offscreen_builder(app, extent, None)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    setup(builder.app_mut().world_mut()?, target)?;
    let mut runner = builder.start()?;
    let output = runner.step(Duration::from_millis(17))?;
    let pixels = read_pixels(&runner, output, extent)?;

    let views = runner.runtime().world().resource::<ExtractedViews>();
    let view = views.as_slice().first().ok_or("missing gallery view")?;
    let sample = |column: usize, row: usize, offset: Vec2| -> Result<u16, Box<dyn Error>> {
        let world_point = Vec3::new(COLUMNS[column].0, ROWS[row].0, 0.0) + offset.extend(0.0);
        let point = view
            .world_to_viewport_3d(world_point)
            .ok_or("missing gallery projection")?;
        let [r, g, b, _] = *pixels
            .get((point.y as u32 * extent.width + point.x as u32) as usize)
            .ok_or("gallery sample is outside the image")?;
        Ok(u16::from(r) + u16::from(g) + u16::from(b))
    };
    let key_reflection = Vec2::new(-0.11, 0.11);
    let smooth_metal = sample(0, 1, Vec2::ZERO)?;
    let smooth_dielectric = sample(0, 0, Vec2::ZERO)?;
    let smooth_highlight = sample(0, 1, key_reflection)?;
    let rough_highlight = sample(2, 1, key_reflection)?;
    let rough_metal = sample(2, 1, Vec2::ZERO)?;
    let smooth_contrast = smooth_highlight.saturating_sub(smooth_metal);
    let rough_contrast = rough_highlight.abs_diff(rough_metal);
    if smooth_dielectric < smooth_metal + 40 || smooth_contrast < rough_contrast + 80 {
        return Err(format!(
            "expected visible metallic and roughness differences: dielectric {smooth_dielectric}, metal {smooth_metal}, smooth contrast {smooth_contrast}, rough contrast {rough_contrast}"
        )
        .into());
    }
    let backend = runner.renderer().context().adapter().get_info().backend;
    println!(
        "{backend:?}: dielectric {smooth_dielectric}, metal {smooth_metal}, smooth contrast {smooth_contrast}, rough contrast {rough_contrast}"
    );
    runner.finish()?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn capture(mut app: App, dir: &std::path::Path) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(dir)?;
    app.add_plugins(DefaultPlugins::offscreen())?;
    let extent = Extent2d::new(1280, 720).unwrap();
    let mut builder = offscreen_builder(app, extent, None)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    setup(builder.app_mut().world_mut()?, target)?;
    let mut runner = builder.start()?;
    let step = Duration::from_millis(17);
    let grid = runner.step(step)?;
    runner.write_primary_png(&grid, dir.join("pbr_demo.png"))?;
    // Isolate the metallic row and keep the studio softboxes out of the background.
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for (pose, mut visibility) in world
                    .query_filtered::<(&Transform, &mut Visibility), With<Mesh3d>>()
                    .iter_mut(world)
                {
                    if pose.translation.y == ROWS[0].0 {
                        *visibility = Visibility::Hidden;
                    }
                }
                let (mut camera, mut pose) = world
                    .query::<(&mut Camera, &mut Transform)>()
                    .single_mut(world)?;
                camera.projection = CameraProjection::Perspective {
                    fov_y: 35.0_f32.to_radians(),
                    near: 0.1,
                    far: Some(12.0),
                };
                pose.rotation = Quat::from_rotation_y(-0.24);
                pose.translation = Vec3::new(-0.16, ROWS[1].0, 0.0) + pose.rotation * Vec3::Z * 3.7;
                Ok::<_, Box<dyn Error>>(())
            })
        })?
        .output?;
    let materials = runner.step(step)?;
    runner.write_primary_png(&materials, dir.join("pbr_materials.png"))?;
    runner.finish()?;
    Ok(())
}
