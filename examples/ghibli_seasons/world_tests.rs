//! Standalone art checks with fixed lighting, independent of the interactive director and HUD.
use super::*;
use crate::{ecosystem, materials, seasons::TimeOfDay, terrain_river};
use nara::render_wgpu::OffscreenRunnerConfig;
use std::time::{Duration, Instant};

#[test]
fn canopy_shadow_coverage_validates_in_nonuniform_fragment_flow() -> DemoResult<()> {
    use nara::render_core::shader::wgsl::{parse_wgsl, validate_wgsl};

    let mut world = World::new();
    materials::build_material_palette(&mut world, &SeasonController::default().climate())?;
    let canopy = world.spawn_empty().id();
    materials::dress(&mut world, canopy, materials::Finish::Canopy);
    let shader = world.get::<ShaderMaterial3d>(canopy).unwrap().shader();
    // Call the real hook after divergence so implicit derivatives fail uniformity validation.
    let mut source = shader.source().to_owned();
    source.push_str(
        r#"
        @fragment fn check_canopy(@location(0) uv: vec2f) -> @location(0) f32 {
            var input: ShadowCoverageInput;
            input.uv0 = uv;
            input.instance_custom.w = 1.0;
            if uv.x > 0.0 { return shadow_coverage(input); }
            return 0.0;
        }
        "#,
    );
    validate_wgsl(&parse_wgsl(&source)?, &source)?;
    Ok(())
}

fn build(world: &mut World) -> DemoResult<()> {
    let start = Instant::now();
    let c = SeasonController::default().climate();
    world.insert_resource(crate::ShowcaseQuality::default());
    world.insert_resource(EnvironmentHistory3d::new(c.to_environment_frame()));
    materials::build_material_palette(world, &c)?;
    eprintln!("palette {:?}", start.elapsed());
    let mut rig =
        WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Y, Extent2d::new(480, 270).unwrap())?;
    terrain_river::spawn_terrain_and_river(world, Some(&mut rig), &c)?;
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
    let mut triangles = [0usize; 3];
    for group in world.query::<&MultiMesh3d>().iter(&world) {
        let instances = group.visible_instances().len();
        count += instances;
        for (total, mesh) in triangles
            .iter_mut()
            .zip(std::iter::once(&group.mesh).chain(group.lods.iter().map(|lod| &lod.mesh)))
        {
            *total += instances * (mesh.inline_asset().unwrap().indices().len() / 3);
        }
        check(group.mesh.inline_asset().unwrap());
        assert_eq!(group.lods.len(), 2);
        for level in &group.lods {
            check(level.mesh.inline_asset().unwrap());
        }
    }
    eprintln!("forest {} trees, LOD triangles {triangles:?}", count / 2);
    assert!(triangles[0] > triangles[1] && triangles[1] > triangles[2]);
    assert!(triangles[2] <= count / 2 * 650);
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
    app.add_plugins(DefaultPlugins::offscreen())?;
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
            Camera {
                target,
                clear_color: Some(Color::rgb(0.48, 0.72, 0.94)),
                ..Camera::pbr_3d()
            },
            Transform::IDENTITY,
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
                    Transform::IDENTITY.with_looking_to(c.sun_direction, Y),
                ));
                world.entity_mut(sky).insert(AmbientLight {
                    intensity: c.ambient_intensity,
                    color: Color::rgb(0.82, 0.89, 1.0),
                });
                let (eye, focus, lens) = shot.pose();
                world
                    .entity_mut(cam)
                    .insert(Transform::from_translation(eye).looking_at(focus, Y));
                world.get_mut::<Camera>(cam).unwrap().projection = CameraProjection::Perspective {
                    fov_y: 2.0 * (12.0 / lens).atan(),
                    near: 0.15,
                    far: None,
                };
            })
        })?;
        // Settle at the scrub cadence after accelerating surface accumulation, as in --verify.
        runner.step_frames(20, Duration::from_millis(48))?;
        let output = runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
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
        let output = runner.step(FixedTime::DEFAULT_TIMESTEP)?;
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

