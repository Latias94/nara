use naga::ShaderStage;
use nara_render_core::material::shader::{parse_wgsl, validate_wgsl};

use super::super::baker::{BakePass, bake_shader};
use super::*;
use crate::shader::builtin::{
    IBL_ATMOSPHERIC_PROJECT, IBL_BAKE, IBL_BAKE_INTEGRATE_BRDF_WORKGROUP_SIZE,
};

#[test]
fn webgpu_core_atmospheric_cloud_ibl_bindings() {
    let entries = nara_pbr_shader::binding_budget::assert_webgpu_core(
        "Atmospheric IBL",
        IBL_ATMOSPHERIC_PROJECT(),
        false,
    );
    let (name, counts) = entries
        .iter()
        .find(|(name, _)| name == "Atmospheric IBL/project_atmospheric_sky")
        .unwrap();
    eprintln!("{name}: {counts:?}");
    assert_eq!(*counts, [0, 0, 0, 1, 1]);
}

#[test]
fn ibl_bake_entry_points_match_dispatch_and_binding_layouts() {
    let expected: [(&str, &[u32]); 7] = [
        ("project_hdr", &[0, 1]),
        ("project_ldr", &[0, 2, 4]),
        ("project_capture", &[0, 4, 8]),
        ("downsample_radiance", &[0, 3, 4]),
        ("project_diffuse", &[3, 4, 6]),
        ("prefilter_specular", &[0, 3, 4]),
        ("integrate_brdf", &[5]),
    ];
    let module = parse_wgsl(IBL_BAKE()).unwrap();
    let info = validate_wgsl(&module, IBL_BAKE()).unwrap();
    assert_eq!(module.entry_points.len(), expected.len());
    for (name, bindings) in expected {
        let (index, entry) = module
            .entry_points
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.name == name)
            .unwrap();
        assert_eq!(entry.stage, ShaderStage::Compute);
        assert_eq!(entry.workgroup_size, [8, 8, 1]);

        let entry_info = info.get_entry_point(index);
        let mut used: Vec<_> = module
            .global_variables
            .iter()
            .filter(|(handle, _)| !entry_info[*handle].is_empty())
            .filter_map(|(_, global)| global.binding.as_ref())
            .map(|binding| {
                assert_eq!(binding.group, 0);
                binding.binding
            })
            .collect();
        used.sort_unstable();
        assert_eq!(used, bindings, "{name}");
    }
}

