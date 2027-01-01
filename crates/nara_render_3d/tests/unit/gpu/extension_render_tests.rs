#![allow(dead_code, unused_imports)]

use crate::{Material3dOptions, MaterialLayoutTier, Shader3dAsset};
use nara_asset::{AssetProductRef, model::MeshTopology};
use nara_pbr_shader::{PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::readback as common;
include!("../../common/extensions.rs");
include!("../../common/pso.rs");

pub(super) fn lean_mesh_layouts(pass: &Gpu3dPass) -> usize {
    let pipelines = &pass.gpu.as_ref().unwrap().pipelines;
    1 + usize::from(pipelines.material_lean_bindless_layout.is_some())
}

fn request_gpu() -> GpuContext {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    println!(
        "3D extension readback on {:?} ({})",
        adapter.backend, adapter.name
    );
    gpu
}

#[path = "extension_render_tests/gpu_native.rs"]
mod gpu_native;
#[path = "oit_tests.rs"]
mod oit_tests;

#[cfg(feature = "shader-reflect")]
fn custom_inventory() -> (PsoManifest, Shader3dAsset) {
    let shader = Shader3dAsset::from_compiled(
        nara_pbr_shader::compile_material_3d(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
            None,
            Material3dOptions::default(),
        )
        .unwrap(),
    );
    let reference =
        AssetProductRef::primary("77777777-0000-4000-a000-000000000001".parse().unwrap());
    let manifest = PsoManifest::new([PsoManifestEntry {
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        passes: PsoPassMask::MESH,
        ..stock()
    }])
    .unwrap();
    (manifest, shader)
}

#[test]
#[cfg(feature = "shader-reflect")]
fn set_pso_manifest_with_shaders_resolves_matching_digest_only() {
    let (manifest, shader) = custom_inventory();
    let custom_ref = manifest.entries()[0].custom_shader.unwrap();
    let unknown_ref = nara_asset::AssetProductRef::named(
        "ca6d2c60-9337-4da3-9fec-e65bb7c43824".parse().unwrap(),
        "other",
    )
    .unwrap();
    let mut mismatched = manifest.entries()[0];
    mismatched.shader_digest = Some([0xAB; 32]);
    let mismatched_manifest = PsoManifest::new([mismatched]).unwrap();

    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(
        manifest,
        [(custom_ref, shader.clone()), (unknown_ref, shader.clone())],
    );
    assert_eq!(
        pass.startup_prewarm.as_ref().unwrap().shader_counts(),
        (1, 0)
    );

    pass.set_pso_manifest_with_shaders(mismatched_manifest, [(custom_ref, shader)]);
    assert_eq!(
        pass.startup_prewarm.as_ref().unwrap().shader_counts(),
        (0, 0)
    );
}

#[cfg(feature = "shader-reflect")]
pub(super) fn renderer_with_promoted_material(gpu: &GpuContext) -> Renderer {
    let mut world = scene_world();
    let image = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let camera = world.spawn(Camera::pbr_3d()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    let material = crate::ShaderMaterial3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(1.0, 0.0, 0.0); }",
        crate::Material3dOptions {
            tier: crate::MaterialLayoutTier::UnlitCustom,
            ..Default::default()
        },
    )
    .unwrap();
    world.entity_mut(entity).insert(material);
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut renderer = renderer(gpu, Gpu3dPass::default());
    renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    renderer.check_errors().unwrap();
    renderer
}

#[test]
fn target_only_planning_extracts_material_edits_at_the_same_world_tick() {
    use nara_render_core::gpu::RenderViewPass;

    use nara_pbr_shader::PsoAlphaMode;

    let mut world = scene_world();
    let image = image_target(32, 32);
    let camera = world.spawn(Camera::pbr_3d()).id();
    let entity = spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Opaque),
    );
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut pass = Gpu3dPass::default();

    pass.begin_frame(&world, &[&packet]);
    pass.extract(&world, &packet, &|_, _| false);
    let alpha = |pass: &Gpu3dPass| {
        let instances = &pass.scene.instances;
        instances.materials.get(instances.draws[0].material).alpha
    };
    assert!(alpha(&pass) == PsoAlphaMode::Opaque);

    let tick = world.read_change_tick();
    world
        .entity_mut(entity)
        .insert(unlit(Color::WHITE, AlphaMode::Mask { cutoff: 0.5 }));
    assert_eq!(world.read_change_tick(), tick);
    pass.finish_frame_extraction(false);
    pass.begin_frame(&world, &[&packet]);
    pass.extract(&world, &packet, &|_, _| false);
    assert!(alpha(&pass) == PsoAlphaMode::Mask);
}
