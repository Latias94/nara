use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nara-{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

use nara_asset::{AssetProductRef, model::MeshTopology};
use nara_render_core::{
    gpu::PersistentPipelineCache,
    material::{PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask, compile_material_3d},
};

use crate::{
    Material3d, Material3dOptions, Material3dShaderAsset, MaterialLayoutTier, PsoPrewarmTarget,
};

use super::*;

fn stock() -> PsoManifestEntry {
    PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH
            | PsoPassMask::DEPTH
            | PsoPassMask::SHADOW
            | PsoPassMask::OUTLINE
            | PsoPassMask::WIREFRAME,
    }
}

fn targets() -> PsoPrewarmTarget {
    PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: SAMPLE_MODES.to_vec(),
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_manifest_prewarms_stock_and_cooked_materials_for_real_draws() {
    let gpu = request_gpu();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let options = Material3dOptions {
        tier: MaterialLayoutTier::LeanPbr,
        uses_scene_color: true,
        ..Default::default()
    };
    let source = "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 0.75, 0.25); }";
    let encoded =
        Material3dShaderAsset::from_compiled(compile_material_3d(source, None, options).unwrap())
            .encode_cooked()
            .unwrap();
    let shader = Material3dShaderAsset::from_cooked(&encoded).unwrap();
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    let custom = PsoManifestEntry {
        tier: options.tier,
        uses_scene_color: true,
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
        ..stock()
    };
    let manifest = PsoManifest::new([stock(), custom]).unwrap();
    let target = targets();
    let mut pass = Gpu3dPass::default();
    let first = pass
        .prewarm_pso_manifest(gpu.device(), &manifest, &target, |id| {
            (id == reference).then_some(&shader)
        })
        .unwrap();
    assert_eq!(first.compiled, 15);
    assert_eq!((first.cache_hits, first.skipped, first.failed), (0, 0, 0));
    let second = pass
        .prewarm_pso_manifest(gpu.device(), &manifest, &target, |_| Some(&shader))
        .unwrap();
    assert_eq!(
        (
            second.compiled,
            second.cache_hits,
            second.skipped,
            second.failed
        ),
        (0, first.compiled, 0, 0)
    );
    let unavailable = pass
        .prewarm_pso_manifest(gpu.device(), &manifest, &target, |_| None)
        .unwrap();
    assert_eq!(
        (
            unavailable.compiled,
            unavailable.cache_hits,
            unavailable.skipped,
            unavailable.failed
        ),
        (0, first.compiled - 2, 2, 0)
    );

    let mut renderer = renderer(&gpu, pass);
    let mut world = World::new();
    let camera = world.spawn(Camera3d::default()).id();
    spawn_quad(
        &mut world,
        Vec2::splat(0.9),
        Vec3::NEG_Z * 5.0,
        unlit(Color::rgb(1.0, 0.0, 0.0), MaterialAlphaMode::Opaque),
    );
    let foreground = spawn_quad(
        &mut world,
        Vec2::splat(0.5),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
    );
    world
        .entity_mut(foreground)
        .insert(Material3d::from_cooked(&shader));
    propagate_scene(&mut world);
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let pixels = readback.read(&gpu, &output);
        assert_srgb(
            raster_pixel(&pixels, image.extent(), 16, 16),
            Vec3::new(0.0, 0.75, 0.25),
            3,
        );
        assert_srgb(raster_pixel(&pixels, image.extent(), 4, 16), Vec3::X, 3);
        super::super::readback::capture_pixels("pso-prewarmed", samples, image.extent(), &pixels);
        renderer.check_errors().unwrap();
    }
    let after_draws = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
        .unwrap()
        .prewarm_pso_manifest(gpu.device(), &manifest, &target, |_| Some(&shader))
        .unwrap();
    assert_eq!(
        (after_draws.compiled, after_draws.cache_hits),
        (0, first.compiled)
    );
    println!("{first:?} then {second:?}");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pipeline_cache_round_trips_on_a_second_vulkan_device_and_recovers_from_corruption() {
    let gpu = request_gpu();
    if gpu.adapter().get_info().backend != wgpu::Backend::Vulkan {
        return;
    }
    assert!(
        gpu.device()
            .features()
            .contains(wgpu::Features::PIPELINE_CACHE)
    );
    let temp = TestTempDir::new("pso-cache");
    let path = temp.path().join("cache.nplc");
    let manifest = PsoManifest::new([stock()]).unwrap();
    let fingerprint = Gpu3dPass::pso_shader_fingerprint(&manifest);
    let load = |gpu: &GpuContext| {
        // SAFETY: The device and adapter belong to this context. This private scratch directory
        // is used exclusively by the test and the persistent cache writer.
        unsafe {
            PersistentPipelineCache::load_or_create(gpu.device(), gpu.adapter(), &path, fingerprint)
        }
    };
    let compile = |gpu: &GpuContext, cache: PersistentPipelineCache| {
        assert!(cache.pipeline_cache_for(gpu.device()).is_some());
        let mut pass = Gpu3dPass::default();
        pass.set_pipeline_cache(Some(cache));
        let report = pass
            .prewarm_pso_manifest(gpu.device(), &manifest, &targets(), |_| None)
            .unwrap();
        assert_eq!(report.compiled, 13);
        assert_eq!((report.skipped, report.failed), (0, 0));
        Renderer::new(gpu.clone()).check_errors().unwrap();
    };
    let cache = load(&gpu);
    compile(&gpu, cache.clone());
    cache.flush_to_path(&path).unwrap();
    let mut persisted = fs::read(&path).unwrap();
    assert_eq!(&persisted[..8], b"NPLC\x01\0\0\0");
    assert!(persisted.len() > 80);

    let next = request_gpu();
    assert_ne!(next.epoch(), gpu.epoch());
    assert!(cache.pipeline_cache_for(next.device()).is_none());
    compile(&next, load(&next));
    *persisted.last_mut().unwrap() ^= 1;
    fs::write(&path, &persisted).unwrap();
    let recovered = load(&next);
    compile(&next, recovered.clone());
    recovered.flush_to_path(&path).unwrap();
    let restored = fs::read(&path).unwrap();
    assert_eq!(&restored[..8], b"NPLC\x01\0\0\0");
    assert_ne!(restored, persisted);
    Renderer::new(next).check_errors().unwrap();
}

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
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let camera = world.spawn(Camera3d::default()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::splat(0.6),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, MaterialAlphaMode::Mask { cutoff: 0.5 }),
    );
    propagate_scene(&mut world);
    let valid = |color: [f32; 4]| {
        let mut material = Material3d::from_wgsl_with_options(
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
    let bad = Material3d::from_wgsl(
        "@group(3) @binding(4) var extra_image: texture_2d<f32>;\n\
         fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplaceOutput {\n\
             return VertexDisplaceOutput(input.world_position + vec3f(1.0, 0.0, 0.0), input.world_normal, input.world_tangent);\n\
         }\n\
         fn lighting_custom(input: LightingCustomInput) -> vec3f { return textureLoad(extra_image, vec2i(0), 0).xyz; }",
    ).unwrap();
    // Group 3 fits the depth layout. The color layout exceeds the device's texture limit.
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
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        world.entity_mut(entity).insert(material);
        let input = RenderInput::capture(&world, packet.clone());
        for _ in 0..2 {
            let (output, _) = renderer.render_to_image(&world, &input).unwrap();
            let pixels = readback.read(&gpu, &output);
            assert_srgb(raster_pixel(&pixels, image.extent(), 16, 16), expected, 3);
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
                .unwrap();
            let error = pass.material_pipeline_error(entity);
            assert_eq!(error.is_some(), rejected, "{error:?}");
            if rejected {
                assert!(
                    matches!(error, Some(WgpuRenderError::Validation(message)) if message.contains("14")),
                    "{error:?}"
                );
            }
            renderer.check_errors().unwrap();
        }
    }
}
