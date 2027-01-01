use super::*;
use nara_render_3d::{DirectionalLight, NotShadowCaster, ShadowConfig3d};
use nara_render_core::ViewPipelineId;

fn pass(runner: &mut OffscreenRunner) -> &mut Gpu3dPass {
    runner
        .renderer_mut()
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
        .unwrap()
}

fn animated(enabled: bool, reflected: bool, samples: MsaaSamples) -> Pixels {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_color = true;
    fixture.camera(samples, ORTHO, Transform::IDENTITY);
    let world = fixture.world();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        shadow_distance: 16.,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 2.,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(-0.52),
            ..Default::default()
        },
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(8.)).unwrap()),
        Transform::from_xyz(0., 0., -6.),
        StandardMaterial::default(),
        NotShadowCaster,
    ));
    let mesh = MeshAsset::new(
        vec![
            Vec3::new(-0.65, -0.6, 0.),
            Vec3::new(0.7, -0.6, 0.),
            Vec3::new(0.7, 0.6, 0.),
            Vec3::new(-0.65, 0.6, 0.),
        ],
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tangents: Some(vec![Vec4::new(1., 0., 0., 1.); 4]),
            skin: Some(vec![
                VertexSkin {
                    joints: [1, 0, 0, 0],
                    weights: [1., 0., 0., 0.]
                };
                4
            ]),
            ..Default::default()
        },
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![
                Vec3::ZERO,
                Vec3::ZERO,
                Vec3::Y,
                Vec3::Y,
            ])),
            ..Default::default()
        }],
        vec![0.],
    )
    .unwrap();
    let pose = |x| {
        Mat4::from_scale_rotation_translation(
            Vec3::new(if reflected { -1. } else { 1. }, 1., 1.),
            Quat::IDENTITY,
            Vec3::X * x,
        )
    };
    let caster = world
        .spawn((
            Mesh3d::from_mesh(mesh),
            Transform::from_xyz(-0.4, 0., -4.),
            StandardMaterial::default().base_color(nara_core::Color::rgb(0.2, 0.6, 0.9)),
            SkinnedMesh::new(vec![Mat4::IDENTITY, pose(-0.25)]).unwrap(),
            MorphWeights3d { weights: vec![0.1] },
        ))
        .id();
    let mut harness = fixture.start();
    pass(&mut harness.runner).set_pre_skin_enabled(enabled);
    harness.frame();
    harness.readback().assert_all_zero();
    assert_eq!(pass(&mut harness.runner).pre_skin_history_draw_count(), 0);
    let animate = |world: &mut World, x, weight| {
        world
            .get_mut::<SkinnedMesh>(caster)
            .unwrap()
            .set_joint_matrices(vec![Mat4::IDENTITY, pose(x)])
            .unwrap();
        world.get_mut::<MorphWeights3d>(caster).unwrap().weights[0] = weight;
    };
    harness.change(|world| animate(world, -1., 0.9));
    harness.observations.borrow_mut().reject_frame = true;
    assert!(matches!(
        harness.runner.step(STEP),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
            "motion test rejected frame"
        )))
    ));
    harness.change(|world| animate(world, 0.25, 0.45));
    harness.frame();
    let gpu = pass(&mut harness.runner);
    assert_eq!(gpu.pre_skin_dispatches_last_frame(), usize::from(enabled));
    assert_eq!(gpu.pre_skinned_draw_count(), usize::from(enabled));
    assert_eq!(gpu.pre_skin_history_draw_count() > 0, enabled);
    let pixels = harness.readback();
    assert!(
        pixels
            .velocity
            .iter()
            .filter(|v| v.x > 0.08 && v.y.abs() > 0.01)
            .count()
            > 100
    );
    harness.change(|world| {
        world.entity_mut(caster).insert(NotShadowCaster);
    });
    harness.frame();
    let unshadowed = harness.readback();
    let color = pixels.color.as_ref().unwrap();
    let shadow_pixels = color
        .iter()
        .zip(unshadowed.color.unwrap())
        .filter(|(a, b)| b[0] - a[0] > 0.03)
        .count();
    assert!(shadow_pixels > 50, "shadow pixels {shadow_pixels}");
    if let Some(dir) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let name = format!("skin-{enabled}-reflected-{reflected}");
        pixels.capture(&name, samples);
        let rgba: Vec<_> = color
            .iter()
            .flat_map(|p| p.map(|v| (v.clamp(0., 1.) * 255.).round() as u8))
            .collect();
        write_rgba8_png(
            std::path::PathBuf::from(dir).join(format!("{name}-color-{samples:?}.png")),
            EXTENT.width,
            EXTENT.height,
            &rgba,
        )
        .unwrap();
    }
    pixels
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pre_skin_shadow_depth_color_and_motion_match_vertex_replay_after_abort() {
    for (reflected, samples) in [(false, MsaaSamples::Off), (true, MsaaSamples::X4)] {
        let reference = animated(false, reflected, samples);
        let baked = animated(true, reflected, samples);
        assert_eq!(reference.depth, baked.depth);
        for (a, b) in reference
            .color
            .unwrap()
            .iter()
            .flatten()
            .zip(baked.color.unwrap().iter().flatten())
        {
            assert_half(*b, *a);
        }
        for (a, b) in reference.velocity.iter().zip(baked.velocity) {
            assert_half(b.x, a.x);
            assert_half(b.y, a.y);
        }
    }
}

