use std::{f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MeshAsset, MeshAttributes, VertexSkin,
};
use nara_core::{Color, Mat4, Vec3, Vec4};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, RenderPass, RenderPassContext, Renderer, WgpuRenderError,
        post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{
    Camera3d, DirectionalLight, Gpu3dPass, Material3d, Material3dOptions, MaterialLayoutTier,
    Mesh3d, PointLight, Projection3d, SkinnedMesh, SpotLight, StandardMaterial,
};

use super::{DEPTH_FORMAT, MsaaSamples};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn prepass_matches_skinned_mask_coverage_and_resolves_ordered_transparency() {
    let mut world = World::new();
    add_quad(&mut world, 0.6, MaterialAlphaMode::Blend, Vec3::ONE);
    add_quad(&mut world, -0.2, MaterialAlphaMode::Blend, Vec3::Y);
    add_quad(
        &mut world,
        0.8,
        MaterialAlphaMode::Mask { cutoff: 0.5 },
        Vec3::Y,
    );
    add_quad(&mut world, 0.4, MaterialAlphaMode::Blend, Vec3::X);
    add_quad(&mut world, 0.0, MaterialAlphaMode::Opaque, Vec3::Z);

    let extent = Extent2d::new(32, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let camera = world
        .spawn((Camera3d::default(), HdrSettings::linear()))
        .id();
    let prior_camera = world
        .spawn((Camera3d::default(), HdrSettings::linear()))
        .id();
    let projection = Projection3d::Orthographic {
        viewport_height: 2.0,
        near: 0.1,
        far: 10.0,
    };
    let viewport = ViewportRect::new(8, 0, 16, 16).unwrap();
    let full_raster = ViewportRect::from_extent(extent).unwrap();
    let prior = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: prior_camera,
        target,
        order: -1,
        viewport: full_raster,
        mapping: projection
            .view_mapping(Mat4::from_translation(Vec3::Z * -2.0), full_raster)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::rgb(1.0, 1.0, 0.0)),
    };
    let view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target,
        order: 0,
        viewport,
        mapping: projection
            .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Load,
    };
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    println!(
        "3D prepass readback on {:?}",
        gpu.adapter().get_info().backend
    );
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::ThreeD,
            PassId("test.3d_depth_overlay"),
            DepthOverlay {
                view: view.id,
                pipeline: None,
            },
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let stride = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_3d_prepass_readback"),
        size: u64::from(stride * extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let cases = [
        (MsaaSamples::Off, ViewLoadOp::Load, [255, 255, 0, 255]),
        (MsaaSamples::X4, ViewLoadOp::Clear(Color::WHITE), [255; 4]),
        (MsaaSamples::X4, ViewLoadOp::Load, [255, 255, 0, 255]),
        (MsaaSamples::X4, ViewLoadOp::Load, [255, 255, 0, 255]),
    ];
    for (index, (samples, load, outside)) in cases.into_iter().enumerate() {
        if index == 1 {
            world.spawn((
                DirectionalLight {
                    shadows_enabled: true,
                    ..Default::default()
                },
                GlobalTransform3d::IDENTITY,
            ));
            world.spawn((
                PointLight {
                    shadows_enabled: true,
                    ..Default::default()
                },
                GlobalTransform3d::IDENTITY,
            ));
            world.spawn((
                PointLight {
                    range: f32::MIN_POSITIVE * 0.5,
                    shadows_enabled: true,
                    ..Default::default()
                },
                GlobalTransform3d::IDENTITY,
            ));
            for outer_angle in [0.0, FRAC_PI_2] {
                world.spawn((
                    SpotLight {
                        inner_angle: 0.0,
                        outer_angle,
                        shadows_enabled: true,
                        ..Default::default()
                    },
                    GlobalTransform3d::IDENTITY,
                ));
            }
        }
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        let mut views = ExtractedViews::default();
        views.push(prior);
        views.push(ExtractedView { load, ..view });
        let frame = build_image_render_frame_packet(generation, index as u64, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(&world, frame);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 5);
        if index == cases.len() - 1 {
            assert_eq!(report.work.created_texture_calls, 0);
            assert_eq!(report.work.created_buffer_calls, 0);
        }
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            output.native_texture().unwrap().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(stride),
                    ..Default::default()
                },
            },
            wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
        );
        let submission = gpu.queue().submit([encoder.finish()]);
        let (mapped, received) = std::sync::mpsc::channel();
        let bytes = readback.slice(..);
        bytes.map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
        let timeout = Duration::from_secs(10);
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        received.recv_timeout(timeout).unwrap().unwrap();
        let read = bytes.get_mapped_range().unwrap();
        let pixel = |x: usize, y: usize| &read[(stride as usize * y + x * 4)..][..4];
        assert_eq!(pixel(0, 7), outside, "{samples:?}, {load:?}");
        assert_eq!(pixel(20, 7), [0, 255, 0, 255], "{samples:?}, {load:?}");
        assert_eq!(pixel(11, 4), [255, 0, 255, 255], "{samples:?}, {load:?}");
        assert_eq!(pixel(20, 4), [0, 255, 0, 255], "{samples:?}, {load:?}");
        let left = pixel(11, 7);
        assert!(
            left.iter()
                .zip([225, 188, 225, 255])
                .all(|(&actual, expected)| actual.abs_diff(expected) <= 3),
            "{samples:?}, {load:?}: {left:?}",
        );
        drop(read);
        readback.unmap();
    }
    renderer.check_errors().unwrap();
}

