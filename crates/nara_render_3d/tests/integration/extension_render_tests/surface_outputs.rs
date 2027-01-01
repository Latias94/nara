use std::{cell::Cell, rc::Rc};

use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureSurfaceOutputs, MotionVectors3d, PsoPrewarmTarget,
    RenderFeature3dView,
};
use nara_render_core::{
    RenderFrameTarget,
    gpu::{RasterPipeline, depth_state},
};
use nara_render_host::{OffscreenRunner, write_rgba8_png};

use super::*;

fn vulkan() -> GpuContext {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(
        adapter.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    eprintln!("{} ({:?})", adapter.name, adapter.backend);
    gpu
}

#[derive(Default)]
struct Feature {
    opaque: Option<wgpu::RenderPipeline>,
    surface: [Option<wgpu::RenderPipeline>; 3],
}

impl Feature {
    fn pipeline(
        gpu: &RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        fragment: &str,
        writes_depth: bool,
    ) -> wgpu::RenderPipeline {
        let shader = gpu
            .device()
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("analytical feature outputs"),
                source: wgpu::ShaderSource::Wgsl(
                    r"
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let vertices = array<vec2f, 6>(vec2f(-0.5, -0.5), vec2f(0.5, -0.5), vec2f(-0.5, 0.5),
        vec2f(-0.5, 0.5), vec2f(0.5, -0.5), vec2f(0.5, 0.5));
    return vec4f(vertices[i], 0.75, 1.0);
}
@fragment fn opaque() -> @location(0) vec4f { return vec4f(0.25, 0.2, 0.1, 1.0); }
@fragment fn normal() -> @location(0) vec4f { return vec4f(0.0, 1.0, 0.0, 1.0); }
@fragment fn velocity() -> @location(0) vec4f { return vec4f(0.125, -0.25, 0.0, 0.0); }
@fragment fn reactive() -> @location(0) f32 { return 0.75; }
"
                    .into(),
                ),
            });
        RasterPipeline {
            vertex: (&shader, "vs_main"),
            samples: view.sample_count,
            depth: Some(depth_state(
                view.depth_format,
                writes_depth,
                wgpu::CompareFunction::GreaterEqual,
            )),
            ..RasterPipeline::fullscreen(
                "analytical feature outputs",
                &shader,
                fragment,
                &[Some(view.color_format.into())],
            )
        }
        .create(gpu.device())
    }
}

impl RenderFeature3d for Feature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::WRITE_SURFACE_NORMALS
                | FeatureFlags::WRITE_SURFACE_VELOCITY
                | FeatureFlags::WRITE_REACTIVE_MASK,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.opaque
            .get_or_insert_with(|| Self::pipeline(gpu, board.attachments(), "opaque", true));
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(self.opaque.as_ref().unwrap());
        pass.draw(0..6, 0..1);
        Ok(())
    }

    fn prepare_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.surface[output as usize].get_or_insert_with(|| {
            Self::pipeline(
                gpu,
                view,
                ["normal", "velocity", "reactive"][output as usize],
                false,
            )
        });
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        _: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(self.surface[output as usize].as_ref().unwrap());
        pass.draw(0..6, 0..1);
        Ok(())
    }
}

// Give each one-texel Metal blit an independent aligned destination row.
const PROBE_STRIDE: usize = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;

struct SurfaceProbe {
    buffer: wgpu::Buffer,
    reactive: Rc<Cell<bool>>,
}

