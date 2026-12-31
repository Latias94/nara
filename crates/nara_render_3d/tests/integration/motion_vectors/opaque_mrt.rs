use super::*;
use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor};
use nara_render_3d::{GtaoSettings, SsilSettings, TaaSettings};

#[test]
#[ignore = "requires native Vulkan"]
fn opaque_mrt_preserves_mesh_and_late_layer_pixels_with_temporal_lighting() {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let world = fixture.world();
    world.entity_mut(camera).insert((
        TaaSettings::default(),
        SsilSettings::default(),
        GtaoSettings {
            enabled: true,
            ..Default::default()
        },
    ));
    let quad = geometry::quad(Vec2::splat(0.75)).unwrap();
    let centers = [-2.0, -1.0, 0.0, 1.0, 2.0];
    let objects = centers.map(|x| spawn_mesh(world, quad.clone(), Vec3::new(x, 0.0, -4.0)));
    world
        .entity_mut(objects[1])
        .insert(StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.5 }));
    let deformed = MeshAsset::from_streams(
        quad.positions().to_vec(),
        quad.indices().clone(),
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                4
            ]),
            ..quad.attributes().clone()
        },
        quad.topology(),
        Vec::new(),
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![Vec3::X; 4])),
            ..Default::default()
        }],
        vec![0.0],
    )
    .unwrap();
    world.entity_mut(objects[2]).insert((
        Mesh3d::from_mesh(Arc::new(deformed)),
        SkinnedMesh::new(vec![Mat4::IDENTITY]).unwrap(),
        MorphWeights3d { weights: vec![0.0] },
    ));
    world.entity_mut(objects[3]).insert(ShaderMaterial3d::from_wgsl_with_options(r"
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0).rgb;
        }
        fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
            return SurfaceOverrideOutput(input.base_color, vec3f(0.6,0.0,0.8), input.metallic,
                input.roughness, input.ao, input.emissive, input.alpha_cutoff);
        }", Material3dOptions { uses_scene_color: true, ..Default::default() }).unwrap());
    world
        .entity_mut(objects[4])
        .insert(StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                transmission_factor: 0.8,
                thickness_factor: 0.1,
                ..Default::default()
            })
            .unwrap(),
        )));
    world.spawn((
        nara_vfx_3d::Decal3d {
            half_extents: Vec3::splat(0.2),
            color: nara_core::Color::WHITE,
            coverage: nara_vfx_3d::DecalCoverage3d::Box { feather: 0.0 },
            order: 0,
            ..Default::default()
        },
        Transform::from_translation(Vec3::new(-2.0, 0.0, -4.0)),
    ));
    let mut harness = fixture.start();
    harness.frame();
    harness.readback().assert_all_zero();
    for _ in 0..3 {
        harness.frame();
    }
    let shifts = [0.0, 0.125, 0.25, -0.125, -0.25];
    harness.change(|world| {
        for i in [1, 3, 4] {
            world
                .get_mut::<Transform>(objects[i])
                .unwrap()
                .translation
                .x += shifts[i];
        }
        world
            .get_mut::<SkinnedMesh>(objects[2])
            .unwrap()
            .set_joint_matrices(vec![Mat4::from_translation(Vec3::X * 0.125)])
            .unwrap();
        world.get_mut::<MorphWeights3d>(objects[2]).unwrap().weights[0] = 0.125;
    });
    let frame = harness.frame();
    let passes = frame.report.pass_ids(harness.target());
    for name in [
        "3d.decals",
        "3d.gtao",
        "3d.opaque_history",
        "3d.scene_color_opaque",
        "3d.scene_color_mips",
    ] {
        assert!(passes.contains(&PassId(name)), "{name}: {passes:?}");
    }
    assert!(!passes.contains(&PassId("3d.shading_normals")));
    let pass = harness
        .runner
        .renderer_mut()
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    assert!(
        pass.material_pipeline_error(objects[3]).is_none(),
        "{:?}",
        pass.material_pipeline_error(objects[3])
    );
    let pixels = harness.readback();
    pixels.capture("opaque-mrt-layers", MsaaSamples::Off);
    let normals = pixels.normal.as_ref().unwrap();
    for (i, x) in centers.into_iter().enumerate() {
        let center = (64.0 + (x + shifts[i]) * 24.0) as usize;
        for y in 44..52 {
            for x in center - 4..center + 4 {
                let index = y * EXTENT.width as usize + x;
                assert!(pixels.depth[index] > 0.0, "missing layer {i} at {x}, {y}");
                let normal = if i == 3 {
                    [0.6, 0.0, 0.8, 1.0]
                } else {
                    [0.0, 0.0, 1.0, 1.0]
                };
                for (actual, expected) in normals[index].into_iter().zip(normal) {
                    assert_half(actual, expected);
                }
                assert_half(pixels.velocity[index].x, shifts[i] * 24.0 / 128.0);
                assert_half(pixels.velocity[index].y, 0.0);
            }
        }
    }
    harness.runner.renderer_mut().check_errors().unwrap();
}

