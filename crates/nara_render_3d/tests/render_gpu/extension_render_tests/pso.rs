use super::*;
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_pbr_shader::{PsoManifest, compile_material_3d};
use nara_render_3d::{Material3dOptions, MaterialLayoutTier, Shader3dAsset, ShaderMaterial3d};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_manifest_candidate_failure_keeps_last_good_shader_and_uniforms() {
    use nara_render_core::gpu::GpuDeviceRequirements;

    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_sampled_textures_per_shader_stage: 14,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        gpu.device().limits().max_sampled_textures_per_shader_stage,
        14
    );
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut startup = Gpu3dPass::default();
    startup.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
    let mut renderer = renderer(&gpu, startup);
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::splat(0.6),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Mask { cutoff: 0.5 }),
    );
    propagate_scene(&mut world);
    let valid = |color: [f32; 4]| {
        let mut material = ShaderMaterial3d::from_wgsl_with_options(
            "struct MaterialParameters { color: vec4f };\n\
             @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;\n\
             fn lighting_custom(input: LightingCustomInput) -> vec3f { return material_parameters.color.xyz; }",
            Material3dOptions { tier: MaterialLayoutTier::UnlitCustom, ..Default::default() },
        ).unwrap();
        material
            .set_uniform_bytes(bytemuck::bytes_of(&color))
            .unwrap();
        material
    };
    let bad = ShaderMaterial3d::from_wgsl(
        "@group(3) @binding(4) var extra_image: texture_2d<f32>;\n\
         fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {\n\
             return VertexDisplacement(vec3f(1.0, 0.0, 0.0), input.world_normal, input.world_tangent);\n\
         }\n\
         fn lighting_custom(input: LightingCustomInput) -> vec3f {
             return textureLoad(extra_image, vec2i(0), 0).xyz * textureLoad(cloud_shadow_map, vec2i(0), 0).r;
         }",
    ).unwrap();
    // The depth layout fits the limit. The hook forces the cloudy color layout, which exceeds it.
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    for (material, expected, rejected, samples) in [
        (bad.clone(), Vec3::ONE, true, MsaaSamples::Off),
        (
            valid([1.0, 0.0, 0.0, 1.0]),
            Vec3::X,
            false,
            MsaaSamples::Off,
        ),
        (bad, Vec3::X, true, MsaaSamples::X4),
        (valid([0.0, 1.0, 0.0, 1.0]), Vec3::Y, false, MsaaSamples::X4),
    ] {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        world.entity_mut(entity).insert(material);
        let input = RenderInput::capture(&world, packet.clone());
        for _ in 0..2 {
            let (output, _) = renderer.render_to_image(&world, &input).unwrap();
            let pixels = readback.read(&gpu, &output);
            assert_srgb(raster_pixel(&pixels, image.extent(), 16, 16), expected, 3);
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap();
            if rejected && samples == MsaaSamples::Off {
                let report = pass.startup_prewarm_report().unwrap();
                assert!(
                    report.unsupported > 0 && report.resident > 0 && report.failed == 0,
                    "{report:?}"
                );
                let stats = pass.frame_pso_stats();
                assert_eq!(stats.stock_draw_misses, 0);
                assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
            }
            let error = pass.material_pipeline_error(entity);
            assert_eq!(error.is_some(), rejected, "{error:?}");
            if rejected {
                assert!(
                    matches!(error, Some(WgpuRenderError::Device(message)) if message.contains("14")),
                    "{error:?}"
                );
            }
            renderer.check_errors().unwrap();
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn new_live_material_entities_wait_for_reloaded_pass_variants() {
    use std::time::{Duration, Instant};

    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let handle = allocate_anonymous_handle().unwrap();
    let shader = |color| {
        Shader3dAsset::from_compiled(
            compile_material_3d(
                &format!(
                    "fn lighting_custom(input: LightingCustomInput) -> vec3f {{ return {color}; }}"
                ),
                None,
                Material3dOptions {
                    tier: MaterialLayoutTier::UnlitCustom,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    };
    let mut assets = Assets::default();
    for color in ["vec3f(1.0, 0.0, 0.0)", "vec3f(0.0, 0.0, 1.0)"] {
        assets.insert(handle, shader(color));
    }
    let after = ShaderMaterial3d::from_live_asset(handle, &assets).unwrap();
    world.insert_resource(assets);
    for (translation, scale) in [(-0.5, 1.0), (0.5, -1.0)] {
        let entity = spawn_quad(
            &mut world,
            Vec2::splat(0.3),
            Vec3::new(translation, 0.0, -3.0),
            unlit(Color::WHITE, AlphaMode::Opaque),
        );
        world.entity_mut(entity).insert(after.clone());
        world.get_mut::<Transform>(entity).unwrap().scale.x = scale;
    }
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let draw = |renderer: &mut Renderer| {
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let pixels = readback.read(&gpu, &output);
        renderer.check_errors().unwrap();
        [8, 24].map(|x| raster_pixel(&pixels, image.extent(), x, 16))
    };
    let wait_for_redraw = crate::common::redraw_waiter(&mut renderer);
    let fallback = draw(&mut renderer);
    for pixel in fallback {
        assert_srgb(pixel, Vec3::ONE, 2);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pixels = draw(&mut renderer);
        if pixels.iter().all(|pixel| pixel[2] > 250 && pixel[0] < 3) {
            for pixel in pixels {
                assert_srgb(pixel, Vec3::Z, 2);
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "reloaded pass variants did not promote"
        );
        wait_for_redraw(deadline);
    }
}
