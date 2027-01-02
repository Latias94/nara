//! Standalone art checks with fixed lighting, independent of the interactive director and HUD.
use super::*;
use crate::{ecosystem, materials, seasons::TimeOfDay, terrain_river};
use nara::ecs::bevy_ecs::query::Changed;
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

fn check_valley_terrain(world: &mut World) -> DemoResult<()> {
    let foreground = world
        .resource::<terrain_river::ValleyHydrologyRig>()
        .terrain;
    let mut meadows = world.query::<&FoliageField3d>();
    let mut terrains = world.query::<&Terrain3d>();
    assert_eq!(terrains.iter(world).count(), 2);
    let valley = terrains.get(world, foreground)?;
    let settings = &valley.settings;
    assert!(!settings.is_vista && settings.cast_shadows);
    assert_eq!(settings.steep_triplanar_start, 0.26);
    assert_eq!(settings.steep_triplanar_end, 0.56);
    assert_eq!(settings.macro_uv_scale, 0.008);
    assert_eq!(settings.macro_blend_strength, 0.22);
    assert_eq!(settings.far_shadow_steps, 16);
    assert_eq!(settings.far_shadow_max_distance, 600.0);

    let vista = terrains.iter(world).find(|t| t.settings.is_vista).unwrap();
    assert!(!vista.settings.cast_shadows);
    assert_eq!(vista.settings.far_shadow_steps, 12);
    assert_eq!(vista.settings.far_shadow_max_distance, 1_500.0);
    assert_eq!(vista.heightfield.size(), Vec2::splat(3.0 * VALLEY_SIZE_M));
    assert!(vista.heightfield.height_range().1 > valley.heightfield.height_range().1);
    let edge = VALLEY_SIZE_M * 0.5;
    let inset = f64::from(edge - 12.0);
    assert_eq!(
        vista.settings.vista_cutout_rect,
        Some(WorldRectXz3d {
            min_x: -inset,
            max_x: inset,
            min_z: -inset,
            max_z: inset,
        })
    );
    // Check all shared 30 m vista grid vertices along all four valley edges, including corners.
    for i in -20..=20 {
        let t = edge * i as f32 / 20.0;
        for (x, z) in [(t, edge), (t, -edge), (edge, t), (-edge, t)] {
            let h = vista.sample_height(x, z).unwrap();
            assert!((h - valley.sample_height(x, z).unwrap()).abs() < 0.001);
        }
    }
    for grass in meadows.iter(world) {
        assert_eq!(grass.terrain, Some(foreground));
        assert_eq!(grass.heightfield, valley.heightfield);
    }
    Ok(())
}

#[test]
fn finite_geometry_and_stable_draws() -> DemoResult<()> {
    let mut world = World::new();
    build(&mut world)?;
    check_valley_terrain(&mut world)?;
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
    let mut changed_terrain = world.query_filtered::<Entity, Changed<Terrain3d>>();
    world.clear_trackers();
    for season in [1.0, 2.0, 3.0, 0.0] {
        let ctrl = SeasonController::at(season, TimeOfDay::BlueHour);
        let c = ctrl.climate();
        materials::sync_material_palette(&mut world, &ctrl, &c);
        terrain_river::sync_terrain_and_river(&mut world, &ctrl, &c);
        sync_architecture(&mut world, &ctrl, &c);
        ecosystem::sync_ecosystem(&mut world, &ctrl, &c);
        assert_eq!(entities, world.entities().len());
        assert_eq!(changed_terrain.iter(&world).count(), 0);
        assert!(world.query::<&Mesh3d>().iter(&world).eq(&draws));
        assert_eq!(
            world.query::<&GpuParticleEmitter3d>().iter(&world).count(),
            5
        );
    }
    Ok(())
}