fn check_late_detail(stage: PostProcessStage) {
    let mut fixture = Fixture::with_probe(OffscreenRunnerConfig::default(), stage);
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, PERSPECTIVE, Transform::IDENTITY);
    let world = fixture.world();
    if stage == PostProcessStage::BeforeTransparent {
        world
            .entity_mut(camera)
            .insert(nara_render_3d::SsrSettings::default());
    }
    let quad = geometry::quad(Vec2::splat(4.0)).unwrap();
    let mesh = MeshAsset::from_streams(
        quad.positions().to_vec(),
        quad.indices().clone(),
        MeshAttributes {
            normals: Some(vec![Vec3::new(0.6, 0.0, 0.8); 4]),
            ..quad.attributes().clone()
        },
        quad.topology(),
        Vec::new(),
    )
    .unwrap();
    let entity = spawn_mesh(world, Arc::new(mesh), Vec3::NEG_Z * 4.0);
    world
        .non_send_mut::<RenderPassRegistry>()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .register_feature(DepthSurface {
            detail: true,
            ..Default::default()
        });
    let mut harness = fixture.start();
    harness.frame();
    harness.change(|world| world.get_mut::<Transform>(entity).unwrap().translation.x += 0.25);
    let frame = harness.frame();
    let passes = frame.report.pass_ids(harness.target());
    let at = |name| {
        passes
            .iter()
            .position(|p| *p == PassId(name))
            .unwrap_or_else(|| panic!("{name} missing: {passes:?}"))
    };
    assert!(at("3d.feature_depth_surfaces") < at("test.motion_readback"));
    let pixels = harness.readback();
    let normals = pixels.normal.as_ref().unwrap();
    for y in 36..60 {
        for x in [63, 64, 65] {
            let (velocity, depth) = pixels.at(x, y);
            let normal = normals[(y * EXTENT.width + x) as usize];
            if x == 64 {
                assert_eq!(depth, 0.125);
                assert_eq!(normal, [0.0, 0.0, 1.0, 1.0]);
                assert_half(velocity.x, 0.0);
                assert_half(velocity.y, 0.0);
            } else {
                assert!(depth > 0.0 && depth < 0.125);
                assert_half(normal[0], 0.6);
                assert_half(normal[2], 0.8);
                assert!(velocity.x > 0.03);
            }
        }
    }
    pixels.capture("mrt-feature-strip", MsaaSamples::Off);
    harness.runner.renderer_mut().check_errors().unwrap();
}

#[test]
#[ignore = "requires native Vulkan"]
fn mrt_prepass_feature_adds_one_pixel_detail_over_moving_mesh() {
    check_late_detail(PostProcessStage::AfterToneMapping);
}

#[test]
#[ignore = "requires native Vulkan"]
fn mrt_before_transparent_reads_merged_feature_detail() {
    check_late_detail(PostProcessStage::BeforeTransparent);
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::with_probe(
            OffscreenRunnerConfig::default(),
            PostProcessStage::BeforeTransparent,
        );
        fixture.observations.borrow_mut().capture_normals = true;
        fixture.camera(samples, ORTHO, Transform::IDENTITY);
        let world = fixture.world();
        let mesh = geometry::quad(Vec2::splat(2.0)).unwrap();
        let opaque = spawn_mesh(world, mesh.clone(), Vec3::NEG_Z * 4.0);
        let transparent = spawn_mesh(world, mesh, Vec3::NEG_Z * 5.0);
        world.entity_mut(transparent).insert(
            StandardMaterial::default()
                .alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Premultiplied)),
        );
        let mut harness = fixture.start();
        harness.frame();
        harness.change(|world| world.get_mut::<Transform>(opaque).unwrap().translation.x += 0.25);
        let frame = harness.frame();
        let passes = frame.report.pass_ids(harness.target());
        let at = |name| {
            passes
                .iter()
                .position(|p| *p == PassId(name))
                .unwrap_or_else(|| panic!("{name} missing: {passes:?}"))
        };
        assert!(at("test.motion_readback") < at("3d.transparent"));
        if samples == MsaaSamples::X4 {
            assert!(at("3d.shading_normals_resolve") < at("test.motion_readback"));
        }
        let pixels = harness.readback();
        let (velocity, depth) = pixels.at(64, 48);
        assert!(depth > 0.0);
        assert_half(velocity.x, 6.0 / 128.0);
        assert_half(
            pixels.normal.as_ref().unwrap()[(48 * EXTENT.width + 64) as usize][2],
            1.0,
        );
        harness.runner.renderer_mut().check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn mrt_motion_hook_observes_absent_optional_input() {
    use nara_render_3d::{
        FeatureDescriptor, FeatureHook, FeatureTextureRead, RenderFeature3dStage, ViewBlackboard,
    };
    use nara_render_core::gpu::GraphResourceKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const KEY: GraphResourceKey = GraphResourceKey::new("test", "optional_motion");
    struct Reader(Arc<AtomicUsize>);
    impl RenderFeature3d for Reader {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                shared_reads: &[FeatureTextureRead {
                    key: KEY,
                    hook: FeatureHook::Motion,
                    optional: true,
                }],
                ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }
        fn prepare_pass_inputs(
            &mut self,
            hook: FeatureHook,
            _: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            assert_eq!(hook, FeatureHook::Motion);
            assert!(board.optional_read(KEY)?.is_none());
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    let mut fixture = Fixture::new();
    fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    spawn_mesh(
        fixture.world(),
        geometry::quad(Vec2::ONE).unwrap(),
        Vec3::NEG_Z * 4.0,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    fixture
        .world()
        .non_send_mut::<RenderPassRegistry>()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .register_feature(Reader(calls.clone()));
    let mut harness = fixture.start();
    for expected in 1..=2 {
        harness.frame();
        assert_eq!(calls.load(Ordering::Relaxed), expected);
    }
}
