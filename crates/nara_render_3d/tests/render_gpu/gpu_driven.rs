mod appearance;

use crate::common::{ImageReadback, wait_for_submission};
use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor, ShadingModel3d};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World};
use nara_render_3d::{
    Camera, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureFlags, Gpu3dPass,
    GpuDrivenConfig, GpuDrivenMode, Mesh3d, RenderFeature3d, RenderFeature3dStage, ShadowConfig3d,
    SpotLight, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderViewId, ViewportRect,
    gpu::{GpuContext, RenderFrameOutput, Renderer},
};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{Transform, propagate_spatial, register_spatial},
};
use std::sync::Arc;

include!("../common/driven_scene.rs");

impl Probe {
    fn new() -> Self {
        Self::with_gpu(crate::request_gpu())
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_dynamic_lighting_updates_shadow_plan_and_image_order_in_both_directions() {
    #[derive(nara_ecs::Resource)]
    struct LightingEnabled(bool);

    #[derive(Default)]
    struct Receiver(bool);

    impl RenderFeature3d for Receiver {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                flags: FeatureFlags::SCENE_LIGHTING,
                ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }

        fn extract(&mut self, world: &World, _: &[&nara_render_core::RenderFramePacket]) {
            self.0 = world.resource::<LightingEnabled>().0;
        }

        fn is_active_for_view(&self, _: &ExtractedView) -> bool {
            self.0
        }
    }

    let mut probe = Probe::new();
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .register_feature(Receiver::default());
    let mut world = World::new();
    let image = image_target(32, 32);
    let mask = image_target(8, 8);
    let mut views = ExtractedViews::default();
    views.push(spawn_view(&mut world, image));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        Transform::from_translation(Vec3::new(5., 0., -4.)),
        unlit([255; 3])
            .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .unwrap()
            .base_color_texture(nara_asset::TextureRef::render_target(mask.image())),
    ));
    world.spawn((
        SpotLight {
            shadows_enabled: true,
            range: 12.,
            ..Default::default()
        },
        Transform::from_translation(Vec3::X * 5.),
    ));
    propagate_scene(&mut world);
    let target = RenderFrameTarget::Image(image);
    let mut observed = Vec::new();
    for (index, enabled) in [false, true, false].into_iter().enumerate() {
        world.insert_resource(LightingEnabled(enabled));
        let mut builder = RenderFrameBuilder::new(probe.generation, index as u64, &views);
        builder.add_image(image);
        builder.add_image(mask);
        let output = probe
            .renderer
            .render_frame(&world, &builder.build().unwrap(), &[])
            .unwrap();
        let packet = output.report.presented_packet(target).unwrap();
        let shadowed = output
            .report
            .pass_ids(target)
            .iter()
            .any(|pass| pass.0 == "3d.shadow_atlas");
        observed.push((
            shadowed,
            packet.image_inputs().to_vec(),
            output.images[0].0.image(),
        ));
        probe.finish(output);
    }
    assert_eq!(
        observed,
        [
            (false, vec![], image.image()),
            (true, vec![mask.image()], mask.image()),
            (false, vec![], image.image()),
        ]
    );
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn small_feature_and_shadow_texel_culling_match_between_cpu_direct_and_indirect() {
    let mut probe = Probe::new();
    let image = image_target(128, 128);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 25.0,
        ..Default::default()
    });
    let matte = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::from_srgb_u8(210, 210, 210, 255),
            roughness: 0.9,
            ..Default::default()
        })
        .unwrap(),
    ));
    // Receiver plane on the left half; dark background on the right where tiny green quad sits.
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(3.6, 5.0)).unwrap()),
        Transform::from_translation(Vec3::new(-1.1, 0.0, -10.0)),
        matte.clone(),
    ));
    // Large caster (~1.0 world => >20px screen & >16 shadow texels): must survive culling.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.9)).unwrap()),
        Transform::from_translation(Vec3::new(-1.2, 0.0, -5.0)),
        matte,
    ));
    // Tiny green unlit quad (0.12 world => ~3.6px projected diameter on 128px / 6.0 ortho):
    // visible at threshold=0.0, culled at min_screen_pixels=18.0!
    let tiny_pos = Vec3::new(1.8, 0.0, -4.0);
    spawn_quad(&mut world, Vec2::splat(0.12), tiny_pos, GREEN);
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.0,
            shadows_enabled: true,
        },
        Transform {
            rotation: Quat::from_rotation_x(-0.15) * Quat::from_rotation_y(0.12),
            ..Default::default()
        },
    ));
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    // Baseline: small-feature culling disabled -> tiny green quad is visible.
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let unculled = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&unculled, view, tiny_pos, GREEN);

    // Threshold enabled: tiny quad culled in BOTH CpuDirect and Indirect, matching pixel-for-pixel.
    let culled_cpu_cfg = GpuDrivenConfig::new(GpuDrivenMode::CpuDirect)
        .with_min_screen_pixels(18.0)
        .with_shadow_min_texels(12.0);
    world.insert_resource(culled_cpu_cfg);
    let culled_cpu = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&culled_cpu, view, tiny_pos, [0, 0, 0]);

    let culled_gpu_cfg = GpuDrivenConfig::new(GpuDrivenMode::Indirect)
        .with_min_screen_pixels(18.0)
        .with_shadow_min_texels(12.0)
        .with_shadow_indirect(true);
    world.insert_resource(culled_gpu_cfg);
    for _ in 0..3 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    let culled_gpu = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&culled_gpu, view, tiny_pos, [0, 0, 0]);
    assert_pixel_parity(
        &culled_cpu,
        &culled_gpu,
        "small-feature + shadow-texel culling parity between CpuDirect and Indirect",
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_off_frustum_masked_caster_is_warmed_for_the_local_shadow_atlas() {
    let mut probe = Probe::new();
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .set_pso_manifest_with_shaders(nara_pbr_shader::PsoManifest::new([]).unwrap(), []);
    let image = image_target(32, 32);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let view = spawn_view(&mut world, image);
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 3.),
        StandardMaterial::default(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        Transform::from_translation(Vec3::new(5., 0., -4.)),
        unlit([255; 3])
            .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .unwrap(),
    ));
    world.spawn((
        SpotLight {
            shadows_enabled: true,
            range: 12.,
            ..Default::default()
        },
        Transform::from_translation(Vec3::X * 5.),
    ));
    propagate_scene(&mut world);
    let output = probe.render(&world, [(image, view)]);
    let renderer = &mut probe.renderer;
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let stats = pass.frame_pso_stats();
    assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
    assert_eq!(
        stats.stock_draw_misses + stats.custom_missing_keys + stats.unexpected_fallback_draws,
        0
    );
    assert!(pass.startup_prewarm_report().unwrap().resident > 0);
    assert!(stats.prewarm_creations_by_pass["shadow"] >= 2);
    assert_eq!(stats.prewarm_creations_by_pass["mesh"], 1);
    probe.finish(output);
}