#[cfg(not(target_family = "wasm"))]
mod gpu_native {
    use super::*;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn charlie_sheen_lut_stays_below_saturation_at_every_angle_and_roughness() {
        use std::{sync::mpsc, time::Duration};

        use nara_render_core::gpu::GpuContext;

        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let device = gpu.device();
        let lut = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_charlie_test_lut"),
            size: LUT_BYTES,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_charlie_test_readback"),
            size: LUT_BYTES,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let bake = BakePass::new(
            device,
            gpu.pipeline_cache(),
            &bake_shader(device),
            "integrate_brdf",
            IBL_BAKE_INTEGRATE_BRDF_WORKGROUP_SIZE,
        );
        let binding = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_charlie_test_lut"),
            layout: &bake.layout,
            entries: &[buffer_entry(5, &lut)],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&bake.pipeline);
            pass.set_bind_group(0, &binding, &[]);
            pass.dispatch_workgroups(LUT_SIZE.div_ceil(8), LUT_SIZE.div_ceil(8), 1);
        }
        encoder.copy_buffer_to_buffer(&lut, 0, &readback, 0, LUT_BYTES);
        let submission = gpu.queue().submit([encoder.finish()]);
        let (send, receive) = mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
        let timeout = Duration::from_secs(10);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        receive.recv_timeout(timeout).unwrap().unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        let packed: &[[u32; 2]] = bytemuck::cast_slice(&bytes);
        let albedo = |word: u32| (word & 0xffff) as f32 / 65535.0;
        let peak = packed
            .iter()
            .map(|word| albedo(word[1]))
            .fold(0.0, f32::max);
        assert!(peak < 1.0, "Charlie directional albedo saturated the LUT");
        // Check the low-roughness edge as well as the broad lobe against the Smith integral.
        let grazing = albedo(packed[3][1]);
        assert!((0.002..0.004).contains(&grazing), "{grazing}");
        assert!((0.44..0.49).contains(&peak), "{peak}");
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn ibl_retries_an_aborted_bake_and_reuses_linear_ldr_irradiance() {
        use std::{sync::mpsc, time::Duration};

        use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
        use nara_core::Mat3;
        use nara_ecs::{Entity, World};
        use nara_render_core::{
            Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration,
            RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp,
            ViewMapping2d, ViewportRect, build_image_render_frame_packet,
            gpu::{
                GpuContext, GraphResourceKey, RenderInput, RenderPresentationHook, RenderViewPass,
                Renderer, ViewGraph, WgpuNativeWorkStats,
            },
            graph::PassId,
        };

        const REJECT: &str = "test rejects the first recorded IBL bake";
        const ENV_BAKE: GraphResourceKey = GraphResourceKey::new("nara.ibl", "3d.environment_bake");

        struct Probe {
            cache: IblCache,
            image: ImageAsset,
            readback: wgpu::Buffer,
            first_frame: bool,
        }

        impl RenderViewPass for Probe {
            fn begin_frame(
                &mut self,
                _: &nara_ecs::World,
                _: &[&nara_render_core::RenderFramePacket],
            ) {
                self.cache.begin_frame();
            }

            fn abort_frame(&mut self) {
                self.cache.abort_frame();
            }

            fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
                if submitted {
                    self.cache.submitted(frame);
                } else {
                    self.cache.discard(
                        frame.target().logical_id(),
                        Some(frame.presentation_stamp()),
                    );
                }
            }

            fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
                Some(self)
            }

            fn plan(
                &self,
                graph: &mut ViewGraph<'_>,
                _view: &ExtractedView,
            ) -> Result<(), WgpuRenderError> {
                if self.cache.needs_bake(IblSource::Ldr(&self.image)) {
                    let scratch = graph.transient(ENV_BAKE, radiance_descriptor());
                    graph.add_pass(
                        PassId("test.ibl_bake"),
                        nara_render_core::gpu::ViewStepId::new("main"),
                        &[],
                        &[scratch],
                    );
                }
                graph.add_pass(
                    PassId("test.ibl_readback"),
                    nara_render_core::gpu::ViewStepId::new("resolve"),
                    &[],
                    &[],
                );
                Ok(())
            }

            fn record(
                &mut self,
                context: &mut RenderPassContext<'_>,
                _view: &ExtractedView,
                step: nara_render_core::gpu::ViewStepId,
                pass: nara_render_core::gpu::ViewPassResources<'_>,
            ) -> Result<(), WgpuRenderError> {
                let source = IblSource::Ldr(&self.image);
                if step == nara_render_core::gpu::ViewStepId::new("main") {
                    let scratch = pass
                        .write(ENV_BAKE)?
                        .texture
                        .ok_or(WgpuRenderError::DeviceLost)?;
                    return self.cache.bake(
                        context,
                        source,
                        scratch,
                        &HashSet::from([source.key()]),
                    );
                }
                let maps = self.cache.bindings(context, Some(source), true)?;
                if std::mem::take(&mut self.first_frame) {
                    return Err(WgpuRenderError::InvalidTarget(REJECT));
                }
                context.encoder.copy_buffer_to_buffer(
                    &maps.maps.irradiance,
                    0,
                    &self.readback,
                    0,
                    IRRADIANCE_BYTES,
                );
                Ok(())
            }
        }

        impl RenderPresentationHook for Probe {
            fn on_presented(
                &mut self,
                _world: &mut World,
                _frame: &RenderFramePacket,
            ) -> Result<(), WgpuRenderError> {
                Ok(())
            }

            fn on_image_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
                self.cache.submitted(frame);
            }
        }

        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_ibl_test_readback"),
            size: IRRADIANCE_BYTES,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_2D,
                Probe {
                    cache: IblCache::default(),
                    image: ImageAsset::new(
                        ImageExtent::new(2, 1),
                        ImageFormat::Rgba8,
                        ImageColorSpace::Srgb,
                        [128, 128, 255, 0].repeat(2),
                    )
                    .unwrap(),
                    readback: readback.clone(),
                    first_frame: true,
                },
            )
            .unwrap();
        let extent = Extent2d::new(8, 8).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        let world = World::new();
        let input = RenderInput::capture(&world, frame);

        assert!(matches!(
            renderer.render_to_image(&world, &input),
            Err(WgpuRenderError::InvalidTarget(REJECT))
        ));
        let (output, retry) = renderer.render_to_image(&world, &input).unwrap();
        let (send, receive) = mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap()
            });
        let timeout = Duration::from_secs(10);
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(retry.submission),
                timeout: Some(timeout),
            })
            .unwrap();
        receive.recv_timeout(timeout).unwrap().unwrap();
        let bytes = readback.slice(..).get_mapped_range().unwrap();
        let coefficients = bytemuck::cast_slice::<_, [f32; 4]>(&bytes);
        // A constant environment reconstructs the same E / PI at every normal.
        for (&coefficient, expected) in coefficients[0].iter().zip([0.216, 0.216, 1.0, 0.0]) {
            let actual = coefficient / (4.0 * std::f32::consts::PI).sqrt();
            assert!((actual - expected).abs() < 0.002, "{actual} vs {expected}");
        }
        assert!(
            coefficients[1..]
                .iter()
                .flatten()
                .all(|value| value.abs() < 0.002)
        );
        drop(bytes);
        readback.unmap();
        drop(output);

        let (_, warm) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(warm.work, WgpuNativeWorkStats::default());
        renderer.check_errors().unwrap();
    }
}

#[test]
fn sibling_sky_pin_protects_both_irradiance_and_specular_slot_until_batch_end() {
    let world = nara_ecs::World::new();
    let sky =
        AtmosphericEnvironment::new(world.id(), Entity::PLACEHOLDER, &AtmosphericSky3d::sunset());
    let mut cache = IblCache::default();
    let prior = [42; 32];
    Arc::make_mut(&mut cache.published)
        .sky_history
        .insert(sky.camera, prior);
    cache.begin_frame();
    let target = HashSet::from([IblSource::Atmospheric(&sky).key()]);
    assert!(cache.reusable_sky(&sky, &target).is_some());
    cache.batch_keys.insert(CacheKey::Atmospheric(prior));
    assert!(cache.reusable_sky(&sky, &target).is_none());
    cache.abort_frame();
    assert!(cache.reusable_sky(&sky, &target).is_some());
}
