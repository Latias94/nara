use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nara_asset::model::{Material3dAsset, Material3dDescriptor};
use nara_core::{Color, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuRenderError, post_process::HdrSettings},
};
use nara_scene::spatial::{GlobalTransform3d, Transform3d};

use crate::{
    Camera3d, DirectionalLight, Gpu3dPass, Mesh3d, Projection3d, RenderFeature3d,
    RenderFeature3dPrepare, StandardMaterial, geometry,
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_feature_compute_pass_and_shadow_cascades_work_together() {
    const COMPUTE_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read_write> out_color: vec4f;
@compute @workgroup_size(1)
fn main() {
    out_color = vec4f(0.0, 1.0, 0.25, 1.0);
}
"#;

    const DRAW_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read> in_color: vec4f;
@group(0) @binding(1) var shadow_map: texture_depth_2d_array;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4f {
    var pos = array<vec2f, 3>(vec2f(-1.0, -3.0), vec2f(3.0, 1.0), vec2f(-1.0, 1.0));
    return vec4f(pos[idx], 1.0, 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4f {
    let d = textureLoad(shadow_map, vec2i(0, 0), 0, 0);
    let ok = select(0.0, 1.0, d >= 0.0 && d <= 1.0);
    return vec4f(in_color.r, in_color.g * ok, in_color.b * ok, 1.0);
}
"#;

    struct ComputeCsmFeature {
        saw_cascades: Arc<AtomicBool>,
        compute_pipeline: Option<wgpu::ComputePipeline>,
        draw_pipeline: Option<wgpu::RenderPipeline>,
        storage_buf: Option<wgpu::Buffer>,
        draw_bg: Option<wgpu::BindGroup>,
    }

    impl RenderFeature3d for ComputeCsmFeature {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: crate::FeatureFlags::SHADOW_CASCADES,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterTransparent)
            }
        }

        fn prepare(
            &mut self,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let view = board.attachments();
            let cascades = view
                .shadow_cascades
                .expect("expected active CSM cascades on RenderFeature3dView");
            assert!(cascades.matrices.iter().all(|m| m.is_finite()));
            assert!(cascades.splits.x > 0.0 && cascades.splits.y > cascades.splits.x);
            assert!(
                cascades
                    .texel_sizes
                    .iter()
                    .all(|&t| t > 0.0 && t.is_finite())
            );
            assert!(
                cascades
                    .inverse_depth_spans
                    .iter()
                    .all(|&s| s > 0.0 && s.is_finite())
            );
            self.saw_cascades.store(true, Ordering::Relaxed);

            let device = gpu.device();
            if self.storage_buf.is_none() {
                self.storage_buf = Some(gpu.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compute_csm_test_buf"),
                    size: 16,
                    usage: wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                }));
            }
            let buf = self.storage_buf.as_ref().unwrap();

            if self.compute_pipeline.is_none() {
                let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("compute_csm_cs"),
                    source: wgpu::ShaderSource::Wgsl(COMPUTE_WGSL.into()),
                });
                self.compute_pipeline = Some(device.create_compute_pipeline(
                    &wgpu::ComputePipelineDescriptor {
                        label: Some("compute_csm_cs_pipeline"),
                        layout: None,
                        module: &module,
                        entry_point: Some("main"),
                        compilation_options: Default::default(),
                        cache: None,
                    },
                ));
            }
            let cs = self.compute_pipeline.as_ref().unwrap();
            let cs_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("compute_csm_cs_bg"),
                layout: &cs.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                }],
            });
            {
                let mut cpass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("compute_csm_dispatch"),
                    timestamp_writes: None,
                });
                cpass.set_pipeline(cs);
                cpass.set_bind_group(0, &cs_bg, &[]);
                cpass.dispatch_workgroups(1, 1, 1);
            }

            if self.draw_pipeline.is_none() {
                let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("compute_csm_draw"),
                    source: wgpu::ShaderSource::Wgsl(DRAW_WGSL.into()),
                });
                self.draw_pipeline = Some(device.create_render_pipeline(
                    &wgpu::RenderPipelineDescriptor {
                        label: Some("compute_csm_draw_pipeline"),
                        layout: None,
                        vertex: wgpu::VertexState {
                            module: &module,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState::default(),
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format,
                            depth_write_enabled: Some(false),
                            depth_compare: Some(wgpu::CompareFunction::Always),
                            stencil: Default::default(),
                            bias: Default::default(),
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &module,
                            entry_point: Some("fs_main"),
                            compilation_options: Default::default(),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: view.color_format,
                                blend: None,
                                write_mask: wgpu::ColorWrites::ALL,
                            })],
                        }),
                        multiview_mask: None,
                        cache: None,
                    },
                ));
            }
            let dp = self.draw_pipeline.as_ref().unwrap();
            self.draw_bg = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("compute_csm_draw_bg"),
                layout: &dp.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(cascades.shadow_map),
                    },
                ],
            }));
            Ok(())
        }

        fn draw(
            &mut self,
            pass: &mut wgpu::RenderPass<'_>,
            _board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            pass.set_pipeline(self.draw_pipeline.as_ref().unwrap());
            pass.set_bind_group(0, self.draw_bg.as_ref().unwrap(), &[]);
            pass.draw(0..3, 0..1);
            Ok(())
        }

        fn clear_caches(&mut self) {
            self.compute_pipeline = None;
            self.draw_pipeline = None;
            self.storage_buf = None;
            self.draw_bg = None;
        }
    }

    let mut world = World::new();
    let cube = Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap());
    let mat = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor::default()).unwrap(),
    ));
    world.spawn((
        cube,
        mat,
        Transform3d::IDENTITY,
        GlobalTransform3d::IDENTITY,
    ));
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 2.0,
            shadows_enabled: true,
        },
        GlobalTransform3d::from_transform(
            Transform3d::from_translation(Vec3::new(3.0, 6.0, 3.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ),
    ));
    let camera = world
        .spawn((Camera3d::default(), HdrSettings::linear()))
        .id();
    let extent = Extent2d::new(16, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = Projection3d::Perspective {
        fov_y: std::f32::consts::FRAC_PI_4,
        near: 0.1,
        far: Some(50.0),
    };
    let pose = Transform3d::from_translation(Vec3::new(0.0, 2.0, 5.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap()
        .affine()
        .into();
    let mut extracted = ExtractedViews::default();
    extracted.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: projection.view_mapping(pose, viewport).unwrap().into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let saw_cascades = Arc::new(AtomicBool::new(false));
    let mut pass_3d = Gpu3dPass::default();
    pass_3d.register_feature(ComputeCsmFeature {
        saw_cascades: saw_cascades.clone(),
        compute_pipeline: None,
        draw_pipeline: None,
        storage_buf: None,
        draw_bg: None,
    });
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_3d)
        .unwrap();

    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, packet);
    let (output, _) = renderer.render_to_image(&world, &input).unwrap();
    renderer.check_errors().unwrap();
    assert!(saw_cascades.load(Ordering::Relaxed));

    let stride = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("compute_csm_readback"),
        size: u64::from(stride * extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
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
    let px = [mapped[0], mapped[1], mapped[2], mapped[3]];
    drop(mapped);
    readback.unmap();
    assert!(
        px[1] > 200 && px[0] < 10 && px[2] > 100,
        "expected compute-written green-teal pixel with valid CSM sample, got {px:?}"
    );
}
