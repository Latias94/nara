use super::*;
use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor};
use nara_render_3d::{GtaoSettings, SsilSettings, TaaSettings};

// One binary16 spacing at the expected magnitude, including the subnormal interval.
#[track_caller]
pub(super) fn assert_half(actual: f32, expected: f32) {
    let exponent = ((expected.abs().to_bits() >> 23) as i32 - 127).max(-14);
    let ulp = 2.0_f32.powi(exponent - 10);
    assert!(
        (actual - expected).abs() <= ulp,
        "{actual} vs {expected} (ULP {ulp})"
    );
}

#[test]
#[ignore = "requires native Vulkan"]
fn opaque_mrt_preserves_mesh_and_late_layer_pixels_with_temporal_lighting() {
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform3d::IDENTITY);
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
    world.entity_mut(objects[3]).insert(Material3d::from_wgsl_with_options(r"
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
        },
        Transform3d::from_translation(Vec3::new(-2.0, 0.0, -4.0)),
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
                .get_mut::<Transform3d>(objects[i])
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
