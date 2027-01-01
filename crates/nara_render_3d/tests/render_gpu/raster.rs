use nara_core::{Color, Mat4, Vec3};
use nara_ecs::World;
use nara_render_3d::{Camera, CameraProjection, Gpu3dPass, MsaaSamples};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, build_image_render_frame_packet,
    gpu::{RenderInput, Renderer, WgpuRenderError, post_process::HdrSettings},
};
use std::sync::Arc;
#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_x4_clear_viewport_preserves_quadrants_and_supplies_feature_snapshots() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nara_render_core::NormalizedViewport;

    use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare};

    struct ProbeFeature {
        seen_color: Arc<AtomicUsize>,
        seen_depth: Arc<AtomicUsize>,
    }

    impl RenderFeature3d for ProbeFeature {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                flags: nara_render_3d::FeatureFlags::SCENE_COLOR
                    | nara_render_3d::FeatureFlags::OPAQUE_DEPTH,
                ..nara_render_3d::FeatureDescriptor::new(
                    nara_render_3d::RenderFeature3dStage::AfterTransparent,
                )
            }
        }

        fn prepare(
            &mut self,
            _gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let view = board.attachments();
            if view.opaque_scene_color.is_some() {
                self.seen_color.fetch_add(1, Ordering::Relaxed);
            }
            if view.opaque_depth.is_some() {
                self.seen_depth.fetch_add(1, Ordering::Relaxed);
            }
            assert!(view.scene_color_bounds.x < view.scene_color_bounds.z);
            assert!(view.scene_color_bounds.y < view.scene_color_bounds.w);
            Ok(())
        }

        fn draw(
            &mut self,
            _pass: &mut wgpu::RenderPass<'_>,
            _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let mut world = World::new();
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 4.0,
        near: 0.1,
        far: 10.0,
    };
    let quad_colors = [
        (Color::rgb(1.0, 0.0, 0.0), [255u8, 0, 0, 255]),
        (Color::rgb(0.0, 1.0, 0.0), [0, 255, 0, 255]),
        (Color::rgb(0.0, 0.0, 1.0), [0, 0, 255, 255]),
        (Color::rgb(1.0, 1.0, 0.0), [255, 255, 0, 255]),
    ];

    let gpu = crate::request_gpu();
    let seen_color = Arc::new(AtomicUsize::new(0));
    let seen_depth = Arc::new(AtomicUsize::new(0));
    let mut pass_3d = Gpu3dPass::default();
    pass_3d.register_feature(ProbeFeature {
        seen_color: seen_color.clone(),
        seen_depth: seen_depth.clone(),
    });
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_3d)
        .unwrap();

    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let stride = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_3d_split_x4_readback"),
        size: u64::from(stride * extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        seen_color.store(0, Ordering::Relaxed);
        seen_depth.store(0, Ordering::Relaxed);
        let mut extracted = ExtractedViews::default();
        for (index, &(clear, _)) in quad_colors.iter().enumerate() {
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
                    HdrSettings::linear(),
                ))
                .id();
            let viewport = NormalizedViewport::quadrant(index as u32)
                .unwrap()
                .resolve(extent)
                .unwrap();
            extracted.push(ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: camera,
                target,
                order: index as i32,
                viewport,
                mapping: projection
                    .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
                    .unwrap()
                    .into(),
                load: ViewLoadOp::ClearViewport(clear),
            });
        }
        let packet = build_image_render_frame_packet(
            generation,
            u64::from(samples == MsaaSamples::X4),
            &extracted,
            image,
        )
        .unwrap()
        .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(seen_color.load(Ordering::Relaxed), 4);
        assert_eq!(seen_depth.load(Ordering::Relaxed), 4);

        let mut encoder = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            output.native_texture().unwrap().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(extent.height),
                },
            },
            wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue().submit([encoder.finish()]);
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        rx.recv().unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let sample = |x: u32, y: u32| {
            let off = (y * stride + x * 4) as usize;
            [
                mapped[off],
                mapped[off + 1],
                mapped[off + 2],
                mapped[off + 3],
            ]
        };
        assert_eq!(sample(4, 4), quad_colors[0].1, "quadrant 0 ({samples:?})");
        assert_eq!(sample(24, 4), quad_colors[1].1, "quadrant 1 ({samples:?})");
        assert_eq!(sample(4, 24), quad_colors[2].1, "quadrant 2 ({samples:?})");
        assert_eq!(sample(24, 24), quad_colors[3].1, "quadrant 3 ({samples:?})");
        drop(mapped);
        readback.unmap();
    }
}
