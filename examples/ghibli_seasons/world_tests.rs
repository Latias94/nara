//! Standalone art checks with fixed lighting, independent of the interactive director and HUD.
use super::*;
use crate::{ecosystem, materials, seasons::TimeOfDay, terrain_river};
use nara::{
    asset::model::MeshAsset,
    render_core::RenderTarget,
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig},
};
use std::time::{Duration, Instant};

fn build(world: &mut World) -> DemoResult<()> {
    let start = Instant::now();
    let c = SeasonController::default().climate();
    world.insert_resource(EnvironmentHistory3d::new(c.to_environment_frame()));
    materials::build_material_palette(world, &c)?;
    eprintln!("palette {:?}", start.elapsed());
    let mut rig =
        WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Y, Extent2d::new(480, 270).unwrap())?;
    terrain_river::spawn_terrain_and_river(world, &mut rig, &c)?;
    world.spawn(rig);
    eprintln!("terrain {:?}", start.elapsed());
    spawn_architecture(world, &c)?;
    eprintln!("village {:?}", start.elapsed());
    ecosystem::spawn_ecosystem(world, &c)?;
    eprintln!("complete world {:?}", start.elapsed());
    Ok(())
}
fn check(mesh: &MeshAsset) {
    assert!(mesh.bounds().min().is_finite() && mesh.bounds().max().is_finite());
    assert!(mesh.positions().iter().all(|p| p.is_finite()));
    assert!(
        mesh.attributes()
            .normals
            .as_ref()
            .unwrap()
            .iter()
            .all(|n| n.is_normalized())
    );
    assert!(
        mesh.attributes()
            .tangents
            .as_ref()
            .unwrap()
            .iter()
            .all(|t| t.is_finite())
    );
    assert!(mesh.draw_triangles().next().is_some());
    for triangle in mesh.draw_triangles() {
        let [a, b, c] = triangle.map(|i| mesh.positions()[i as usize]);
        assert!((b - a).cross(c - a).length_squared() > 0.0);
    }
}
#[test]
fn finite_geometry_and_stable_draws() -> DemoResult<()> {
    let mut world = World::new();
    build(&mut world)?;
    let mut count = 0;
    for group in world.query::<&MultiMesh3d>().iter(&world) {
        count += group.visible_instances().len();
        check(group.mesh.inline_asset().unwrap());
        assert_eq!(group.lods.len(), 2);
        for level in &group.lods {
            check(level.mesh.inline_asset().unwrap());
        }
    }
    eprintln!("forest {} trees", count / 2);
    assert!((1500..=3500).contains(&(count / 2)));
    for mesh in world.query::<&Mesh3d>().iter(&world) {
        check(mesh.0.inline_asset().unwrap());
    }
    for mesh in world.query::<&GpuParticleMesh3d>().iter(&world) {
        check(mesh.0.inline_asset().unwrap());
    }
    for (_, mesh) in world.resource::<Assets<MeshAsset>>().iter() {
        check(mesh);
    }
    assert_eq!(world.query::<&GiEmissiveProxy3d>().iter(&world).count(), 8);
    assert_eq!(world.query::<&FoliageField3d>().iter(&world).count(), 3);
    let draws = world
        .query::<&Mesh3d>()
        .iter(&world)
        .cloned()
        .collect::<Vec<_>>();
    let entities = world.entities().len();
    for season in [1.0, 2.0, 3.0, 0.0] {
        let ctrl = SeasonController::at(season, TimeOfDay::BlueHour);
        let c = ctrl.climate();
        materials::sync_material_palette(&mut world, &ctrl, &c);
        terrain_river::sync_terrain_and_river(&mut world, &ctrl, &c);
        sync_architecture(&mut world, &ctrl, &c);
        ecosystem::sync_ecosystem(&mut world, &ctrl, &c);
        assert_eq!(entities, world.entities().len());
        assert!(world.query::<&Mesh3d>().iter(&world).eq(&draws));
        assert_eq!(
            world.query::<&GpuParticleEmitter3d>().iter(&world).count(),
            5
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires a GPU and MILL_ART_OUTPUT directory"]
fn world_portraits() -> DemoResult<()> {
    let out = std::path::PathBuf::from(
        std::env::var_os("MILL_ART_OUTPUT").ok_or("missing MILL_ART_OUTPUT")?,
    );
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    eprintln!("{} {:?}", info.name, info.backend);
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let config = OffscreenRunnerConfig {
        gpu_timeout: crate::showcase_verify::submission_timeout(
            info.device_type,
            Duration::from_secs(30),
        ),
        ..Default::default()
    };
    let mut builder =
        OffscreenRunner::builder(gpu, app, Extent2d::new(1152, 648).unwrap(), config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut()?;
    build(world)?;
    let cam = world
        .spawn((
            Camera3d {
                target,
                clear_color: Some(Color::rgb(0.48, 0.72, 0.94)),
                ..Default::default()
            },
            RenderLayers::DEFAULT.with(terrain_river::WATER_RENDER_LAYER),
            Transform3d::IDENTITY,
        ))
        .id();
    let sun = world.spawn(DirectionalLight::default()).id();
    let sky = world.spawn(AmbientLight::default()).id();
    let mut runner = builder.start()?;
    for (shot, season) in CameraShotKind::ALL
        .into_iter()
        .zip([0.0, 1.0, 2.0, 3.0, 0.45])
    {
        runner.runtime_mut().with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let ctrl = SeasonController::at(
                    season,
                    if season == 3.0 {
                        TimeOfDay::BlueHour
                    } else {
                        TimeOfDay::Noon
                    },
                );
                let c = ctrl.climate();
                world.insert_resource(EnvironmentHistory3d::new(c.to_environment_frame()));
                materials::sync_material_palette(world, &ctrl, &c);
                terrain_river::sync_terrain_and_river(world, &ctrl, &c);
                sync_architecture(world, &ctrl, &c);
                ecosystem::sync_ecosystem(world, &ctrl, &c);
                world.entity_mut(sun).insert((
                    DirectionalLight {
                        intensity: c.sun_intensity,
                        color: c.sun_color,
                        shadows_enabled: true,
                    },
                    Transform3d::IDENTITY.with_looking_to(c.sun_direction, Y),
                ));
                world.entity_mut(sky).insert(AmbientLight {
                    intensity: c.ambient_intensity,
                    color: Color::rgb(0.82, 0.89, 1.0),
                });
                let (eye, focus, lens) = shot.pose();
                world
                    .entity_mut(cam)
                    .insert(Transform3d::from_translation(eye).looking_at(focus, Y));
                world.get_mut::<Camera3d>(cam).unwrap().projection = Projection3d::Perspective {
                    fov_y: 2.0 * (12.0 / lens).atan(),
                    near: 0.15,
                    far: None,
                };
            })
        })?;
        let output = runner.step_frames(20, Duration::from_millis(48))?;
        let work = output.report.work;
        eprintln!(
            "{shot:?} steady buffers {} textures {} bind groups {}",
            work.created_buffer_calls,
            work.created_texture_calls,
            work.total_bind_group_calls()
        );
        runner.write_primary_png(&output, out.join(format!("{}.png", shot.slug())))?;
    }
    for step in 0..16 {
        runner.runtime_mut().with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut ctrl = SeasonController::at(step as f32 * 0.25, TimeOfDay::Noon);
                ctrl.wheel_angle_rad = step as f32 * 0.02;
                let climate = ctrl.climate();
                world
                    .resource_mut::<EnvironmentHistory3d>()
                    .advance_with(climate.to_environment_frame(), 1.0 / 60.0);
                materials::sync_material_palette(world, &ctrl, &climate);
                terrain_river::sync_terrain_and_river(world, &ctrl, &climate);
                sync_architecture(world, &ctrl, &climate);
                ecosystem::sync_ecosystem(world, &ctrl, &climate);
            })
        })?;
        let output = runner.step(Duration::from_millis(16))?;
        let work = output.report.work;
        assert_eq!(
            (work.created_buffer_calls, work.created_texture_calls),
            (0, 0),
            "season step {step}"
        );
        eprintln!(
            "season step {step} buffers {} textures {} bind groups {}",
            work.created_buffer_calls,
            work.created_texture_calls,
            work.total_bind_group_calls()
        );
    }
    runner.finish()?;
    Ok(())
}