struct DepthOverlay {
    view: RenderViewId,
    pipeline: Option<wgpu::RenderPipeline>,
}

impl RenderPass for DepthOverlay {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let view = *context
            .active_view()
            .expect("graph scheduled a view overlay");
        let depth = context
            .view_depth()
            .expect("3D view supplies overlay depth");
        assert_eq!(depth.view.texture().sample_count(), 1);
        assert_eq!(depth.format, DEPTH_FORMAT);
        assert_eq!(depth.extent, context.target.extent);
        if view.id != self.view {
            return Ok(());
        }
        let pipeline = self.pipeline.get_or_insert_with(|| {
            let shader = context.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(
                    r#"
                    @vertex fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
                        let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
                        return vec4f(positions[index], 0.85, 1.0);
                    }
                    @fragment fn fs() -> @location(0) vec4f {
                        return vec4f(1.0, 0.0, 1.0, 1.0);
                    }
                    "#.into(),
                ),
            });
            context.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: context.target.format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        });
        let mut pass = context
            .begin_color_pass_with_view_depth("3D prepass depth probe", wgpu::LoadOp::Load)
            .expect("overlay depth is read-only");
        pass.set_scissor_rect(view.viewport.physical_x, 4, view.viewport.physical_width, 1);
        pass.set_pipeline(pipeline);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

