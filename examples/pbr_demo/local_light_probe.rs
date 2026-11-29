use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor},
    prelude::*,
    render_wgpu::{GpuContext, RenderPassRegistry, Renderer, wgpu},
    render3d::geometry,
};

use super::{read_image, render_images};

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )?;
    let mut renderer = Renderer::new(gpu.clone());
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let world = app.world_mut()?;
    let extent = Extent2d::new(192, 144).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    world.resource_mut::<RenderImageTargets>().insert(image);
    let position = Vec3::new(3.5, 3.2, 5.0);
    let view = Quat::from_rotation_arc(Vec3::NEG_Z, -position.normalize());
    world.spawn((
        Camera3d {
            target: RenderTarget::Image(image.image()),
            ..Default::default()
        },
        Transform3d {
            translation: position,
            rotation: view,
            ..Default::default()
        },
    ));
    let matte = Arc::new(Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.65, 0.65, 0.65),
        roughness: 1.0,
        ..Default::default()
    })?);
    world.spawn((
        Mesh3d(geometry::plane(Vec2::splat(10.0))?),
        StandardMaterial(Arc::clone(&matte)),
    ));
    world.spawn((
        Mesh3d(geometry::cuboid(Vec3::new(0.9, 1.6, 0.9))?),
        StandardMaterial(matte),
        Transform3d::from_translation(Vec3::Y * 0.8),
    ));
    let point = world
        .spawn((
            PointLight {
                color: Color::rgb(1.0, 0.1, 0.1),
                range: 12.0,
                intensity: 55.0,
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::new(-2.3, 2.8, -0.9)),
        ))
        .id();
    let spot_position = Vec3::new(2.0, 3.5, -2.3);
    let spot = world
        .spawn((
            SpotLight {
                color: Color::rgb(0.1, 0.3, 1.0),
                range: 12.0,
                intensity: 75.0,
                ..Default::default()
            },
            Transform3d {
                translation: spot_position,
                rotation: Quat::from_rotation_arc(Vec3::NEG_Z, -spot_position.normalize()),
                ..Default::default()
            },
        ))
        .id();

    *renderer.passes_mut() = world
        .remove_non_send::<RenderPassRegistry>()
        .ok_or("missing render pass registry")?;
    let mut runtime = RuntimeInstance::start(app)?;
    let set_shadows = |runtime: &mut RuntimeInstance, point_enabled, spot_enabled| {
        runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<PointLight>(point).unwrap().shadows_enabled = point_enabled;
                world.get_mut::<SpotLight>(spot).unwrap().shadows_enabled = spot_enabled;
            })
        })
    };
    set_shadows(&mut runtime, true, true)?;
    let mut shadowed = Vec::new();
    for frame in 1..=10 {
        runtime.drive(Duration::from_millis(16))?;
        let output = render_images(&mut renderer, &runtime, frame)?;
        if frame > 2
            && (output.report.work.created_buffer_calls != 0
                || output.report.work.created_texture_calls != 0)
        {
            return Err(format!(
                "warmed local shadows allocated GPU resources: {:?}",
                output.report.work
            )
            .into());
        }
        if frame < 10 {
            gpu.device().poll(wgpu::PollType::Wait {
                submission_index: Some(output.report.submission),
                timeout: Some(Duration::from_secs(10)),
            })?;
        } else {
            shadowed = read_image(&gpu, &output, extent)?;
        }
    }

    let mut shadow_count = [0; 2];
    for (light, (point_enabled, spot_enabled, channel)) in
        [(false, true, 0), (true, false, 2)].into_iter().enumerate()
    {
        set_shadows(&mut runtime, point_enabled, spot_enabled)?;
        runtime.drive(Duration::from_millis(16))?;
        let single = read_image(
            &gpu,
            &render_images(&mut renderer, &runtime, 11 + light as u64)?,
            extent,
        )?;
        shadow_count[light] = single
            .iter()
            .zip(&shadowed)
            .filter(|(lit, shadow)| lit[channel].saturating_sub(shadow[channel]) >= 16)
            .count();
    }
    if shadow_count.iter().any(|&pixels| pixels < 16) {
        return Err(format!(
            "expected visible point and spot shadows, found {shadow_count:?} pixels"
        )
        .into());
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!(
        "{:?}: {} point-shadow pixels and {} spot-shadow pixels, eight steady allocation-free frames",
        gpu.adapter().get_info().backend,
        shadow_count[0],
        shadow_count[1],
    );
    Ok(())
}