impl PostProcessPass for SurfaceProbe {
    fn required_view_transients(&self) -> &[&'static str] {
        let labels = &[
            Render3dShared::NORMAL_LABEL,
            Render3dShared::VELOCITY_LABEL,
            Render3dShared::REACTIVE_MASK_LABEL,
        ];
        &labels[..if self.reactive.get() { 3 } else { 2 }]
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        for (index, format) in [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Rg16Float,
            wgpu::TextureFormat::R8Unorm,
        ]
        .into_iter()
        .take(self.required_view_transients().len())
        .enumerate()
        {
            let texture = graph.read(index + 1)?.texture.unwrap();
            assert_eq!(texture.format(), format);
            assert_eq!(texture.sample_count(), 1);
            assert_eq!((texture.width(), texture.height()), (32, 32));
            for (sample, x) in [16, 4].into_iter().enumerate() {
                context.encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        origin: wgpu::Origin3d { x, y: 16, z: 0 },
                        ..texture.as_image_copy()
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &self.buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: ((index * 2 + sample) * PROBE_STRIDE) as u64,
                            bytes_per_row: Some(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                            ..Default::default()
                        },
                    },
                    wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn feature_surface_outputs_are_analytical_and_reactive_mask_is_on_demand() {
    let gpu = vulkan();
    for samples in SAMPLE_MODES {
        let image = image_target(32, 32);
        let mut world = scene_world();
        let camera = world
            .spawn((
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: samples,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                },
                MotionVectors3d { enabled: true },
            ))
            .id();
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        // The central feature occludes part of the mesh, leaving the outer probe on stock MRT.
        spawn_quad(
            &mut world,
            Vec2::splat(0.94),
            Vec3::NEG_Z * 4.0,
            StandardMaterial::default(),
        );
        propagate_scene(&mut world);
        let mut pass = Gpu3dPass::default();
        pass.register_feature(Feature::default());
        let mut renderer = renderer(&gpu, pass);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("analytical feature output readback"),
            size: (6 * PROBE_STRIDE) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let reactive = Rc::new(Cell::new(false));
        renderer
            .passes_mut()
            .register_post_process(
                PassId("test.feature_surface_outputs"),
                PostProcessStage::BeforeToneMapping,
                SurfaceProbe {
                    buffer: buffer.clone(),
                    reactive: reactive.clone(),
                },
            )
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        let scheduled = |report: &RenderReport| {
            report
                .pass_ids(RenderFrameTarget::Image(image))
                .contains(&PassId(Render3dShared::REACTIVE_MASK_LABEL))
        };
        assert!(!scheduled(&report));
        reactive.set(true);
        for frame in 0..8 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            assert!(scheduled(&report));
            if frame >= 4 {
                assert_allocation_free(&report);
            }
            drop(output);
            wait_for_submission(&gpu, report.submission);
        }
        let slice = buffer.slice(..);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            sender.send(result).unwrap()
        });
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        receiver.recv().unwrap().unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        let half = |sample: usize, channel: usize| {
            let offset = sample * PROBE_STRIDE + channel * 2;
            u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
        };
        // Binary16 for (0, 1, 0, 1) and (0.125, -0.25).
        for (channel, bits) in [0, 0x3c00, 0, 0x3c00].into_iter().enumerate() {
            assert_eq!(half(0, channel), bits);
        }
        assert_eq!(half(2, 0), 0x3000);
        assert_eq!(half(2, 1), 0xb400);
        for (channel, bits) in [0, 0, 0x3c00, 0x3c00].into_iter().enumerate() {
            assert_eq!(half(1, channel) & 0x7fff, bits);
        }
        for channel in 0..2 {
            assert_eq!(half(3, channel) & 0x7fff, 0);
        }
        assert_eq!((bytes[4 * PROBE_STRIDE], bytes[5 * PROBE_STRIDE]), (191, 0));
        eprintln!(
            "{samples:?}: exact normal, motion and mask; zero allocations in 4 steady frames"
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn custom_transmission_refracts_background_with_stylized_pbr_hooks() {
    use nara_pbr_shader::{PsoManifest, PsoManifestEntry, PsoPassMask, compile_material_3d};
    use nara_render_3d::{DirectionalLight, Material3dOptions, Shader3dAsset, ShaderMaterial3d};

    let gpu = vulkan();
    let image = image_target(192, 192).with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    world.spawn((
        DirectionalLight {
            intensity: 1.0,
            ..Default::default()
        },
        Transform::default(),
    ));
    for (x, color) in [
        (-0.5, Color::rgb(0.0, 0.8, 0.05)),
        (0.5, Color::rgb(0.0, 0.03, 0.85)),
    ] {
        spawn_quad(
            &mut world,
            Vec2::new(0.5, 1.0),
            Vec3::new(x, 0.0, -6.0),
            unlit(color, AlphaMode::Opaque),
        );
    }
    let glass = spawn_quad(
        &mut world,
        Vec2::new(0.76, 0.68),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    world.get_mut::<Transform>(glass).unwrap().rotation = Quat::from_rotation_y(0.6);
    let source = r"
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(vec4f(0.1, 0.85, 0.6, 1.0), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    return DirectLightingOutput(vec3f(0.13, 0.0, 0.0) * input.light_radiance, vec3f(0.0));
}
fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
    return IndirectLightingOutput(vec3f(0.0), input.stock_specular);
}
";
    let shader = Shader3dAsset::from_compiled(
        compile_material_3d(
            source,
            None,
            Material3dOptions {
                uses_scene_color: true,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let reference = nara_asset::AssetProductRef::primary(
        "77777777-0000-4000-a000-000000000004".parse().unwrap(),
    );
    let manifest = PsoManifest::new([PsoManifestEntry {
        tier: shader.compiled().options().tier,
        uses_scene_color: true,
        custom_shader: Some(reference),
        shader_digest: Some(shader.compiled().digest()),
        double_sided: false,
        topology: nara_asset::model::MeshTopology::TriangleList,
        alpha: nara_pbr_shader::PsoAlphaMode::Opaque,
        passes: PsoPassMask::MESH | PsoPassMask::SHADOW,
    }])
    .unwrap();
    let mut pass = Gpu3dPass::default();
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: SAMPLE_MODES.to_vec(),
    };
    let first = pass
        .prewarm_pso_manifest(&gpu, &manifest, &target, |_| Some(&shader))
        .unwrap();
    assert_eq!(first.resident, first.planned, "{first:?}");
    assert!(first.compiled > 0);
    assert_eq!((first.pending, first.failed), (0, 0));
    let second = pass
        .prewarm_pso_manifest(&gpu, &manifest, &target, |_| Some(&shader))
        .unwrap();
    assert_eq!(second.resident, second.planned, "{second:?}");
    assert_eq!(
        (
            second.compiled,
            second.cache_hits,
            second.pending,
            second.failed
        ),
        (0, first.compiled, 0, 0)
    );
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut renderer = renderer(&gpu, pass);
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let mut draw = |ior, stylized| {
            if stylized {
                world
                    .entity_mut(glass)
                    .insert(ShaderMaterial3d::from_cooked(&shader));
            } else {
                world.entity_mut(glass).remove::<ShaderMaterial3d>();
            }
            world
                .entity_mut(glass)
                .insert(StandardMaterial::from_asset(Arc::new(
                    Material3dAsset::new(Material3dDescriptor {
                        transmission_factor: 0.92,
                        thickness_factor: 0.85,
                        ior,
                        roughness: 0.12,
                        ..Default::default()
                    })
                    .unwrap(),
                )));
            let (output, report) = renderer
                .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
                .unwrap();
            assert!(
                report
                    .pass_ids(RenderFrameTarget::Image(image))
                    .contains(&PassId("3d.scene_color_mips"))
            );
            (
                readback.read(&gpu, &output),
                report.work.created_pipeline_calls,
            )
        };
        draw(1.5, false);
        let (straight, cold_pipelines) = draw(1.0, true);
        assert_eq!(
            cold_pipelines, 0,
            "custom transmission must use its prewarmed PSO"
        );
        let (refracted, _) = draw(1.5, true);
        let sample = |pixels: &[[u8; 4]], x| raster_pixel(pixels, extent, x, 96);
        let straight_edge = sample(&straight, 104);
        let refracted_edge = sample(&refracted, 104);
        let opposite = sample(&refracted, 142);
        eprintln!("{samples:?}: {straight_edge:?} -> {refracted_edge:?}, opposite {opposite:?}");
        assert!(straight_edge[2] > straight_edge[1] + 30);
        assert!(refracted_edge[1] > refracted_edge[2] + 30);
        assert!(opposite[0] > 45 && sample(&refracted, 180)[0] < 5);
        assert!(
            (140..=200).contains(&opposite[2]),
            "surface tint: {opposite:?}"
        );
        if samples == MsaaSamples::X4
            && let Some(path) = std::env::var_os("NARA_CUSTOM_TRANSMISSION_PNG")
        {
            write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(&refracted),
            )
            .unwrap();
        }
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn custom_transmission_scene_color_uv_matches_offset_split_screen_viewports() {
    use nara_render_3d::{Material3dOptions, ShaderMaterial3d};

    let gpu = vulkan();
    let side = 96;
    let image = image_target(2 * side, side).with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    let views = [0, side].map(|x| {
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let viewport = ViewportRect::new(x, 0, side, side).unwrap();
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            ORTHOGRAPHIC.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            x as i32,
            (x == 0).then_some(Color::BLACK),
        )
    });
    for (x, color) in [
        (-0.5, Color::rgb(0.0, 0.8, 0.0)),
        (0.5, Color::rgb(0.0, 0.0, 0.85)),
    ] {
        spawn_quad(
            &mut world,
            Vec2::new(0.5, 1.0),
            Vec3::new(x, 0.0, -6.0),
            unlit(color, AlphaMode::Opaque),
        );
    }
    let prism = spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    world.entity_mut(prism).insert(
        ShaderMaterial3d::from_wgsl_with_options(
            r"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let offset = vec2f(-10.0, 0.0) / vec2f(textureDimensions(scene_color_image));
    return textureSampleLevel(scene_color_image, scene_color_sampler,
        clamp_scene_color_uv(input.screen_uv + offset), 0.0).rgb;
}
",
            Material3dOptions {
                uses_scene_color: true,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    propagate_scene(&mut world);
    let packet = single_target(image, views);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    for transmission in [0.0, 1.0] {
        world
            .entity_mut(prism)
            .insert(StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    // The custom hook supplies the refraction, with the stock lobe contributing zero.
                    metallic: 1.0,
                    transmission_factor: transmission,
                    ..Default::default()
                })
                .unwrap(),
            )));
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        assert_eq!(
            report
                .pass_ids(RenderFrameTarget::Image(image))
                .contains(&PassId("3d.scene_color_mips")),
            transmission > 0.0
        );
        let pixels = readback.read(&gpu, &output);
        for x in [0, side] {
            for (local_x, expected) in [
                (2, Vec3::Y * 0.8),
                (53, Vec3::Y * 0.8),
                (63, Vec3::Z * 0.85),
                (90, Vec3::Z * 0.85),
            ] {
                assert_srgb(
                    raster_pixel(&pixels, extent, x + local_x, side / 2),
                    expected,
                    2,
                );
            }
        }
        if transmission > 0.0
            && let Some(path) = std::env::var_os("NARA_SPLIT_TRANSMISSION_PNG")
        {
            write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(&pixels),
            )
            .unwrap();
        }
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn opaque_mrt_demand_adds_only_one_background_draw_and_no_steady_allocations() {
    struct Demand(bool);
    impl PostProcessPass for Demand {
        fn required_view_transients(&self) -> &[&'static str] {
            if self.0 {
                &[Render3dShared::NORMAL_LABEL]
            } else {
                &[]
            }
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            _: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            drop(begin_color_pass(
                context.encoder,
                context.target.view,
                "MRT demand",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            ));
            Ok(())
        }
    }
    let gpu = vulkan();
    let image = image_target(32, 32);
    let target = RenderFrameTarget::Image(image);
    let mut baseline = None;
    for (normal, velocity) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut world = scene_world();
        let camera = world
            .spawn((
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: MsaaSamples::Off,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                },
                MotionVectors3d { enabled: velocity },
            ))
            .id();
        for x in [-0.6, 0.0, 0.6] {
            spawn_quad(
                &mut world,
                Vec2::splat(0.25),
                Vec3::new(x, 0.0, -3.0),
                StandardMaterial::default(),
            );
        }
        propagate_scene(&mut world);
        let input = RenderInput::capture(
            &world,
            single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
        );
        let mut renderer = renderer(&gpu, Gpu3dPass::default());
        renderer
            .passes_mut()
            .register_post_process(
                PassId("test.mrt_demand"),
                PostProcessStage::BeforeToneMapping,
                Demand(normal),
            )
            .unwrap();
        for frame in 0..8 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            let passes = report.pass_ids(target);
            assert!(!passes.contains(&PassId("3d.shading_normals")));
            assert!(!passes.contains(&PassId("3d.velocity_samples")));
            let shared = report.shared_outputs(target);
            assert_eq!(shared.contains(&Render3dShared::NORMAL_LABEL), normal);
            assert_eq!(shared.contains(&Render3dShared::VELOCITY_LABEL), velocity);
            if frame >= 5 {
                let draws = report.draw_calls(target);
                assert_eq!(
                    draws,
                    *baseline.get_or_insert(draws) + usize::from(velocity)
                );
                assert_allocation_free(&report);
                assert_eq!(report.work.created_pipeline_calls, 0);
            }
            drop(output);
            wait_for_submission(&gpu, report.submission);
        }
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mrt_prewarm_avoids_cold_pipelines_on_first_opaque_frame() {
    use nara_pbr_shader::{
        MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
    };
    let gpu = vulkan();
    let manifest = PsoManifest::new([PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: nara_asset::model::MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH | PsoPassMask::DEPTH,
    }])
    .unwrap();
    // IBL bakes its BRDF table on the first lighting request in a submitted frame.
    // Initialize it without any mesh or motion pipeline, then disable this feature.
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Lighting(Arc<AtomicBool>);
    impl RenderFeature3d for Lighting {
        fn is_active_for_view(&self, _: &ExtractedView) -> bool {
            self.0.load(Ordering::Relaxed)
        }
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                flags: FeatureFlags::SCENE_LIGHTING,
                ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }
    }
    let lighting = Arc::new(AtomicBool::new(true));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(Lighting(lighting.clone()));
    let mut renderer = renderer(&gpu, pass);
    let pipeline = nara_render_core::ViewPipelineId::RENDER_3D;
    nara_post_process_3d::register_camera_post_process(renderer.passes_mut(), pipeline).unwrap();
    let image = image_target(32, 32);
    let mut world = scene_world();
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            MotionVectors3d { enabled: false },
            nara_render_3d::TaaSettings::default(),
            nara_render_3d::GtaoSettings {
                enabled: true,
                ..Default::default()
            },
        ))
        .id();
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("first MRT frame"),
        size: (6 * PROBE_STRIDE) as u64,
        usage: wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.mrt_first_frame"),
            PostProcessStage::BeforeToneMapping,
            SurfaceProbe {
                buffer,
                reactive: Rc::default(),
            },
        )
        .unwrap();
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let (_, lit) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    assert!(
        !lit.pass_ids(RenderFrameTarget::Image(image))
            .contains(&PassId("3d.velocity"))
    );
    lighting.store(false, Ordering::Relaxed);
    // Initialize TAA and compositor caches with sky only. No opaque PSO was used yet.
    world
        .entity_mut(camera)
        .insert(MotionVectors3d { enabled: true });
    let (_, sky) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    assert!(
        !sky.pass_ids(RenderFrameTarget::Image(image))
            .contains(&PassId("3d.opaque_sky"))
    );
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(pipeline)
        .unwrap();
    let target = PsoPrewarmTarget {
        color_formats: vec![wgpu::TextureFormat::Rgba16Float],
        sample_counts: vec![MsaaSamples::Off],
    };
    let warm = pass
        .prewarm_pso_manifest(&gpu, &manifest, &target, |_| None)
        .unwrap();
    assert_eq!(warm.resident, warm.planned, "{warm:?}");
    assert_eq!((warm.pending, warm.failed), (0, 0));
    spawn_quad(
        &mut world,
        Vec2::splat(0.8),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    propagate_scene(&mut world);
    let input = RenderInput::capture(&world, packet);
    let (_, report) = renderer.render_to_image(&world, &input).unwrap();
    let passes = report.pass_ids(RenderFrameTarget::Image(image));
    for name in [
        "3d.gtao",
        "3d.velocity",
        "nara.3d.taa",
        "test.mrt_first_frame",
    ] {
        assert!(passes.contains(&PassId(name)), "{passes:?}");
    }
    assert_eq!(
        report.work.created_pipeline_calls,
        0,
        "{passes:?}, cold pipelines: {:?}",
        renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap()
            .frame_pso_stats()
            .creations_by_pass
    );
    renderer.check_errors().unwrap();
}