#[test]
#[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
fn automatic_rt_scene_replaces_standalone_blas_when_raster_residency_changes() {
    use nara_render_3d::{GpuDrivenConfig, GpuDrivenMode, Render3dPlugins, SsrSettings};
    use nara_render_core::gpu::{
        GpuContext, GpuDeviceRequirements, mesh_asset::MeshKey, ray_tracing::ActiveRtScene,
    };
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements::default().with_experimental_ray_query(true),
    )
    .unwrap();
    if !gpu.supports_inline_ray_query() {
        eprintln!("Skipping RT on {:?}", gpu.adapter().get_info());
        return;
    }
    eprintln!("Automatic RT on {:?}", gpu.adapter().get_info());
    let mut app = App::new();
    app.add_plugins(Render3dPlugins).unwrap();
    app.add_plugins(nara_post_process_3d::PostProcess3dPlugin)
        .unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, Default::default()).unwrap();
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut().unwrap();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    world.spawn((
        Camera {
            target,
            projection: ORTHO,
            ..Camera::pbr_3d()
        },
        Transform::IDENTITY,
        SsrSettings::default(),
    ));
    let mesh = geometry::cuboid(Vec3::ONE).unwrap();
    spawn_mesh(world, mesh.clone(), Vec3::NEG_Z * 4.);
    let mut runner = builder.start().unwrap();
    runner.step(STEP).unwrap();
    runner.step(STEP).unwrap();
    let stats = Gpu3dPass::automatic_rt_scene_stats(runner.runtime().world()).unwrap();
    assert_eq!(
        (stats.pooled_blas_count, stats.standalone_blas_count),
        (0, 1)
    );
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
            })
        })
        .unwrap();
    runner.step(STEP).unwrap();
    let handle = pass(&mut runner).rt_mesh_pool().rt_handle();
    let key = MeshKey(mesh);
    let expected = {
        let (page, lease) = handle.lookup(&key).expect("raster uploaded the cube");
        let geometry = lease.geometry();
        assert_eq!(geometry.index_count, 36);
        [page as u32, geometry.base_vertex, geometry.first_index, 12]
    };
    runner.step(STEP).unwrap();
    let world = runner.runtime().world();
    let scene = world.resource::<ActiveRtScene>().0.clone();
    let stats = Gpu3dPass::automatic_rt_scene_stats(world).unwrap();
    assert_eq!(
        (stats.pooled_blas_count, stats.standalone_blas_count),
        (1, 0)
    );
    assert_eq!(stats.first_geometry, expected);
    runner.step(STEP).unwrap();
    assert!(Arc::ptr_eq(
        &scene,
        &runner.runtime().world().resource::<ActiveRtScene>().0
    ));
    drop(runner);
    assert!(!handle.is_alive());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_morph_hosts_dispatch_once_across_two_views_and_recover_after_fallback() {
    let mut fixture = Fixture::new();
    let width = EXTENT.width / 2;
    for x in [0, width] {
        let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
        fixture.world().get_mut::<Camera>(camera).unwrap().viewport =
            ViewportRect::new(x, 0, width, EXTENT.height);
    }
    let mesh = Arc::new(
        MeshAsset::new(
            vec![
                Vec3::new(-0.3, -0.6, 0.),
                Vec3::new(0.3, -0.6, 0.),
                Vec3::new(0., 0.6, 0.),
            ],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap()
        .with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(MorphDelta3d::Dense(vec![Vec3::X; 3])),
                ..Default::default()
            }],
            vec![0.],
        )
        .unwrap(),
    );
    let hosts = [-0.6, 0.6].map(|x| {
        let host = spawn_mesh(fixture.world(), mesh.clone(), Vec3::new(x, 0., -4.));
        fixture
            .world()
            .entity_mut(host)
            .insert(MorphWeights3d { weights: vec![0.1] });
        host
    });
    let mut harness = fixture.start();
    harness.frame();
    for (enabled, history, delta) in [
        (true, true, 0.15),
        (false, false, -0.15),
        (true, false, 0.15),
        (true, true, -0.15),
    ] {
        pass(&mut harness.runner).set_pre_skin_enabled(enabled);
        harness.change(|world| {
            for (host, dx) in hosts.into_iter().zip([delta, -delta]) {
                world.get_mut::<MorphWeights3d>(host).unwrap().weights[0] += dx;
            }
        });
        harness.frame();
        let gpu = pass(&mut harness.runner);
        assert_eq!(
            gpu.pre_skin_dispatches_last_frame(),
            2 * usize::from(enabled)
        );
        assert_eq!(gpu.pre_skin_history_draw_count(), 4 * usize::from(history));
        let pixels = harness.readback();
        for x in [0, width] {
            let velocities = (x..x + width)
                .map(|i| pixels.at(i, EXTENT.height / 2).0.x)
                .collect::<Vec<_>>();
            for sign in [1., -1.] {
                assert!(
                    velocities.iter().any(|&v| sign * v > 0.04),
                    "{velocities:?}"
                );
            }
        }
    }
}
