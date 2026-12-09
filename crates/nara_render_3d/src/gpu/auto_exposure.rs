use bytemuck::{Pod, Zeroable};
use nara_render_core::{
    Extent2d, ExtractedView, ViewportRect,
    gpu::{PooledTextureDescriptor, RenderPassContext, ViewTemporalContext, WgpuRenderError},
};

use crate::AutoExposure3d;

pub(super) const STEP: u8 = 34;
const WORKGROUP: u32 = 8;
const BIN_COUNT: u64 = 64;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    viewport: [u32; 4],
    ev: [f32; 4],
    adaptation: [f32; 4],
    high_percentile: f32,
    history_valid: u32,
    low_light_threshold_ev: f32,
    low_light_bias_ev: f32,
}

impl Params {
    fn new(settings: AutoExposure3d, viewport: ViewportRect, delta: f32) -> Self {
        let finite = |value: f32, fallback| if value.is_finite() { value } else { fallback };
        let defaults = AutoExposure3d::default();
        let min = finite(settings.min_ev, defaults.min_ev).clamp(-20.0, 20.0);
        let max = finite(settings.max_ev, defaults.max_ev).clamp(-20.0, 20.0);
        let low = finite(settings.low_percentile, defaults.low_percentile).clamp(0.0, 1.0);
        let high = finite(settings.high_percentile, defaults.high_percentile).clamp(0.0, 1.0);
        let (low, high) = if low < high {
            (low, high)
        } else {
            (defaults.low_percentile, defaults.high_percentile)
        };
        Self {
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            ev: [
                min.min(max),
                min.max(max),
                finite(settings.exposure_compensation_ev, 0.0).clamp(-20.0, 20.0),
                low,
            ],
            adaptation: [
                finite(settings.adaptation_speed_up, defaults.adaptation_speed_up).max(0.0),
                finite(
                    settings.adaptation_speed_down,
                    defaults.adaptation_speed_down,
                )
                .max(0.0),
                finite(delta, 0.0).clamp(0.0, 0.25),
                0.0,
            ],
            high_percentile: high,
            history_valid: 0,
            low_light_threshold_ev: finite(
                settings.low_light_threshold_ev,
                defaults.low_light_threshold_ev,
            )
            .clamp(-20.0, 20.0),
            low_light_bias_ev: finite(settings.low_light_bias_ev, defaults.low_light_bias_ev)
                .clamp(-20.0, 0.0),
        }
    }
}

pub(super) struct Exposure {
    layout: wgpu::BindGroupLayout,
    build: wgpu::ComputePipeline,
    adapt: wgpu::ComputePipeline,
    histogram: Option<wgpu::Buffer>,
}

