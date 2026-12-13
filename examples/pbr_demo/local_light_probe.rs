use std::{error::Error, time::Duration};

use nara::{prelude::*, render3d::geometry};

use super::{offscreen_builder, read_pixels};

pub(super) fn verify(mut app: App) -> Result<(), Box<dyn Error>> {
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let extent = Extent2d::new(192, 144).unwrap();
    let mut builder = offscreen_builder(app, extent, Some(2))?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut()?;
    let position = Vec3::new(3.5, 3.2, 5.0);
    let view = Quat::from_rotation_arc(Vec3::NEG_Z, -position.normalize());
    world.spawn((
        Camera3d {
            target,
            ..Default::default()
        },
        Transform3d {
            translation: position,
            rotation: view,
            ..Default::default()
        },
    ));
    let matte = StandardMaterial::matte(Color::rgb(0.65, 0.65, 0.65), 1.0);
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(10.0))?),
        matte.clone(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.9, 1.6, 0.9))?),
        matte,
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

    let mut runner = builder.start()?;
    let set_shadows = |runtime: &mut RuntimeInstance, point_enabled, spot_enabled| {
        runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<PointLight>(point).unwrap().shadows_enabled = point_enabled;
                world.get_mut::<SpotLight>(spot).unwrap().shadows_enabled = spot_enabled;
            })
        })
    };
    set_shadows(runner.runtime_mut(), true, true)?;
    let delta = Duration::from_millis(16);
    let output = runner.step_frames(10, delta)?;
    let shadowed = read_pixels(&runner, output, extent)?;

    runner.warm_up_again(2);
    let mut shadow_count = [0; 2];
    for (light, (point_enabled, spot_enabled, channel)) in
        [(false, true, 0), (true, false, 2)].into_iter().enumerate()
    {
        set_shadows(runner.runtime_mut(), point_enabled, spot_enabled)?;
        let output = runner.step(delta)?;
        let single = read_pixels(&runner, output, extent)?;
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
    let backend = runner.renderer().context().adapter().get_info().backend;
    runner.finish()?;
    println!(
        "{backend:?}: {} point-shadow pixels and {} spot-shadow pixels, eight steady allocation-free frames",
        shadow_count[0], shadow_count[1],
    );
    Ok(())
}