#[test]
fn fixed_climate_keeps_static_components_clean_and_wind_live() -> DemoResult<()> {
    use crate::{atmosphere, cameras, sync_world_now, tick_showcase_world};
    use nara::ecs::bevy_ecs::query::Changed;
    fn changes<T: Component>(world: &mut World) -> usize {
        world
            .query_filtered::<Entity, Changed<T>>()
            .iter(world)
            .count()
    }
    let mut world = World::new();
    build(&mut world)?;
    let ctrl = SeasonController::default();
    let climate = ctrl.climate();
    atmosphere::spawn_atmosphere_and_gi(&mut world, &climate)?;
    let camera = cameras::spawn_cameras(&mut world, RenderTarget::PrimaryWindow, &ctrl);
    atmosphere::install_camera_effects(&mut world, camera);
    world.insert_resource(ctrl);
    sync_world_now(&mut world);
    for _ in 0..20 {
        tick_showcase_world(&mut world);
    }
    let wind = |w: &World| {
        w.resource::<EnvironmentHistory3d>()
            .current()
            .wind_phase
            .advection()
    };
    let initial = wind(&world);
    world.clear_trackers();
    for _ in 0..12 {
        tick_showcase_world(&mut world);
    }
    assert_ne!(wind(&world), initial);
    assert_eq!(changes::<Transform>(&mut world), 1, "only the wheel spins");
    macro_rules! clean {
        ($($component:ty),*) => {
            $(assert_eq!(changes::<$component>(&mut world), 0, stringify!($component));)*
        };
    }
    clean!(
        DirectionalLight,
        AmbientLight,
        AtmosphericSky3d,
        VolumetricClouds3d,
        VolumetricGodrays3d,
        VolumetricFog3d,
        HeroCloudVolume3d,
        GiDirtyRegion3d,
        PointLight,
        GiEmissiveProxy3d,
        SurfaceAccumulationWarmSource3d,
        DepthOfFieldSettings,
        ShaderMaterial3d,
        GpuParticleEmitter3d,
        FoliageField3d,
        Water3d
    );
    world.resource_mut::<SeasonController>().paused = true;
    world.clear_trackers();
    let paused = wind(&world);
    tick_showcase_world(&mut world);
    assert_eq!(wind(&world), paused);
    clean!(Transform, GiDirtyRegion3d);
    {
        let mut ctrl = world.resource_mut::<SeasonController>();
        ctrl.set_target_season(3.0);
        ctrl.painterly_enabled = false;
        ctrl.ink_enabled = false;
    }
    tick_showcase_world(&mut world);
    let history = world.resource::<EnvironmentHistory3d>();
    assert_eq!(history.current(), history.previous());
    assert_eq!(history.current().climate_weights, [0., 0., 0., 1.]);
    assert_eq!(
        history.current().surface_targets.snow,
        world.resource::<SeasonController>().snow_state
    );
    assert_eq!(wind(&world), paused);
    assert!(!world.get::<PainterlySettings3d>(camera).unwrap().enabled);
    assert!(!world.get::<InkCreaseSettings3d>(camera).unwrap().enabled);
    clean!(CameraLightingCut3d);
    assert_eq!(changes::<GiDirtyRegion3d>(&mut world), 3);
    world.clear_trackers();
    world
        .resource_mut::<SeasonController>()
        .snap_to(2.0, TimeOfDay::GoldenHour);
    tick_showcase_world(&mut world);
    assert_eq!(changes::<HeroCloudVolume3d>(&mut world), 8);
    assert_eq!(changes::<DirectionalLight>(&mut world), 1);
    clean!(GiDirtyRegion3d);
    let first_cut = *world.get::<CameraLightingCut3d>(camera).unwrap();
    world.clear_trackers();
    world
        .resource_mut::<SeasonController>()
        .snap_to(2.1, TimeOfDay::GoldenHour);
    tick_showcase_world(&mut world);
    clean!(CameraLightingCut3d);
    world.resource_mut::<SeasonController>().time_of_day = TimeOfDay::Moonlight;
    tick_showcase_world(&mut world);
    assert_ne!(world.get::<CameraLightingCut3d>(camera), Some(&first_cut));
    world.clear_trackers();
    tick_showcase_world(&mut world);
    clean!(CameraLightingCut3d);
    Ok(())
}

#[test]
fn diagnostic_switches_are_independent() -> DemoResult<()> {
    for (index, name) in [
        "cloud-deck",
        "hero-clouds",
        "godrays",
        "froxel-fog",
        "particles",
    ]
    .into_iter()
    .enumerate()
    {
        let mut quality = crate::ShowcaseQuality::default();
        quality.apply_skip(name)?;
        assert_eq!(
            [
                quality.skip_cloud_deck,
                quality.skip_hero_clouds,
                quality.skip_godrays,
                quality.skip_froxel_fog,
                quality.skip_particles
            ],
            std::array::from_fn(|i| i == index)
        );
        assert!(!quality.skip_clouds && !quality.skip_fog);
        let mut world = World::new();
        world.insert_resource(quality);
        crate::atmosphere::spawn_atmosphere_and_gi(
            &mut world,
            &SeasonController::default().climate(),
        )?;
        assert_eq!(
            world.query::<&VolumetricClouds3d>().single(&world)?.density > 0.0,
            index != 0
        );
        assert_eq!(
            world
                .query::<&HeroCloudVolume3d>()
                .iter(&world)
                .filter(|tower| tower.enabled)
                .count(),
            if index == 1 { 0 } else { 8 }
        );
        assert_eq!(
            world
                .query::<&VolumetricGodrays3d>()
                .single(&world)?
                .enabled,
            index != 2
        );
        assert_eq!(
            world.query::<&VolumetricFog3d>().single(&world)?.enabled,
            index != 3
        );
    }
    Ok(())
}