impl Exposure {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty,
            count: None,
        };
        let buffer = |ty| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let read_texture = wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_auto_exposure"),
            entries: &[
                entry(0, buffer(wgpu::BufferBindingType::Uniform)),
                entry(
                    1,
                    buffer(wgpu::BufferBindingType::Storage { read_only: false }),
                ),
                entry(2, read_texture),
                entry(3, read_texture),
                entry(
                    4,
                    wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba32Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                ),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_auto_exposure"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_auto_exposure"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::AUTO_EXPOSURE.into()),
        });
        let pipeline = |entry| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        Self {
            layout,
            build: pipeline("build_histogram"),
            adapt: pipeline("adapt_exposure"),
            histogram: None,
        }
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        hdr: &wgpu::TextureView,
        temporal: ViewTemporalContext,
        settings: AutoExposure3d,
    ) -> Result<(), WgpuRenderError> {
        let viewport = view.viewport;
        let descriptor = PooledTextureDescriptor {
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            ..PooledTextureDescriptor::target(
                Extent2d {
                    width: 1,
                    height: 1,
                },
                wgpu::TextureFormat::Rgba32Float,
            )
        };
        let pair = context.acquire_persistent_texture(
            view.id,
            "nara.3d.exposure",
            descriptor,
            temporal.history_reset,
        )?;
        let (previous, current, valid) =
            (pair.prev.cloned(), pair.current.clone(), pair.history_valid);
        let histogram = self.histogram.get_or_insert_with(|| {
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_luminance_histogram"),
                size: BIN_COUNT * 4,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let mut params = Params::new(settings, viewport, temporal.delta_seconds);
        params.history_valid = valid.into();
        let uniform = context.upload_buffer(
            "nara_auto_exposure",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&params),
        )?;
        let binding = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_auto_exposure"),
                layout: &self.layout,
                entries: &[
                    binding(
                        0,
                        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &uniform,
                            offset: 0,
                            size: wgpu::BufferSize::new(size_of::<Params>() as u64),
                        }),
                    ),
                    binding(1, histogram.as_entire_binding()),
                    binding(2, wgpu::BindingResource::TextureView(hdr)),
                    binding(
                        3,
                        wgpu::BindingResource::TextureView(previous.as_ref().unwrap_or(hdr)),
                    ),
                    binding(4, wgpu::BindingResource::TextureView(&current)),
                ],
            });
        context.encoder.clear_buffer(histogram, 0, None);
        for (pipeline, x, y) in [
            (
                &self.build,
                viewport.physical_width.div_ceil(WORKGROUP),
                viewport.physical_height.div_ceil(WORKGROUP),
            ),
            (&self.adapt, 1, 1),
        ] {
            let mut pass = context.encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(x, y, 1);
        }
        context.publish_view_exposure(view.id, current);
        Ok(())
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use std::time::Duration;

    use nara_app::VirtualTime;
    use nara_core::{Color, Mat4};
    use nara_ecs::World;
    use nara_render_core::{
        CapturedRenderTime, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewMapping3d,
        build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer},
    };

    use super::super::{
        Gpu3dPass,
        readback::{read_image, wait_for_submission},
    };
    use crate::{Camera3d, CameraCut3d, Mesh3d, PointLight, StandardMaterial};

    #[test]
    fn low_light_parameters_sanitize_nonfinite_and_extreme_ev_values() {
        use super::{AutoExposure3d, Extent2d, Params, ViewportRect};

        let viewport = ViewportRect::from_extent(Extent2d::new(16, 8).unwrap()).unwrap();
        let defaults = AutoExposure3d::default();
        for value in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
            let params = Params::new(
                AutoExposure3d {
                    low_light_threshold_ev: value,
                    low_light_bias_ev: value,
                    ..defaults
                },
                viewport,
                value,
            );
            assert_eq!(
                params.low_light_threshold_ev,
                defaults.low_light_threshold_ev
            );
            assert_eq!(params.low_light_bias_ev, defaults.low_light_bias_ev);
            assert_eq!(params.adaptation[2], 0.0);
        }
        let params = Params::new(
            AutoExposure3d {
                low_light_threshold_ev: f32::MAX,
                low_light_bias_ev: f32::MIN,
                ..defaults
            },
            viewport,
            1.0,
        );
        assert_eq!(params.low_light_threshold_ev, 20.0);
        assert_eq!(params.low_light_bias_ev, -20.0);
        assert_eq!(params.adaptation[2], 0.25);

        let params = Params::new(
            AutoExposure3d {
                low_light_threshold_ev: f32::MIN,
                low_light_bias_ev: f32::MAX,
                ..defaults
            },
            viewport,
            0.0,
        );
        assert_eq!(params.low_light_threshold_ev, -20.0);
        assert_eq!(params.low_light_bias_ev, 0.0);
    }

    #[test]
    #[ignore = "requires native Vulkan WGPU"]
    fn camera_relative_sub_ulp_triangle_preserves_coverage_depth_and_lighting() {
        use nara_asset::model::{
            Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, MeshTopology,
        };
        use nara_core::Vec3;
        use nara_ecs::Schedule;
        use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};
        use std::sync::Arc;

        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Vulkan);
        let mut renderer = Renderer::new(gpu);
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
            .unwrap();
        let mesh = Arc::new(
            MeshAsset::from_streams(
                vec![
                    Vec3::new(-0.0035, -0.0035, 0.0),
                    Vec3::new(0.0035, -0.0035, 0.0),
                    Vec3::new(0.0, 0.0035, 0.0),
                ],
                Indices::U16(vec![0, 1, 2]),
                MeshAttributes::default(),
                MeshTopology::TriangleList,
                Vec::new(),
            )
            .unwrap(),
        );
        let material = |base_color| {
            StandardMaterial(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color,
                    roughness: 1.0,
                    double_sided: true,
                    ..Default::default()
                })
                .unwrap(),
            ))
        };
        let image = RenderImage2d::allocate_handle().unwrap();
        let extent = super::Extent2d::new(256, 256).unwrap();
        let viewport = super::ViewportRect::from_extent(extent).unwrap();
        let image_packet = RenderImagePacket::new(image, extent).unwrap();
        let camera = Camera3d::default();
        let mut render = |origin: Vec3, lateral: f32| {
            let mut world = World::new();
            world.insert_resource(nara_render_core::gpu::post_process::HdrSettings::default());
            register_spatial_3d(&mut world);
            let camera_position = origin + Vec3::X * lateral;
            let camera_entity = world
                .spawn((camera, Transform3d::from_translation(camera_position)))
                .id();
            for (depth, color) in [
                (0.25, Color::rgb(0.65, 0.015, 0.005)),
                (0.28125, Color::rgb(0.01, 0.7, 0.02)),
            ] {
                world.spawn((
                    Mesh3d(Arc::clone(&mesh)),
                    material(color),
                    Transform3d::from_translation(origin - Vec3::Z * depth),
                ));
            }
            world.spawn((
                PointLight {
                    intensity: 0.1,
                    range: 1.0,
                    ..Default::default()
                },
                Transform3d::from_translation(origin + Vec3::new(0.03125, 0.0625, -0.125)),
            ));
            let mut schedule = Schedule::default();
            schedule.add_systems(propagate_spatial_3d);
            schedule.run(&mut world);
            let mut views = ExtractedViews::default();
            views.push(super::ExtractedView {
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity,
                target: RenderTarget::Image(image),
                order: 0,
                viewport,
                mapping: camera
                    .view_mapping(Mat4::from_translation(camera_position), viewport)
                    .unwrap()
                    .into(),
                load: ViewLoadOp::Clear(Color::BLACK),
            });
            let source = RenderFrameSourceGeneration::try_acquire().unwrap();
            let packet = build_image_render_frame_packet(source, 1, &views, image_packet)
                .unwrap()
                .unwrap();
            let (output, report) = renderer
                .render_to_image(&world, &RenderInput::capture(&world, packet))
                .unwrap();
            wait_for_submission(renderer.context(), report.submission);
            read_image(renderer.context(), &output)
        };
        let far = Vec3::new(100_000.0, 0.0, 100_000.0);
        let baseline = render(Vec3::ZERO, 0.0);
        let translated = render(far, 0.0);
        let center = baseline[128 * 256 + 128];
        assert!(
            center[0] > 30 && center[0] > center[1] * 2,
            "front triangle: {center:?}"
        );
        assert!(baseline.iter().filter(|pixel| pixel[0] > 30).count() > 8);
        assert_eq!(translated, baseline);
        let shifted = render(Vec3::ZERO, 0.0078125);
        assert_ne!(shifted, baseline);
        assert_eq!(render(far, 0.0078125), shifted);
    }

    #[test]
    #[ignore = "requires native Vulkan WGPU"]
    fn histogram_adapts_and_snaps_in_hdr_composite_without_steady_state_allocations() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let mut renderer = Renderer::new(gpu);
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
            .unwrap();
        let mut world = World::new();
        let camera = world
            .spawn((Camera3d::default(), super::AutoExposure3d::default()))
            .id();
        let image = RenderImage2d::allocate_handle().unwrap();
        let extent = super::Extent2d::new(16, 8).unwrap();
        let viewport = super::ViewportRect::from_extent(extent).unwrap();
        let image_packet = RenderImagePacket::new(image, extent).unwrap();
        let id = RenderViewId::try_acquire().unwrap();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut frames = 0;
        let mut render = |world: &World, luminance| {
            frames += 1;
            let mut candidate = vec![super::ExtractedView {
                id,
                camera_entity: camera,
                target: RenderTarget::Image(image),
                order: 0,
                viewport,
                mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
                load: ViewLoadOp::Clear(Color::rgb(luminance, luminance, luminance)),
            }];
            let mut views = ExtractedViews::default();
            views.replace(
                &mut candidate,
                None,
                &Default::default(),
                CapturedRenderTime::new(
                    Default::default(),
                    VirtualTime {
                        delta: Duration::from_millis(250),
                        elapsed: Duration::from_millis(250 * frames),
                        frame: frames,
                    },
                    Default::default(),
                    Default::default(),
                ),
            );
            let packet = build_image_render_frame_packet(source, frames, &views, image_packet)
                .unwrap()
                .unwrap();
            let (output, report) = renderer
                .render_to_image(world, &RenderInput::capture(world, packet))
                .unwrap();
            wait_for_submission(renderer.context(), report.submission);
            let pixels = read_image(renderer.context(), &output);
            (pixels[0][0], report.work)
        };
        let (dark_snap, _) = render(&world, 0.02);
        let (bright_start, _) = render(&world, 0.5);
        let mut bright_end = bright_start;
        for _ in 0..12 {
            let (pixel, _) = render(&world, 0.5);
            bright_end = pixel;
        }
        assert!(
            bright_end + 10 < bright_start,
            "{bright_start} -> {bright_end}"
        );
        let (dark_start, _) = render(&world, 0.02);
        let mut dark_end = dark_start;
        for _ in 0..12 {
            let (pixel, work) = render(&world, 0.02);
            assert_eq!(work.created_buffer_calls, 0);
            assert_eq!(work.created_texture_calls, 0);
            dark_end = pixel;
        }
        assert!(dark_end > dark_start + 10, "{dark_start} -> {dark_end}");
        world.entity_mut(camera).insert(CameraCut3d::default());
        let (dark_reset, _) = render(&world, 0.02);
        assert_eq!(dark_reset, dark_snap);
        world.entity_mut(camera).remove::<super::AutoExposure3d>();
        let (neutral, _) = render(&world, 0.02);
        assert!(neutral < dark_reset);
    }
}
