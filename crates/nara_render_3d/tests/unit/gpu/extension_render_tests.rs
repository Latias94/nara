#![allow(dead_code, unused_imports)]

use super::readback as common;
include!("../../common/extensions.rs");

#[path = "extension_render_tests/compute_csm.rs"]
mod compute_csm;
#[path = "oit_tests.rs"]
mod oit_tests;
#[path = "extension_render_tests/private_audit.rs"]
mod private_audit;
#[path = "extension_render_tests/private_scale.rs"]
mod private_scale;
#[path = "extension_render_tests/pso.rs"]
mod pso;
#[cfg(feature = "shader-reflect")]
#[path = "extension_render_tests/scene_color_graph.rs"]
mod scene_color_graph;

#[test]
fn target_only_planning_extracts_material_edits_at_the_same_world_tick() {
    use nara_render_core::gpu::RenderViewPass;

    use nara_pbr_shader::PsoAlphaMode;

    let mut world = scene_world();
    let image = image_target(32, 32);
    let camera = world.spawn(Camera3d::default()).id();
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

#[test]
#[ignore = "requires a Vulkan or DX12 GPU adapter"]
#[cfg(feature = "shader-reflect")]
fn target_only_wrapper_preserves_multi_target_materials_and_lods() {
    use nara_asset::Assets;
    use nara_render_core::gpu::{RenderViewPass, ViewGraph};

    use crate::{LodGroup3d, LodLevel3d, Material3d, Material3dOptions, MaterialLayoutTier};

    struct TargetOnlyWrapper(Gpu3dPass);

    impl RenderViewPass for TargetOnlyWrapper {
        fn begin_frame(&mut self, world: &World, frames: &[&RenderFramePacket]) {
            self.0.begin_frame(world, frames);
        }
        fn begin_target(&mut self, target: nara_render_core::RenderFrameTarget) {
            self.0.begin_target(target);
        }
        fn extract(
            &mut self,
            world: &World,
            frame: &RenderFramePacket,
            has_consumer: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
        ) {
            self.0.extract(world, frame, has_consumer);
        }
        fn requires_linear_scene(&self) -> bool {
            self.0.requires_linear_scene()
        }
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            self.0.plan(graph, view)
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            step: nara_render_core::gpu::ViewStepId,
            pass: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            self.0.record(context, view, step, pass)
        }
    }

    let gpu = request_gpu();
    let mut world = scene_world();
    let mut server = nara_asset::AssetServer::new();
    let mut meshes = Assets::<MeshAsset>::default();
    let cam_close = world
        .spawn((
            Camera3d {
                msaa: MsaaSamples::Off,
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::new(0.0, 0.0, 2.0)),
            HdrSettings::linear(),
        ))
        .id();
    let cam_far = world
        .spawn((
            Camera3d {
                msaa: MsaaSamples::X4,
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::new(0.0, 0.0, 12.0)),
            HdrSettings::linear(),
        ))
        .id();

    let green_hook = Material3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 1.0, 0.0); }",
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            ..Default::default()
        },
    )
    .unwrap();
    let make_quad = |half: f32| {
        MeshAsset::new(
            vec![
                Vec3::new(-half, -half, 0.0),
                Vec3::new(half, -half, 0.0),
                Vec3::new(half, half, 0.0),
                Vec3::new(-half, half, 0.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes::default(),
        )
        .unwrap()
    };
    let close_handle = meshes.add(&mut server, make_quad(2.0)).unwrap();
    let far_handle = meshes.add(&mut server, make_quad(10.0)).unwrap();
    world.insert_resource(server);
    world.insert_resource(meshes);
    world.spawn((
        LodGroup3d {
            levels: vec![
                LodLevel3d {
                    max_distance: Some(6.0),
                    mesh: close_handle.into(),
                    material: None,
                },
                LodLevel3d {
                    max_distance: Some(50.0),
                    mesh: far_handle.into(),
                    material: None,
                },
            ],
            ..Default::default()
        },
        unlit(Color::WHITE, AlphaMode::Opaque),
        green_hook,
        Transform3d::IDENTITY,
    ));
    propagate_scene(&mut world);

    let img_a = image_target(32, 32);
    let img_b = image_target(32, 32);
    let perspective = Projection3d::Perspective {
        fov_y: std::f32::consts::FRAC_PI_2,
        near: 0.1,
        far: Some(100.0),
    };
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_close,
        RenderTarget::Image(img_a.image()),
        ViewportRect::from_extent(img_a.extent()).unwrap(),
        perspective
            .view_mapping(
                Mat4::from_translation(Vec3::new(0.0, 0.0, 2.0)),
                ViewportRect::from_extent(img_a.extent()).unwrap(),
            )
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_far,
        RenderTarget::Image(img_b.image()),
        ViewportRect::from_extent(img_b.extent()).unwrap(),
        perspective
            .view_mapping(
                Mat4::from_translation(Vec3::new(0.0, 0.0, 12.0)),
                ViewportRect::from_extent(img_b.extent()).unwrap(),
            )
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(source, 0, &views);
    builder.add_image(img_a);
    builder.add_image(img_b);
    let render_frame = builder.build().unwrap();

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            TargetOnlyWrapper(Gpu3dPass::default()),
        )
        .unwrap();
    let readback = ImageReadback::new(&gpu, img_a.extent());

    for _ in 0..2 {
        let output = renderer.render_frame(&world, &render_frame, &[]).unwrap();
        assert_eq!(output.images.len(), 2);
        for (_, out) in &output.images {
            let pixels = readback.read(&gpu, out);
            let center = raster_pixel(&pixels, img_a.extent(), 16, 16);
            assert!(
                center[1] > 200 && center[0] < 30 && center[2] < 30 && center[3] == 255,
                "expected green custom material on both targets, got {center:?}"
            );
        }
        renderer.check_errors().unwrap();
    }
}