fn add_quad(world: &mut World, depth: f32, alpha: MaterialAlphaMode, color: Vec3) {
    let masked = matches!(alpha, MaterialAlphaMode::Mask { .. });
    let offset = if masked { Vec3::NEG_X } else { Vec3::ZERO };
    let mesh = MeshAsset::new(
        [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
            .map(|(x, y)| Vec3::new(x, y, depth) + offset)
            .to_vec(),
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            colors: masked.then(|| vec![Vec4::ZERO, Vec4::ONE, Vec4::ONE, Vec4::ZERO]),
            skin: masked.then(|| {
                vec![
                    VertexSkin {
                        joints: [0; 4],
                        weights: [1.0, 0.0, 0.0, 0.0]
                    };
                    4
                ]
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let material = Material3dAsset::new(Material3dDescriptor {
        use_vertex_colors: masked,
        alpha_mode: if masked {
            MaterialAlphaMode::Mask { cutoff: 0.0 }
        } else {
            alpha
        },
        base_color: Color::rgba(
            1.0,
            1.0,
            1.0,
            if alpha == MaterialAlphaMode::Blend {
                0.5
            } else {
                1.0
            },
        ),
        ..Default::default()
    })
    .unwrap();
    let [red, green, blue] = color.to_array();
    let lighting = format!(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f {{ return vec3f({red:.1}, {green:.1}, {blue:.1}); }}"
    );
    let shader = if let MaterialAlphaMode::Mask { cutoff } = alpha {
        let hooks = r#"
struct MaterialParameters { cutoff: f32 }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(material_storage[0].xyz,
        input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,
        input.roughness, input.ao, input.emissive, material_parameters.cutoff);
}
"#;
        let mut shader = Material3d::from_wgsl_with_options(
            &format!("{hooks}{lighting}"),
            Material3dOptions {
                tier: MaterialLayoutTier::LeanPbr,
                vertex_bounds_padding: 0.5,
                ..Default::default()
            },
        )
        .unwrap();
        shader
            .set_uniform_bytes(cutoff.to_le_bytes().to_vec())
            .unwrap();
        shader
            .set_storage_bytes(bytemuck::cast_slice(&[0.5f32, 0.0, 0.0, 0.0]).to_vec())
            .unwrap();
        shader
    } else {
        Material3d::from_wgsl(&lighting).unwrap()
    };
    let mut entity = world.spawn((
        Mesh3d(Arc::new(mesh)),
        StandardMaterial(Arc::new(material)),
        shader,
        GlobalTransform3d::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    if masked {
        entity.insert(SkinnedMesh::new(vec![Mat4::from_translation(Vec3::X * 0.5)]).unwrap());
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_x4_clear_viewport_preserves_quadrants_and_supplies_feature_snapshots() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nara_render_core::NormalizedViewport;

    use crate::{RenderFeature3d, RenderFeature3dPrepare};

    struct ProbeFeature {
        seen_color: Arc<AtomicUsize>,
        seen_depth: Arc<AtomicUsize>,
    }

    impl RenderFeature3d for ProbeFeature {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: crate::FeatureFlags::SCENE_COLOR | crate::FeatureFlags::OPAQUE_DEPTH,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterTransparent)
            }
        }

        fn prepare(
            &mut self,
            _frame: &crate::ViewFrameContext3d,
            _gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut crate::ViewBlackboard<'_, '_>,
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
            _frame: &crate::ViewFrameContext3d,
            _pass: &mut wgpu::RenderPass<'_>,
            _board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let mut world = World::new();
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let projection = Projection3d::Orthographic {
        viewport_height: 4.0,
        near: 0.1,
        far: 10.0,
    };
    let quad_colors = [
        (Color::rgb(1.0, 0.0, 0.0), [255u8, 0, 0, 255]),
        (Color::rgb(0.0, 1.0, 0.0), [0, 255, 0, 255]),
        (Color::rgb(0.0, 0.0, 1.0), [0, 0, 255, 255]),
        (Color::rgb(1.0, 1.0, 0.0), [255, 255, 0, 255]),
    ];

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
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
                    Camera3d {
                        msaa: samples,
                        ..Default::default()
                    },
                    HdrSettings::linear(),
                ))
                .id();
            let viewport = NormalizedViewport::quadrant(index as u32)
                .unwrap()
                .resolve(extent)
                .unwrap();
            extracted.push(ExtractedView {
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_feature_compute_pass_and_shadow_cascades_work_together() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use nara_scene::spatial::Transform3d;

    use crate::{
        DirectionalLight, Mesh3d, RenderFeature3d, RenderFeature3dPrepare, StandardMaterial,
        geometry,
    };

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
            _frame: &crate::ViewFrameContext3d,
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
            _frame: &crate::ViewFrameContext3d,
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
    let cube = Mesh3d(geometry::cuboid(Vec3::ONE).unwrap());
    let mat = StandardMaterial(Arc::new(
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
            Transform3d::looking_at(Vec3::new(3.0, 6.0, 3.0), Vec3::ZERO, Vec3::Y).unwrap(),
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
    let pose = Transform3d::looking_at(Vec3::new(0.0, 2.0, 5.0), Vec3::ZERO, Vec3::Y)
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
