use nara_asset::BlendMode;
use nara_render_core::{ViewLoadOp, gpu::RenderGraphInspection};

use super::*;
use nara_render_3d::TransparencyMode;

include!("../../common/oit.rs");

fn assert_oit_graph(graph: &RenderGraphInspection, enabled: bool) {
    let passes: Vec<_> = graph
        .passes
        .iter()
        .filter(|pass| pass.name.starts_with("3d.oit_"))
        .map(|pass| pass.name)
        .collect();
    let textures: Vec<_> = graph
        .resources
        .iter()
        .filter(|resource| resource.name.starts_with("3d.oit_"))
        .collect();
    if !enabled {
        assert!(passes.is_empty());
        assert!(textures.is_empty());
        return;
    }
    assert_eq!(passes, ["3d.oit_accum", "3d.oit_composite"]);
    assert_eq!(textures.len(), 2);
    let index = |name| graph.passes.iter().position(|p| p.name == name).unwrap();
    let accum = index("3d.oit_accum");
    let composite = index("3d.oit_composite");
    assert!(index("3d.opaque_sky") < accum && accum < composite);
    assert!(composite < index("nara.composite"));
    for name in ["3d.oit_accum", "3d.oit_reveal"] {
        let texture = textures.iter().find(|t| t.name == name).unwrap();
        assert!(texture.alias_group.is_some());
        assert_eq!((texture.first_pass, texture.last_pass), (accum, composite));
        assert!(graph.passes[accum].writes.contains(&name));
        assert!(graph.passes[composite].reads.contains(&name));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn oit_graph_skips_sorted_and_ineligible_views_and_precedes_refraction() {
    let gpu = request_gpu();
    let mut pass = Gpu3dPass::default();
    pass.register_feature(FeatureQuad::new(
        RenderFeature3dStage::AfterTransparent,
        [-0.9, -0.9, -0.7, -0.7],
        0.9,
        Vec3::X,
    ));
    let mut renderer = renderer(&gpu, pass);
    for (weighted, blend, refract) in [
        (false, true, false),
        (true, false, false),
        (true, false, true),
        (true, true, true),
    ] {
        let mut world = scene_world();
        if weighted {
            world.insert_resource(TransparencyMode::WeightedBlendedOit);
        }
        if blend {
            layer(&mut world, true);
        }
        if refract {
            glass(&mut world);
        }
        let packet = frame(&mut world, MsaaSamples::X4);
        let input = RenderInput::capture(&world, packet);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        let graph = report.graph_inspection(input.packet().target()).unwrap();
        assert_oit_graph(graph, weighted && blend);
        let index = |name| graph.passes.iter().position(|p| p.name == name);
        assert_eq!(index("3d.transparent").is_some(), !weighted && blend);
        assert_eq!(index("3d.scene_color_mips").is_some(), refract);
        if let Some(composite) = index("3d.oit_composite") {
            let glass = index("3d.scene_color_mips").unwrap();
            assert!(composite < glass);
            assert!(glass < index("3d.after_transparent").unwrap());
        }
        if !weighted {
            let pixels = common::read_image(&gpu, &output);
            assert_srgb(pixels[16 * 32 + 16], Vec3::new(0.5, 0.5, 0.0), 2);
        }
        wait_for_submission(&gpu, report.submission);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_weighted_oit_is_order_independent_with_single_sample_and_msaa_depth() {
    let gpu = request_gpu();
    for samples in SAMPLE_MODES {
        let mut pass = Gpu3dPass::default();
        pass.set_pso_manifest_with_shaders(nara_pbr_shader::PsoManifest::new([]).unwrap(), []);
        let mut renderer = renderer(&gpu, pass);
        let mut render = |red_first| {
            let mut world = scene_world();
            world.insert_resource(TransparencyMode::WeightedBlendedOit);
            layer(&mut world, red_first);
            layer(&mut world, !red_first);
            spawn_quad(
                &mut world,
                Vec2::splat(0.1),
                Vec3::new(0.0, 0.4, -1.0),
                unlit(Color::WHITE, AlphaMode::Opaque),
            );
            let packet = frame(&mut world, samples);
            let input = RenderInput::capture(&world, packet);
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap();
            let stats = pass.frame_pso_stats();
            assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
            assert_eq!(
                stats.stock_draw_misses
                    + stats.custom_missing_keys
                    + stats.unexpected_fallback_draws,
                0
            );
            assert!(pass.startup_prewarm_report().unwrap().resident > 0);
            if red_first {
                assert!(stats.prewarm_creations_by_pass["oit"] > 0);
            }
            let graph = report.graph_inspection(input.packet().target()).unwrap();
            assert_oit_graph(graph, true);
            assert!(graph.passes.iter().all(|p| p.name != "3d.transparent"));
            common::read_image(&gpu, &output)
        };
        let first = render(true);
        let second = render(false);
        assert_eq!(first.len(), 32 * 32);
        assert_eq!(first.len(), second.len());
        let delta = first
            .iter()
            .flatten()
            .zip(second.iter().flatten())
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!(delta <= 1, "{samples:?} maximum channel delta {delta}");
        let pixel = |x: usize, y: usize| first[y * 32 + x];
        assert_srgb(pixel(0, 0), Vec3::Y, 1);
        assert_srgb(pixel(16, 9), Vec3::ONE, 1);
        assert_srgb(pixel(5, 16), Vec3::new(0.5, 0.5, 0.0), 2);
        assert_srgb(pixel(26, 16), Vec3::new(0.0, 0.5, 0.5), 2);
        // Two 50% layers leave 25% green. Depths 2 and 4 give a 14^3 : 12^3 ratio.
        assert_srgb(pixel(16, 16), Vec3::new(0.46, 0.25, 0.29), 2);
        common::capture_pixels(
            "weighted-oit",
            samples,
            Extent2d::new(32, 32).unwrap(),
            &first,
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn weighted_oit_preserves_finite_hdr_radiance_in_deep_stacks() {
    use nara_core::LinearRgb;
    use nara_render_core::gpu::post_process::ColorGradingSettings;

    let gpu = request_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    Gpu3dPass::default()
        .register(renderer.passes_mut())
        .unwrap();
    // Scale *after* OIT so clipping to display white cannot hide an overflow.
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.oit_hdr"),
            PostProcessStage::BeforeToneMapping,
            nara_post_process::ColorGrading::default(),
        )
        .unwrap();
    for (layers, emission) in [(1, 256.0), (256, 256.0), (256, 1024.0)] {
        let mut world = scene_world();
        world.insert_resource(TransparencyMode::WeightedBlendedOit);
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgba(0.0, 0.0, 0.0, 0.5),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            emissive: LinearRgb::new(emission, 0.0, emission * 0.5),
            ..Default::default()
        })
        .unwrap();
        let material = StandardMaterial::from_asset(Arc::new(material));
        for _ in 0..layers {
            spawn_quad(&mut world, Vec2::ONE, Vec3::NEG_Z * 2.0, material.clone());
        }
        let packet = frame(&mut world, MsaaSamples::Off);
        let exposure = -emission.log2() - 1.0;
        world
            .entity_mut(packet.views()[0].camera_entity)
            .insert(ColorGradingSettings {
                exposure,
                ..Default::default()
            });
        let input = RenderInput::capture(&world, packet);
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixel = common::read_image(&gpu, &output)[16 * 32 + 16];
        let coverage = 1.0 - 0.5_f32.powi(layers);
        let expected = Vec3::new(
            0.5 * coverage,
            (1.0 - coverage) * exposure.exp2(),
            0.25 * coverage,
        );
        assert_srgb(pixel, expected, 3);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn weighted_oit_distant_thin_white_layers_preserve_radiance() {
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = scene_world();
    world.insert_resource(TransparencyMode::WeightedBlendedOit);
    let material = unlit(
        Color::rgba(1.0, 1.0, 1.0, 0.002),
        AlphaMode::Blend(BlendMode::Straight),
    );
    for _ in 0..100 {
        spawn_quad(&mut world, Vec2::ONE, Vec3::NEG_Z * 100.0, material.clone());
    }
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.0,
        far: 200.0,
    };
    let camera = world
        .spawn((
            Camera::pbr_3d().try_with_projection(projection).unwrap(),
            HdrSettings::linear(),
        ))
        .id();
    propagate_scene(&mut world);
    let image = image_target(32, 32);
    let mut view = full_view(image, camera, Mat4::IDENTITY);
    view.mapping = projection
        .view_mapping(Mat4::IDENTITY, view.viewport)
        .unwrap()
        .into();
    view.load = ViewLoadOp::Clear(Color::rgb(0.0, 1.0, 0.0));
    let packet = single_target(image, [view]);
    let input = RenderInput::capture(&world, packet);
    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
    let graph = report.graph_inspection(input.packet().target()).unwrap();
    assert_oit_graph(graph, true);
    let pixel = common::read_image(&gpu, &output)[16 * 32 + 16];
    // White over green must preserve green regardless of revealage rounding.
    // The other two channels measure coverage (118 to 124 across FP16 modes).
    let coverage = 1.0 - 0.998_f32.powi(100);
    assert!(pixel[1] >= 254, "white layers darkened green: {pixel:?}");
    assert_srgb(pixel, Vec3::new(coverage, 1.0, coverage), 7);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn weighted_oit_revealage_survives_thin_layers_in_both_orders() {
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut render = |reverse: bool| {
        let mut world = scene_world();
        world.insert_resource(TransparencyMode::WeightedBlendedOit);
        for index in 0..=96 {
            let layer = if reverse { 96 - index } else { index };
            let alpha = if layer == 0 { 0.65 } else { 0.005 };
            spawn_quad(
                &mut world,
                Vec2::ONE,
                Vec3::NEG_Z * (1.0 + layer as f32 * 0.05),
                unlit(
                    Color::rgba(0.0, 0.0, 0.0, alpha),
                    AlphaMode::Blend(BlendMode::Straight),
                ),
            );
        }
        let packet = frame(&mut world, MsaaSamples::Off);
        let input = RenderInput::capture(&world, packet);
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixel = common::read_image(&gpu, &output)[16 * 32 + 16];
        // Repeated FP16 blends drift by several sRGB units on software Vulkan.
        assert_srgb(pixel, Vec3::Y * (0.35 * 0.995_f32.powi(96)), 5);
        pixel[1]
    };
    assert!(render(false).abs_diff(render(true)) <= 2);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn e14_revealage_load_max_transmission_and_zero_fallback() {
    struct ReadMask(wgpu::Buffer);
    impl PostProcessPass for ReadMask {
        fn required_view_transients(&self) -> &[&'static str] {
            &[Render3dShared::REACTIVE_MASK_LABEL]
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            pass: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let mask = pass.read(1)?.texture.unwrap();
            assert_eq!(mask.format(), wgpu::TextureFormat::R8Unorm);
            context.encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    origin: wgpu::Origin3d { x: 0, y: 16, z: 0 },
                    ..mask.as_image_copy()
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.0,
                    layout: Default::default(),
                },
                wgpu::Extent3d {
                    width: 32,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            Ok(())
        }
    }
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let read = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.e14"),
            PostProcessStage::BeforeToneMapping,
            ReadMask(read.clone()),
        )
        .unwrap();
    for (count, transmission, expected) in [
        (0, 0., 0u8),
        (1, 0., 128),
        (2, 0., 191),
        // Measure the weak writer alone, then both possible strength orders.
        (0, 0.25, 64),
        (2, 0.25, 191),
        (2, 1., 255),
        (0, 0., 0),
    ] {
        let transmit = transmission > 0.;
        let mut world = scene_world();
        world.insert_resource(TransparencyMode::WeightedBlendedOit);
        for _ in 0..count {
            layer(&mut world, true);
        }
        if transmit {
            let glass = Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgba(1., 1., 1., transmission),
                transmission_factor: transmission,
                ..Default::default()
            })
            .unwrap();
            spawn_quad(
                &mut world,
                Vec2::splat(0.2),
                Vec3::NEG_Z,
                StandardMaterial::from_asset(Arc::new(glass)),
            );
        }
        let packet = frame(&mut world, MsaaSamples::X4);
        let input = RenderInput::capture(&world, packet);
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        let graph = report.graph_inspection(input.packet().target()).unwrap();
        let occurrences = |name: &str| graph.passes.iter().filter(|p| p.name == name).count();
        assert_eq!(
            occurrences("nara.reactive.zero"),
            usize::from(count == 0 && !transmit)
        );
        assert_eq!(occurrences("3d.oit_reactive"), usize::from(count > 0));
        assert_eq!(occurrences("3d.material_reactive"), usize::from(transmit));
        wait_for_submission(&gpu, report.submission);
        let slice = read.slice(..);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| sender.send(r).unwrap());
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        receiver.recv().unwrap().unwrap();
        let row = slice.get_mapped_range().unwrap();
        assert!(row[16].abs_diff(expected) <= 1, "{:?}", &row[..32]);
        if transmit && count > 0 {
            assert!(
                row[..16].iter().any(|v| v.abs_diff(191) <= 1),
                "prior OIT contribution lost"
            );
        }
        drop(row);
        read.unmap();
    }
    renderer.check_errors().unwrap();
}
