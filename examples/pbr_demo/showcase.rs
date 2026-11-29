use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor},
    prelude::*,
    render_core::ExtractedViews,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
    render3d::geometry,
};

use super::{read_image, render_images};

pub(super) const WINDOW_SIZE: (u32, u32) = (960, 720);
const COLUMNS: [(f32, f32); 3] = [(-1.35, 0.06), (0.0, 0.32), (1.35, 0.85)];
const ROWS: [(f32, f32); 2] = [(0.63, 0.0), (-0.63, 1.0)];

pub(super) fn setup(world: &mut World, target: RenderTarget) -> Result<(), Box<dyn Error>> {
    studio_camera(
        world,
        target,
        Transform3d::from_translation(5.0 * Vec3::Z),
        Projection3d::Orthographic {
            viewport_height: 3.4,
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
                Mesh3d(Arc::clone(&sphere)),
                StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::rgb(0.85, 0.49, 0.19),
                    metallic,
                    roughness,
                    ..Default::default()
                })?)),
                Transform3d::from_translation(center),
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
    transform: Transform3d,
    projection: Projection3d,
) -> Result<Entity, Box<dyn Error>> {
    const SIDE: usize = 64;
    let mut faces = std::array::from_fn(|_| vec![[0.028, 0.036, 0.052]; SIDE * SIDE]);
    faces[0].fill([0.48, 0.46, 0.41]);
    faces[2].fill([0.38, 0.40, 0.44]);
    faces[3].fill([0.12, 0.10, 0.08]);
    // The camera sees the dark -Z face. Two softboxes on +Z shape the reflections.
    for row in faces[4].chunks_exact_mut(SIDE).take(25).skip(8) {
        row[7..25].fill([6.0, 5.1, 4.1]);
    }
    for row in faces[4].chunks_exact_mut(SIDE).take(52).skip(20) {
        row[42..54].fill([1.3, 2.6, 5.2]);
    }
    let camera = world
        .spawn((
            Camera3d {
                target,
                projection,
                msaa: MsaaSamples::X4,
                ..Default::default()
            },
            transform,
            EnvironmentMap::cubemap(SIDE as u32, faces)?,
        ))
        .id();
    Ok(camera)
}

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let extent = Extent2d::new(320, 240).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let world = app.world_mut()?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    setup(world, RenderTarget::Image(image.image()))?;
    let context = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let mut renderer = Renderer::new(context.clone());
    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    let mut runtime = RuntimeInstance::start(app)?;
    runtime.drive(Duration::from_millis(17))?;
    let output = render_images(&mut renderer, &runtime, 1)?;
    let pixels = read_image(&context, &output, extent)?;
    renderer.check_errors()?;

    let views = runtime.world().resource::<ExtractedViews>();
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
    println!(
        "{:?}: dielectric {smooth_dielectric}, metal {smooth_metal}, smooth contrast {smooth_contrast}, rough contrast {rough_contrast}",
        context.adapter().get_info().backend,
    );
    runtime.finish()?;
    Ok(())
}