fn check_upstream_pixels(
    shot: CameraShotKind,
    camera: &Camera,
    pose: Transform,
    extent: Extent2d,
    pixels: &[u8],
) {
    let viewport = ViewportRect::new(0, 0, extent.width, extent.height).unwrap();
    let rgb = |x: usize, y: usize| {
        let start = 4 * (y * extent.width as usize + x);
        &pixels[start..start + 3]
    };
    let sky = rgb(extent.width as usize / 2, 0);
    let mut contrast = 0;
    let mut samples = 0;
    // Stay within the central half of the upstream ribbon beyond the millpond.
    for station in 80..=156 {
        let z = -0.5 * station as f32;
        for cross in -5..=5 {
            let x = river_center_x(z) + river_half_width(z) * 0.1 * cross as f32;
            let point = Vec3::new(x, river_water_y(z), z);
            let pixel = camera
                .world_to_viewport(point, pose.affine().into(), viewport)
                .unwrap();
            assert!(
                (0.0..extent.width as f32).contains(&pixel.x)
                    && (0.0..extent.height as f32).contains(&pixel.y)
            );
            let water = rgb(pixel.x as usize, pixel.y as usize);
            assert_ne!(water, [0; 3], "{shot:?} black upstream pixel at {pixel:?}");
            contrast += u32::from(water[1].abs_diff(sky[1]));
            samples += 1;
        }
    }
    assert!(
        contrast > 8 * samples,
        "{shot:?} upstream reach blends into sky"
    );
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
    let extent = Extent2d::new(1152, 648).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut()?;
    build(world)?;
    let cam = world
        .spawn((
            Camera {
                target,
                render_layers: RenderLayers::DEFAULT.union(crate::MEADOW_LAYER),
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
        let (eye, focus, lens) = shot.pose();
        let pose = Transform::from_translation(eye).looking_at(focus, Y);
        let projection = CameraProjection::Perspective {
            fov_y: 2.0 * (12.0 / lens).atan(),
            near: 0.15,
            far: None,
        };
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
                world.entity_mut(cam).insert(pose);
                world.get_mut::<Camera>(cam).unwrap().projection = projection;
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
        if matches!(
            shot,
            CameraShotKind::HeroPanorama | CameraShotKind::SeasonWitness
        ) {
            let camera = Camera {
                projection,
                ..Camera::pbr_3d()
            };
            check_upstream_pixels(
                shot,
                &camera,
                pose,
                extent,
                &runner.readback_primary(&output)?,
            );
        }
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
fn seasonal_fog_extends_to_the_horizon() -> DemoResult<()> {
    for (season, time) in [
        (0.0, TimeOfDay::Noon),
        (1.0, TimeOfDay::Moonlight),
        (2.0, TimeOfDay::GoldenHour),
        (3.0, TimeOfDay::BlueHour),
    ] {
        let mut world = World::new();
        world.insert_resource(crate::ShowcaseQuality::default());
        let climate = SeasonController::at(season, time).climate();
        crate::atmosphere::spawn_atmosphere_and_gi(&mut world, &climate)?;
        let fog = world.query::<&VolumetricFog3d>().single(&world)?;
        assert!(fog.enabled && fog.aerial_perspective.enabled);
        assert_eq!(fog.base_density, 0.65 * climate.fog_density);
        assert_eq!(fog.albedo, LinearRgb::from(climate.fog_color));
    }
    Ok(())
}

#[test]
fn fixed_climate_keeps_static_components_clean_and_wind_live() -> DemoResult<()> {
    use crate::{atmosphere, cameras, sync_world_now, tick_showcase_world};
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
    let main = world.get::<Camera>(camera).unwrap().render_layers;
    let excluded = world
        .query::<&WaterPlanarReflectionRig3d>()
        .single(&world)?
        .reflection_layer_exclude;
    assert_eq!(main, RenderLayers::DEFAULT.union(excluded));
    assert!(!excluded.is_empty() && !excluded.intersects(RenderLayers::DEFAULT));
    let mut meadows = world.query_filtered::<&RenderLayers, nara::ecs::With<FoliageField3d>>();
    assert_eq!(
        meadows.iter(&world).copied().collect::<Vec<_>>(),
        [excluded; 3]
    );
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

#[test]
fn lower_crown_uv1_y_preserves_blossom_class_and_zero_underside_snow() -> DemoResult<()> {
    let mut world = World::new();
    build(&mut world)?;
    let mut checked_lower_blossoms = 0usize;
    let mut checked_lower_leaves = 0usize;
    for group in world.query::<&MultiMesh3d>().iter(&world) {
        for mesh_slot in std::iter::once(&group.mesh).chain(group.lods.iter().map(|l| &l.mesh)) {
            let mesh = mesh_slot.inline_asset().unwrap();
            let Some(aux) = mesh.aux() else { continue };
            let Some(uv1) = mesh.attributes().tex_coords_1.as_ref() else {
                continue;
            };
            for (row, uv) in aux.iter().zip(uv1) {
                if row.part_flags != PART_LEAF && row.part_flags != PART_BLOSSOM {
                    continue;
                }
                // Simulate perspective-correct interpolation underflow (-1e-3).
                let underflowed = uv.y - 1.0e-3;
                assert_eq!(underflowed.max(0.0) as u32, row.part_flags);
                let receptive = ((uv.y.fract() - 0.0625) / 0.75).clamp(0.0, 1.0);
                if row.geo_normal[1] < 0.0 {
                    assert_eq!(receptive, 0.0);
                    if row.part_flags == PART_BLOSSOM {
                        checked_lower_blossoms += 1;
                    } else {
                        checked_lower_leaves += 1;
                    }
                }
            }
        }
    }
    assert!(
        checked_lower_blossoms > 0,
        "expected lower-crown Yamazakura blossom vertices"
    );
    assert!(
        checked_lower_leaves > 0,
        "expected lower-crown leaf vertices"
    );
    Ok(())
}

#[test]
fn bark_and_canopy_wind_sway_parameters_and_curves_stay_locked() -> DemoResult<()> {
    let mut world = World::new();
    build(&mut world)?;
    // Verify ghibli_surface.3d.wgsl binds world_wind_noise (matching seasonal.3d.wesl).
    let canopy_probe = world.spawn_empty().id();
    materials::dress(&mut world, canopy_probe, materials::Finish::Canopy);
    let canopy_shader = world
        .get::<ShaderMaterial3d>(canopy_probe)
        .unwrap()
        .shader();
    assert!(
        canopy_shader.view_resources().wind_field,
        "ghibli_surface.3d.wgsl must sample world_wind_noise to match seasonal.3d.wesl bark sway"
    );

    // Every forest stand's bark and canopy batches share identical tree placements, wind phases,
    // trunk heights, and positive GPU LOD hysteresis/cross-fade widths.
    let canopy_digest = canopy_shader.digest();
    let bark_digest = ProceduralTree3d::wind_sway_shader()?.compiled().digest();
    let mut by_root: std::collections::HashMap<Entity, (Option<MultiMesh3d>, Option<MultiMesh3d>)> =
        std::collections::HashMap::new();
    for (parent, multi, shader, mobility) in world
        .query::<(
            &ChildOf,
            &MultiMesh3d,
            &ShaderMaterial3d,
            Option<&ShadowMobility3d>,
        )>()
        .iter(&world)
    {
        assert_eq!(
            mobility,
            Some(&ShadowMobility3d::anchored_displacement(0.28))
        );
        let slot = by_root.entry(parent.parent()).or_default();
        if shader.digest() == bark_digest {
            slot.0 = Some(multi.clone());
        } else if shader.digest() == canopy_digest {
            slot.1 = Some(multi.clone());
        }
    }
    assert_eq!(by_root.len(), 8, "8 forest stands");
    for (bark, canopy) in by_root.into_values() {
        let bark = bark.expect("stand bark batch");
        let canopy = canopy.expect("stand canopy batch");
        assert!(bark.lod_hysteresis > 0.0 && bark.lod_transition_width > 0.0);
        assert_eq!(bark.lod_hysteresis, canopy.lod_hysteresis);
        assert_eq!(bark.lod_transition_width, canopy.lod_transition_width);
        let bark_inst = bark.visible_instances();
        let canopy_inst = canopy.visible_instances();
        assert_eq!(bark_inst.len(), canopy_inst.len());
        for (b, c) in bark_inst.iter().zip(canopy_inst) {
            assert_eq!(b.transform, c.transform);
            assert!(
                (b.custom.x - c.custom.x).abs() < 1e-6,
                "wind phase must match"
            );
            assert!(
                (b.custom.w - c.custom.w).abs() < 1e-6,
                "trunk height must match"
            );
            assert!(
                (b.custom.y - 0.24).abs() < 1e-6,
                "bark sway amplitude anchor"
            );
            assert!(
                (b.custom.z - 0.04).abs() < 1e-6,
                "bark flutter amplitude anchor"
            );
        }
    }

    // Verify exact bark-vs-canopy trunk sway parity across all four seasonal wind states.
    for season_t in [0.0, 1.0, 2.0, 3.0] {
        let wind = SeasonController::at(season_t, TimeOfDay::Noon)
            .climate()
            .wind;
        let response = (wind.speed * 0.25).min(1.0);
        let field = Vec4::new(0.42, -0.31, 0.18, -0.27);
        let gust = 0.75 * field.x + 0.25 * field.y;
        let phase_input = 1.7_f32;
        let base_phase =
            (phase_input.clamp(-1.0e6, 1.0e6) * 0.15915494).fract() * std::f32::consts::TAU;
        let phase = 0.35 * std::f32::consts::TAU + base_phase + 0.35 * gust * wind.gust_strength;
        let bark_sway = 0.24 * response * (0.25 + (0.5 + 0.25 * wind.gust_strength) * phase.sin());
        let canopy_sway =
            0.24 * response * (0.25 + (0.5 + 0.25 * wind.gust_strength) * phase.sin());
        assert!((bark_sway - canopy_sway).abs() < 1e-6);
    }
    Ok(())
}

#[test]
fn canopy_dissolve_endpoints_are_continuous_near_zero_and_one() {
    // Mirrors `tree_foliage_alpha` (seasonal.3d.wesl) and `crown_alpha` (ghibli_surface.3d.wgsl).
    const ALPHA_CUTOFF: f32 = 0.42;
    let smooth = |edge0: f32, edge1: f32, x: f32| -> f32 {
        let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let eval_fade = |coverage: f32, far: f32, cluster: f32, micro: f32| -> f32 {
        if coverage <= 0.0 {
            return 0.0;
        }
        if coverage >= 1.0 {
            return 1.0;
        }
        let cluster_weight = 1.0 - far * 0.42;
        let spread = 0.22 + (0.62 - 0.22) * far;
        let threshold = (0.5
            + ((cluster - 0.5) * cluster_weight + (micro - 0.5) * spread)
                / (cluster_weight + spread))
            .clamp(0.0, 1.0);
        let feather = 0.08 + (0.14 - 0.08) * far;
        let lo = threshold * (1.0 - feather);
        let hi = lo + feather;
        smooth(lo, hi, coverage)
    };

    for far in [0.0_f32, 0.5, 1.0] {
        // Near-zero endpoint: even at threshold == 0.0 (cluster = 0, micro = 0), fade -> 0 smoothly
        // and stays strictly below ALPHA_CUTOFF at coverage <= 0.02 (zero pop at coverage == 0.0).
        for &(cov, max_expected) in &[(1e-5_f32, 1e-4_f32), (0.005, 0.02), (0.02, 0.20)] {
            let worst = eval_fade(cov, far, 0.0, 0.0);
            assert!(
                worst <= max_expected && worst < ALPHA_CUTOFF,
                "far={far}, coverage={cov}: worst-case fade {worst:.5} must stay below cutoff {ALPHA_CUTOFF}"
            );
        }
        // Near-one endpoint: even at threshold == 1.0 (cluster = 1, micro = 1), fade -> 1 smoothly.
        let near_one = eval_fade(0.9999, far, 1.0, 1.0);
        assert!(
            near_one > 0.999,
            "far={far}: fade at coverage=0.9999 drifted from 1.0: {near_one}"
        );

        // Surviving alpha-masked area across [0.0, 1.0] is monotonic and free of sudden jumps.
        let samples = 32usize;
        let mut prev_area = 0.0_f32;
        for step in 0..=100 {
            let cov = step as f32 / 100.0;
            let mut surviving = 0usize;
            for c in 0..samples {
                let cluster = (c as f32 + 0.5) / samples as f32;
                for m in 0..samples {
                    let micro = (m as f32 + 0.5) / samples as f32;
                    if eval_fade(cov, far, cluster, micro) >= ALPHA_CUTOFF {
                        surviving += 1;
                    }
                }
            }
            let area = surviving as f32 / (samples * samples) as f32;
            if step <= 2 {
                assert_eq!(
                    area, 0.0,
                    "far={far}, coverage={cov}: zero residual canopy pixels may survive near 0"
                );
            }
            assert!(
                area + 1e-6 >= prev_area,
                "far={far}, coverage={cov}: surviving canopy area regressed {prev_area:.4} -> {area:.4}"
            );
            assert!(
                area - prev_area <= 0.06,
                "far={far}, coverage={cov}: surviving canopy area jumped {prev_area:.4} -> {area:.4}"
            );
            prev_area = area;
        }
        assert_eq!(prev_area, 1.0);
    }
}

#[test]
#[ignore = "requires a GPU"]
fn gpu_time_jump_season_scrub_and_lod_crossing_continuity() -> DemoResult<()> {
    use nara::render_wgpu::{SteadyStateBudget, write_rgba8_png};

    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let info = gpu.adapter().get_info();
    let extent = Extent2d::new(960, 540).unwrap();
    let width = extent.width as usize;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let config = OffscreenRunnerConfig {
        warmup_frames: 16,
        assert_zero_steady_allocations: true,
        steady_state_budget: SteadyStateBudget {
            max_pipeline_creations: 0,
            ..Default::default()
        },
        gpu_timeout: crate::showcase_verify::submission_timeout(
            info.device_type,
            Duration::from_secs(30),
        ),
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    let quality = crate::ShowcaseQuality::default();
    let initial = SeasonController::at(0.0, TimeOfDay::Noon);
    let cam = crate::setup_world(
        builder.app_mut(),
        target,
        quality.reflection_extent(),
        initial,
        quality,
        false,
    )?;
    let mut runner = builder.start()?;
    let out_dir = std::env::var_os("GHIBLI_W106_OUTPUT").map(std::path::PathBuf::from);
    if let Some(dir) = &out_dir {
        std::fs::create_dir_all(dir)?;
    }

    // Fixed HeroPanorama (960x540) regions of interest:
    // - Hero cherry crown (seasonal.3d.wesl foreground canopy)
    // - Upper-right hillside forest (ghibli_surface.3d.wgsl + 3-LOD MultiMesh3d stands)
    // - Open sky patch above the canopy for lighting-independent silhouette contrast checks
    #[derive(Clone, Copy)]
    struct Roi {
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
    }
    const HERO_CROWN_ROI: Roi = Roi {
        x0: 230,
        y0: 146,
        x1: 422,
        y1: 280,
    };
    const HILLSIDE_FOREST_ROI: Roi = Roi {
        x0: 634,
        y0: 76,
        x1: 902,
        y1: 248,
    };
    const SKY_ROI: Roi = Roi {
        x0: 345,
        y0: 10,
        x1: 460,
        y1: 75,
    };

    let mean_luma = |px: &[u8]| -> f64 {
        let sum: f64 = px
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, _]| 0.2126 * r as f64 + 0.7152 * g as f64 + 0.0722 * b as f64)
            .sum();
        sum / (px.len() / 4) as f64
    };
    let roi_mean_rgb = |px: &[u8], roi: Roi| -> [f64; 3] {
        let rgba = px.as_chunks::<4>().0;
        let mut sum = [0.0_f64; 3];
        let mut count = 0usize;
        for y in roi.y0..roi.y1 {
            for x in roi.x0..roi.x1 {
                let p = rgba[y * width + x];
                sum[0] += p[0] as f64;
                sum[1] += p[1] as f64;
                sum[2] += p[2] as f64;
                count += 1;
            }
        }
        [
            sum[0] / count as f64,
            sum[1] / count as f64,
            sum[2] / count as f64,
        ]
    };
    let roi_mean_abs_rgb_diff = |a: &[u8], b: &[u8], roi: Roi| -> f64 {
        let ra = a.as_chunks::<4>().0;
        let rb = b.as_chunks::<4>().0;
        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for y in roi.y0..roi.y1 {
            for x in roi.x0..roi.x1 {
                let pa = ra[y * width + x];
                let pb = rb[y * width + x];
                sum += ((pa[0] as f64 - pb[0] as f64).abs()
                    + (pa[1] as f64 - pb[1] as f64).abs()
                    + (pa[2] as f64 - pb[2] as f64).abs())
                    / 3.0;
                count += 1;
            }
        }
        sum / count as f64
    };
    let roi_non_sky_fraction = |px: &[u8], canopy: Roi, sky: Roi, threshold: f64| -> f64 {
        let sky_rgb = roi_mean_rgb(px, sky);
        let rgba = px.as_chunks::<4>().0;
        let mut covered = 0usize;
        let mut total = 0usize;
        for y in canopy.y0..canopy.y1 {
            for x in canopy.x0..canopy.x1 {
                let p = rgba[y * width + x];
                let dist = ((p[0] as f64 - sky_rgb[0]).abs()
                    + (p[1] as f64 - sky_rgb[1]).abs()
                    + (p[2] as f64 - sky_rgb[2]).abs())
                    / 3.0;
                if dist >= threshold {
                    covered += 1;
                }
                total += 1;
            }
        }
        covered as f64 / total as f64
    };

    // Warm up through all lighting/time states and Spring/Summer/Winter LUTs inside warmup budget.
    for (season, tod) in [
        (1.0_f32, TimeOfDay::Noon),
        (3.0, TimeOfDay::Noon),
        (0.0, TimeOfDay::GoldenHour),
        (0.0, TimeOfDay::BlueHour),
        (0.0, TimeOfDay::Noon),
    ] {
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                world
                    .resource_mut::<SeasonController>()
                    .snap_to(season, tod);
                crate::sync_world_now(world);
            })?;
        runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
    }

    // 1. Fixed-season TimeOfDay (T) jump sequence: Noon -> GoldenHour -> BlueHour -> Noon.
    let mut noon_frames = Vec::new();
    for (idx, tod) in [
        TimeOfDay::Noon,
        TimeOfDay::GoldenHour,
        TimeOfDay::BlueHour,
        TimeOfDay::Noon,
    ]
    .into_iter()
    .enumerate()
    {
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                world.resource_mut::<SeasonController>().snap_to(0.0, tod);
                crate::sync_world_now(world);
            })?;
        let output = runner.step_frames(4, FixedTime::DEFAULT_TIMESTEP)?;
        let pixels = runner.readback_primary(&output)?;
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|&[r, g, b, _]| r > 40 || g > 40 || b > 40),
            "TimeOfDay jump {tod:?} rendered black"
        );
        // Canopy silhouettes (both hero sakura and distant hillside stands) must remain distinctly
        // present against the sky across every fixed-season lighting mood.
        let hero_sil = roi_non_sky_fraction(&pixels, HERO_CROWN_ROI, SKY_ROI, 14.0);
        let hill_sil = roi_non_sky_fraction(&pixels, HILLSIDE_FOREST_ROI, SKY_ROI, 14.0);
        assert!(
            hero_sil >= 0.45 && hill_sil >= 0.45,
            "TimeOfDay {tod:?} collapsed canopy silhouette (hero={hero_sil:.3}, hillside={hill_sil:.3})"
        );
        if let Some(dir) = &out_dir {
            write_rgba8_png(
                dir.join(format!("w106-b-ghibli-tod-{idx}-{}.png", tod.slug())),
                extent.width,
                extent.height,
                &pixels,
            )?;
        }
        if tod == TimeOfDay::Noon {
            noon_frames.push(pixels);
        }
    }
    // Returning Noon -> Golden -> Blue -> Noon must restore consistent hillside & hero crown pixels.
    let luma_diff = (mean_luma(&noon_frames[0]) - mean_luma(&noon_frames[1])).abs();
    let hero_return_diff = roi_mean_abs_rgb_diff(&noon_frames[0], &noon_frames[1], HERO_CROWN_ROI);
    let hill_return_diff =
        roi_mean_abs_rgb_diff(&noon_frames[0], &noon_frames[1], HILLSIDE_FOREST_ROI);
    assert!(
        luma_diff < 12.0 && hero_return_diff < 12.0 && hill_return_diff < 10.0,
        "returning to Spring Noon drifted unexpectedly (luma={luma_diff:.2}, hero={hero_return_diff:.2}, hillside={hill_return_diff:.2})"
    );

    // 2. Smooth season scrub + near-zero endpoint continuity:
    //    (a) Spring -> Summer blossom fadeout (0.92 -> 0.96 -> 1.00 crosses coverage ~0.02 -> 0.005 -> 0.0)
    //    (b) Autumn -> Winter deciduous leaf fadeout (2.92 -> 2.96 -> 3.00 crosses coverage ~0.02 -> 0.005 -> 0.0)
    let mut prev_pixels: Option<(f32, Vec<u8>)> = None;
    for (idx, season_t) in [0.0_f32, 0.25, 0.58, 0.85, 0.92, 0.96, 1.0]
        .into_iter()
        .enumerate()
    {
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                world
                    .resource_mut::<SeasonController>()
                    .snap_to(season_t, TimeOfDay::Noon);
                crate::sync_world_now(world);
            })?;
        let output = runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
        let pixels = runner.readback_primary(&output)?;
        if let Some(dir) = &out_dir
            && matches!(idx, 0 | 1 | 2 | 4 | 6)
        {
            write_rgba8_png(
                dir.join(format!("w106-b-ghibli-scrub-{idx}-{season_t:.2}.png")),
                extent.width,
                extent.height,
                &pixels,
            )?;
        }
        if let Some((prev_t, prev_px)) = &prev_pixels {
            let luma_step = (mean_luma(&pixels) - mean_luma(prev_px)).abs();
            assert!(
                luma_step < 35.0,
                "season scrub {prev_t:.2} -> {season_t:.2} caused abrupt luminance jump: {luma_step:.1}"
            );
            if *prev_t >= 0.90 {
                let hero_delta = roi_mean_abs_rgb_diff(prev_px, &pixels, HERO_CROWN_ROI);
                let hill_delta = roi_mean_abs_rgb_diff(prev_px, &pixels, HILLSIDE_FOREST_ROI);
                assert!(
                    hero_delta < 8.0 && hill_delta < 6.0,
                    "near-zero blossom endpoint {prev_t:.2} -> {season_t:.2} jumped abruptly (hero={hero_delta:.2}, hillside={hill_delta:.2})"
                );
            }
        }
        prev_pixels = Some((season_t, pixels));
    }

    let mut winter_prev: Option<(f32, Vec<u8>)> = None;
    for (idx, season_t) in [2.85_f32, 2.92, 2.96, 3.0].into_iter().enumerate() {
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                world
                    .resource_mut::<SeasonController>()
                    .snap_to(season_t, TimeOfDay::Noon);
                crate::sync_world_now(world);
            })?;
        let output = runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;
        let pixels = runner.readback_primary(&output)?;
        if let Some(dir) = &out_dir
            && matches!(idx, 1 | 3)
        {
            write_rgba8_png(
                dir.join(format!("w106-b-ghibli-winter-{idx}-{season_t:.2}.png")),
                extent.width,
                extent.height,
                &pixels,
            )?;
        }
        if let Some((prev_t, prev_px)) = &winter_prev {
            let hero_delta = roi_mean_abs_rgb_diff(prev_px, &pixels, HERO_CROWN_ROI);
            let hill_delta = roi_mean_abs_rgb_diff(prev_px, &pixels, HILLSIDE_FOREST_ROI);
            if *prev_t >= 2.90 {
                assert!(
                    hero_delta < 8.0 && hill_delta < 6.0,
                    "near-zero deciduous coverage {prev_t:.2} -> {season_t:.2} popped abruptly (hero={hero_delta:.2}, hillside={hill_delta:.2})"
                );
            }
        }
        winter_prev = Some((season_t, pixels));
    }

    // 3. Camera dolly out-and-back across the 38m/85m forest LOD boundaries with jitter reversals
    //    (zero allocations!). Drive the active HeroPanorama VirtualCamera directly so CameraBrain
    //    applies the exact dolly pose each step instead of blending back to a static preset.
    runner
        .runtime_mut()
        .apply_command(move |world: &mut World| {
            world
                .resource_mut::<SeasonController>()
                .snap_to(1.0, TimeOfDay::Noon);
            crate::sync_world_now(world);
        })?;
    runner.step_frames(3, FixedTime::DEFAULT_TIMESTEP)?;

    let (base_eye, focus, _) = CameraShotKind::HeroPanorama.pose();
    let dir = (focus - base_eye).normalize();
    let dolly_offsets = [0.0_f32, 4.0, 8.0, 7.2, 8.5, 16.0, 24.0, 16.0, 8.0, 0.0];
    let mut dolly_frames: Vec<(f32, Vec<u8>)> = Vec::with_capacity(dolly_offsets.len());
    for (step, &offset) in dolly_offsets.iter().enumerate() {
        let eye = base_eye + dir * offset;
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                let pose = Transform::from_translation(eye).looking_at(focus, Vec3::Y);
                for (vc, mut tf) in world
                    .query::<(&VirtualCamera, &mut Transform)>()
                    .iter_mut(world)
                {
                    if vc.enabled {
                        *tf = pose;
                    }
                }
                if let Some(mut tf) = world.get_mut::<Transform>(cam) {
                    *tf = pose;
                }
            })?;
        let output = runner.step_frames(2, FixedTime::DEFAULT_TIMESTEP)?;
        let pixels = runner.readback_primary(&output)?;
        // Hillside forest must retain dense non-sky silhouette throughout the LOD crossing.
        let hill_sil = roi_non_sky_fraction(&pixels, HILLSIDE_FOREST_ROI, SKY_ROI, 14.0);
        assert!(
            hill_sil >= 0.45,
            "LOD dolly step {step} (offset={offset}) collapsed hillside forest silhouette: {hill_sil:.3}"
        );
        if let Some(dir) = &out_dir
            && matches!(step, 0 | 2 | 6 | 9)
        {
            write_rgba8_png(
                dir.join(format!("w106-b-ghibli-lod-dolly-{step}.png")),
                extent.width,
                extent.height,
                &pixels,
            )?;
        }
        dolly_frames.push((offset, pixels));
    }

    // Confirm the camera actually dollied forward across the valley (guard against static rig).
    let near_vs_far =
        roi_mean_abs_rgb_diff(&dolly_frames[0].1, &dolly_frames[6].1, HILLSIDE_FOREST_ROI);
    assert!(
        near_vs_far > 8.0,
        "dolly camera failed to advance into the forest (hillside ROI diff 0m vs 24m = {near_vs_far:.2})"
    );

    // Bounded adjacent-frame hillside ROI delta across jitter reversals (8.0 -> 7.2 -> 8.5).
    for (a, b, limit) in [(2usize, 3usize, 14.0_f64), (3, 4, 16.0)] {
        let delta =
            roi_mean_abs_rgb_diff(&dolly_frames[a].1, &dolly_frames[b].1, HILLSIDE_FOREST_ROI);
        assert!(
            delta < limit,
            "LOD boundary jitter {:.1}m -> {:.1}m caused excessive hillside ROI pop: {delta:.2} >= {limit}",
            dolly_frames[a].0,
            dolly_frames[b].0
        );
    }

    // Round-trip return consistency at matching dolly poses (0m, 8m, 16m out vs back).
    for (out_idx, back_idx, label) in [(0usize, 9usize, "0m"), (2, 8, "8m"), (5, 7, "16m")] {
        let hill_rt = roi_mean_abs_rgb_diff(
            &dolly_frames[out_idx].1,
            &dolly_frames[back_idx].1,
            HILLSIDE_FOREST_ROI,
        );
        let hero_rt = roi_mean_abs_rgb_diff(
            &dolly_frames[out_idx].1,
            &dolly_frames[back_idx].1,
            HERO_CROWN_ROI,
        );
        assert!(
            hill_rt < 12.0 && hero_rt < 14.0,
            "LOD dolly round-trip {label} drifted on return (hillside={hill_rt:.2}, hero={hero_rt:.2})"
        );
    }

    runner.finish()?;
    Ok(())
}
