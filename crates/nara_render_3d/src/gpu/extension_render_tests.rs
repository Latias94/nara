use std::sync::Arc;

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MeshAsset, MeshAttributes,
    ShadingModel3d,
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFramePacket, RenderFramePacketError, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GraphPass, PostProcessPass, PostProcessStage, RenderInput, RenderPassContext,
        RenderReport, Renderer, WgpuRenderError, begin_color_pass,
        post_process::{HdrSettings, SelectionOutline},
    },
    graph::PassId,
};
use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};

use crate::{
    BaseColorRenderImage, Camera3d, CameraShading3d, Gpu3dPass, Mesh3d, MsaaSamples, Outline3d,
    Projection3d, Render3dShared, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    RenderFeature3dView, StandardMaterial, vfx::Billboard3d,
};

use super::readback::{ImageReadback, wait_for_submission};

mod audit;
mod binding_limits;
mod hook_coverage;
mod lod_render_tests;
mod pso;
mod scale;
mod scene_color;

const SAMPLE_MODES: [MsaaSamples; 2] = [MsaaSamples::Off, MsaaSamples::X4];
const ORTHOGRAPHIC: Projection3d = Projection3d::Orthographic {
    viewport_height: 2.0,
    near: 0.0,
    far: 8.0,
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_depth_and_normals_read_back_across_mixed_sample_views() {
    let gpu = request_gpu();
    let image = image_target(96, 40);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let tilt = Quat::from_rotation_y(0.35) * Quat::from_rotation_x(0.28);
    let plane_center = Vec3::new(0.0, 0.0, -3.0);
    let world_normal = tilt * Vec3::Z;
    world.spawn((
        quad(Vec2::splat(0.85)),
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
        Transform3d {
            rotation: tilt,
            translation: plane_center,
            ..Default::default()
        },
    ));
    let roll = Quat::from_rotation_z(0.9);
    let perspective = Projection3d::Perspective {
        fov_y: 1.0,
        near: 0.7,
        far: None,
    };
    let [left, right, empty] = [
        (4, Mat4::IDENTITY, perspective),
        (36, Mat4::from_quat(roll), ORTHOGRAPHIC),
        (68, Mat4::from_translation(Vec3::X * 16.0), ORTHOGRAPHIC),
    ]
    .map(|(x, pose, projection)| {
        let camera = world.spawn(Camera3d::default()).id();
        let viewport = ViewportRect::new(x, 4, 24, 32).unwrap();
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            RenderTarget::Image(image.image()),
            viewport,
            projection.view_mapping(pose, viewport).unwrap(),
            x as i32,
            (x == 4).then_some(Color::BLACK),
        )
    });
    propagate_scene(&mut world);
    let packet = single_target(image, [left, right, empty]);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    register_probe(&mut renderer);

    for (left_samples, right_samples) in [
        (MsaaSamples::Off, MsaaSamples::X4),
        (MsaaSamples::X4, MsaaSamples::Off),
    ] {
        for (view, samples) in [
            (left, left_samples),
            (right, right_samples),
            (empty, MsaaSamples::X4),
        ] {
            world.get_mut::<Camera3d>(view.camera_entity).unwrap().msaa = samples;
        }
        let input = RenderInput::capture(&world, packet.clone());
        for frame in 0..10 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            if frame >= 2 {
                assert_allocation_free(&report);
            }
            let pixels = readback.read(&gpu, &output);
            let pixel = |x, y| raster_pixel(&pixels, image.extent(), x, y);
            for (view, expected_normal) in
                [(left, world_normal), (right, roll.inverse() * world_normal)]
            {
                let x = view.viewport.physical_x + 12;
                let ray = view
                    .viewport_to_ray(Vec2::new(x as f32 + 0.5, 20.5))
                    .unwrap();
                let point = ray.origin()
                    + ray.direction()
                        * (world_normal.dot(plane_center - ray.origin())
                            / world_normal.dot(ray.direction()));
                let depth = view.world_to_viewport_3d(point).unwrap().z;
                assert_srgb(pixel(x, 20), Vec3::new(depth, 1.0, 0.0), 4);
                assert_srgb(pixel(x, 21), expected_normal * 0.5 + Vec3::splat(0.5), 4);
            }
            for x in [1, 32, 80] {
                assert_eq!(pixel(x, 20), [0, 0, 0, 255]);
                assert_eq!(pixel(x, 21), [0, 0, 0, 255]);
            }
        }
    }

    // A full clear before the second viewport also retires the preceding view's data.
    let clearing = single_target(
        image,
        [
            left,
            ExtractedView {
                load: nara_render_core::ViewLoadOp::Clear(Color::BLACK),
                ..right
            },
        ],
    );
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, clearing))
        .unwrap();
    let pixels = readback.read(&gpu, &output);
    assert_eq!(
        raster_pixel(&pixels, image.extent(), 16, 20),
        [0, 0, 0, 255]
    );
    assert_eq!(raster_pixel(&pixels, image.extent(), 48, 20)[1], 255);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn no_shared_transient_for_unrequested_depth_and_normals() {
    let gpu = request_gpu();
    let image = image_target(32, 32);
    let mut world = scene_world();
    spawn_quad(
        &mut world,
        Vec2::splat(0.9),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
    );
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let view = full_view(image, camera, Mat4::IDENTITY);
    let input = RenderInput::capture(&world, single_target(image, [view]));
    for mode in [crate::GpuDrivenMode::CpuDirect, crate::GpuDrivenMode::Auto] {
        world.insert_resource(crate::GpuDrivenConfig::new(mode));
        for samples in SAMPLE_MODES {
            world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
            let mut renderer = renderer(&gpu, Gpu3dPass::default());
            for frame in 0..10 {
                let (output, report) = renderer.render_to_image(&world, &input).unwrap();
                // Output, HDR color, depth prepass, and (at 4×) multisampled color.
                assert_eq!(
                    renderer.texture_cache_stats().created,
                    3 + u64::from(samples == MsaaSamples::X4)
                );
                assert_no_shared_transient(&report, input.packet().target(), mode, frame);
                if frame >= 2 {
                    assert_allocation_free(&report);
                }
                drop(output);
                wait_for_submission(&gpu, report.submission);
            }
            renderer.check_errors().unwrap();
        }
    }
}

fn assert_no_shared_transient(
    report: &RenderReport,
    target: nara_render_core::RenderFrameTarget,
    mode: crate::GpuDrivenMode,
    frame: usize,
) {
    let direct = [
        PassId("3d.depth_prepass"),
        PassId("3d.opaque_sky"),
        PassId("nara.composite"),
    ];
    let indirect = [
        PassId("3d.cull_main"),
        PassId("3d.depth_prepass"),
        PassId("3d.hiz_pass_one"),
        PassId("3d.cull_recover"),
        PassId("3d.depth_recover"),
        PassId("3d.hiz_history"),
        PassId("3d.opaque_sky"),
        PassId("nara.composite"),
    ];
    assert!(report.shared_outputs(target).is_empty());
    let auto = mode == crate::GpuDrivenMode::Auto;
    assert_eq!(
        report.pass_ids(target),
        if auto {
            indirect.as_slice()
        } else {
            direct.as_slice()
        }
    );
    assert_eq!(
        report.draw_calls(target),
        3 + usize::from(auto && frame > 0)
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_features_write_color_and_depth_before_and_after_transparent_vfx() {
    let gpu = request_gpu();
    let image = image_target(48, 32);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    spawn_quad(
        &mut world,
        Vec2::new(1.4, 0.95),
        Vec3::NEG_Z * 6.0,
        unlit(Color::rgb(0.0, 0.0, 1.0), MaterialAlphaMode::Opaque),
    );
    spawn_quad(
        &mut world,
        Vec2::new(1.4, 0.95),
        Vec3::NEG_Z * 4.0,
        unlit(Color::rgb(0.0, 1.0, 0.0), MaterialAlphaMode::Blend),
    );
    world.spawn((
        Billboard3d {
            size: Vec2::new(2.2, 0.6),
            color: Color::rgb(0.0, 1.0, 1.0),
            ..Default::default()
        },
        Transform3d::from_translation(Vec3::new(0.0, 0.57, -3.0)),
    ));
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let view = full_view(image, camera, Mat4::IDENTITY);
    let input = RenderInput::capture(&world, single_target(image, [view]));
    let raw = RenderInput::capture(
        &world,
        single_target(
            image.with_post_process_mode(PostProcessMode::Disabled),
            [view],
        ),
    );
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
        .unwrap();
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        FeatureQuad::new([-0.85, -0.9, 0.0, 0.9], 0.75, Vec3::X),
    );
    for (depth, color) in [(0.6, Vec3::new(1.0, 1.0, 0.0)), (0.55, Vec3::Z)] {
        pass.register_feature(
            RenderFeature3dStage::AfterTransparent,
            FeatureQuad::new([-0.85, 0.38, 0.85, 0.6], depth, color),
        );
    }
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        for frame in 0..10 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            if frame >= 2 {
                assert_allocation_free(&report);
            }
            let pixels = readback.read(&gpu, &output);
            let pixel = |x, y| raster_pixel(&pixels, image.extent(), x, y);
            assert_eq!(
                pixel(16, 16),
                [255, 0, 0, 255],
                "feature occludes transparent mesh"
            );
            assert_eq!(
                pixel(32, 16),
                [0, 255, 0, 255],
                "transparent mesh outside feature"
            );
            assert_eq!(
                pixel(16, 8),
                [255, 0, 0, 255],
                "opaque feature depth occludes VFX and late feature"
            );
            assert_eq!(
                pixel(32, 8),
                [255, 255, 0, 255],
                "late feature draws after VFX and writes depth"
            );
            assert_eq!(
                pixel(32, 5),
                [0, 255, 255, 255],
                "VFX outside the late feature"
            );
        }
    }
    register_probe(&mut renderer);
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        for (x, y, depth) in [(16, 16, 0.75), (32, 8, 0.6), (32, 16, 0.25)] {
            assert_srgb(
                raster_pixel(&pixels, image.extent(), x, y),
                Vec3::new(depth, 1.0, 0.0),
                2,
            );
        }
        let (output, _) = renderer.render_to_image(&world, &raw).unwrap();
        let pixels = readback.read(&gpu, &output);
        assert_eq!(
            raster_pixel(&pixels, image.extent(), 16, 16),
            [255, 0, 0, 255]
        );
        assert_eq!(
            raster_pixel(&pixels, image.extent(), 32, 8),
            [255, 255, 0, 255]
        );
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn material_rtt_samples_live_pixels_and_rejects_target_feedback() {
    let gpu = request_gpu();
    let (producer, consumer) = (image_target(48, 32), image_target(48, 32));
    let readback = ImageReadback::new(&gpu, producer.extent());
    let mut world = scene_world();
    let producer_position = Vec3::X * 10.0;
    let foreground = spawn_quad(
        &mut world,
        Vec2::new(0.62, 0.95),
        producer_position + Vec3::new(-0.67, 0.0, -3.0),
        StandardMaterial::default(),
    );
    spawn_quad(
        &mut world,
        Vec2::new(0.62, 0.95),
        producer_position + Vec3::new(0.67, 0.0, -3.0),
        unlit(Color::rgb(0.0, 0.0, 1.0), MaterialAlphaMode::Opaque),
    );
    let screen = world
        .spawn((
            quad(Vec2::new(1.5, 1.0)),
            Transform3d::from_translation(Vec3::NEG_Z * 3.0),
            unlit(Color::WHITE, MaterialAlphaMode::Mask { cutoff: 0.5 })
                .with_base_color_render_image(producer.image()),
        ))
        .id();
    let mut views = ExtractedViews::default();
    let local = world
        .spawn(Camera3d {
            msaa: MsaaSamples::X4,
            ..Default::default()
        })
        .id();
    let remote = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    views.push(full_view(consumer, local, Mat4::IDENTITY));
    views.push(full_view(
        producer,
        remote,
        Mat4::from_translation(producer_position),
    ));
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let colors = [
        (Color::rgb(0.25, 1.0, 0.0), Vec3::new(0.25, 1.0, 0.0)),
        (Color::rgb(1.0, 0.0, 0.35), Vec3::new(1.0, 0.0, 0.35)),
    ];
    let build = |frame| {
        let mut builder = RenderFrameBuilder::new(generation, frame, &views);
        builder.add_image(consumer);
        builder.add_image(producer);
        builder.build().unwrap()
    };
    for frame in 0..10 {
        let (color, expected) = colors[frame as usize % colors.len()];
        world
            .entity_mut(foreground)
            .insert(unlit(color, MaterialAlphaMode::Opaque));
        let frame_packet = build(frame);
        assert_eq!(
            frame_packet.packets()[0].target().logical_id(),
            RenderTarget::Image(consumer.image())
        );
        let rendered = renderer.render_frame(&world, &frame_packet, &[]).unwrap();
        let slots = if frame == 0 { 3 } else { 0 };
        assert_eq!(rendered.report.work.dirty_draw_slots, slots);
        assert_eq!(
            rendered.report.work.draw_data_uploaded_bytes,
            slots as u64 * 160
        );
        if frame >= 2 {
            assert_allocation_free(&rendered.report);
        }
        assert_eq!(
            rendered
                .images
                .iter()
                .map(|(packet, _)| *packet)
                .collect::<Vec<_>>(),
            [producer, consumer]
        );
        let source = readback.read(&gpu, &rendered.images[0].1);
        let result = readback.read(&gpu, &rendered.images[1].1);
        for (x, y, color) in [(12, 10, expected), (36, 22, Vec3::Z)] {
            let texel = raster_pixel(&source, producer.extent(), x, y);
            assert_srgb(texel, color, 1);
            assert_srgb(raster_pixel(&result, consumer.extent(), x, y), color, 1);
        }
    }
    let direct = RenderInput::capture(&world, build(10).packets()[0].clone());
    assert!(matches!(renderer.render_to_image(&world, &direct),
        Err(WgpuRenderError::Frame(RenderFramePacketError::MissingTarget { target })) if target == RenderTarget::Image(producer.image())));

    world
        .entity_mut(foreground)
        .insert(BaseColorRenderImage(consumer.image()));
    let frame = build(11);
    assert!(matches!(renderer.render_frame(&world, &frame, &[]),
        Err(WgpuRenderError::Frame(RenderFramePacketError::TargetCycle { targets }))
            if targets.contains(&RenderTarget::Image(producer.image())) && targets.contains(&RenderTarget::Image(consumer.image()))));
    world
        .entity_mut(foreground)
        .remove::<BaseColorRenderImage>();
    let rendered = renderer.render_frame(&world, &frame, &[]).unwrap();
    assert_allocation_free(&rendered.report);
    assert_eq!(rendered.report.work.draw_data_uploaded_bytes, 0);
    drop(rendered);

    // A wireframe material samples alpha only when its translucent outline is requested.
    world.get_mut::<Camera3d>(local).unwrap().shading = CameraShading3d::Wireframe;
    world.entity_mut(screen).insert((
        unlit(Color::WHITE, MaterialAlphaMode::Blend),
        Outline3d::VISIBLE,
    ));
    let draw = |renderer: &mut Renderer| {
        let rendered = renderer.render_frame(&world, &build(12), &[]).unwrap();
        let first = rendered.images[0].0;
        drop(rendered.images);
        wait_for_submission(&gpu, rendered.report.submission);
        first
    };
    assert_eq!(draw(&mut renderer), consumer);
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.rtt_outline"),
            PostProcessStage::BeforeToneMapping,
            SelectionOutline::from_view_mask(Color::WHITE, Outline3d::MASK_LABEL),
        )
        .unwrap();
    assert_eq!(draw(&mut renderer), producer);
    renderer.check_errors().unwrap();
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

fn renderer(gpu: &GpuContext, pass: Gpu3dPass) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, pass)
        .unwrap();
    renderer
}

fn scene_world() -> World {
    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    world
}

fn image_target(width: u32, height: u32) -> RenderImagePacket {
    RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(width, height).unwrap(),
    )
    .unwrap()
}

fn full_view(image: RenderImagePacket, camera: Entity, pose: Mat4) -> ExtractedView {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::Image(image.image()),
        viewport,
        ORTHOGRAPHIC.view_mapping(pose, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn single_target(
    image: RenderImagePacket,
    views: impl IntoIterator<Item = ExtractedView>,
) -> RenderFramePacket {
    let mut extracted = ExtractedViews::default();
    for view in views {
        extracted.push(view);
    }
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap()
}

fn unlit(base_color: Color, alpha_mode: MaterialAlphaMode) -> StandardMaterial {
    StandardMaterial(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color,
            alpha_mode,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap(),
    ))
}

fn quad(half: Vec2) -> Mesh3d {
    let positions = [
        -half,
        Vec2::new(half.x, -half.y),
        half,
        Vec2::new(-half.x, half.y),
    ];
    Mesh3d(Arc::new(
        MeshAsset::new(
            positions.map(|position| position.extend(0.0)).to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
                ..Default::default()
            },
        )
        .unwrap(),
    ))
}

fn propagate_scene(world: &mut World) {
    register_spatial_3d(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial_3d);
    schedule.run(world);
}

fn spawn_quad(
    world: &mut World,
    half: Vec2,
    translation: Vec3,
    material: StandardMaterial,
) -> Entity {
    world
        .spawn((
            quad(half),
            Transform3d::from_translation(translation),
            material,
        ))
        .id()
}

#[track_caller]
fn assert_allocation_free(report: &RenderReport) {
    assert_eq!(report.work.created_buffer_calls, 0);
    assert_eq!(report.work.created_texture_calls, 0);
}

fn raster_pixel(pixels: &[[u8; 4]], extent: Extent2d, x: u32, y: u32) -> [u8; 4] {
    pixels[(y * extent.width + x) as usize]
}

#[track_caller]
fn assert_srgb(actual: [u8; 4], linear: Vec3, tolerance: u8) {
    let expected = linear.to_array().map(|value| {
        let srgb = if value <= 0.0031308 {
            12.92 * value
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        };
        (srgb * 255.0).round() as u8
    });
    assert!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(a, b)| a.abs_diff(b) <= tolerance)
            && actual[3] == 255,
        "got {actual:?}, expected {expected:?} with opaque alpha"
    );
}

#[derive(Default)]
struct SharedProbe {
    pipeline: Option<wgpu::RenderPipeline>,
    only_target: Option<RenderTarget>,
    outline_mask: bool,
}

fn register_probe(renderer: &mut Renderer) {
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.3d_shared_probe"),
            PostProcessStage::BeforeToneMapping,
            SharedProbe::default(),
        )
        .unwrap();
}

impl PostProcessPass for SharedProbe {
    fn required_view_transients(&self) -> &[&'static str] {
        if self.outline_mask {
            &[Render3dShared::DEPTH_LABEL, Outline3d::MASK_LABEL]
        } else {
            &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
        }
    }

    fn plan(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        _: Extent2d,
        _: &wgpu::Device,
    ) -> Result<Option<Vec<nara_render_core::gpu::PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(self
            .only_target
            .is_none_or(|target| target == frame.logical_target())
            .then(Vec::new))
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let depth = graph.read(1)?.target;
        let auxiliary = graph.read(2)?.target;
        let (format, source) = if self.outline_mask {
            (
                wgpu::TextureFormat::R8Unorm,
                hook_coverage::DEPTH_AND_OUTLINE_PROBE,
            )
        } else {
            (wgpu::TextureFormat::Rgba16Float, SHARED_PROBE)
        };
        assert_eq!(depth.format, wgpu::TextureFormat::Depth32Float);
        assert_eq!(auxiliary.format, format);
        for texture in [depth.view.texture(), auxiliary.view.texture()] {
            assert_eq!(texture.sample_count(), 1);
            assert!(
                texture
                    .usage()
                    .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            );
        }
        let pipeline = self.pipeline.get_or_insert_with(|| {
            pipeline(context.device, source, context.target.format, 1, None, &[])
        });
        let bind_group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("test.3d_shared_probe"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(depth.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(auxiliary.view),
                    },
                ],
            });
        let mut pass = begin_color_pass(
            context.encoder,
            graph.write(0)?.target.view,
            "test.3d_shared_probe",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

const SHARED_PROBE: &str = r"
    @group(0) @binding(0) var depth: texture_depth_2d;
    @group(0) @binding(1) var normals: texture_2d<f32>;
    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
        return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
        let pixel = vec2i(position.xy);
        let n = textureLoad(normals, pixel, 0);
        if pixel.y % 2 == 0 { return vec4f(textureLoad(depth, pixel, 0), n.w, 0.0, 1.0); }
        return vec4f((n.xyz * 0.5 + 0.5) * n.w, 1.0);
    }
";

struct FeatureQuad {
    vertices: [[f32; 6]; 6],
    pipeline: Option<(wgpu::TextureFormat, u32, wgpu::RenderPipeline)>,
    buffer: Option<wgpu::Buffer>,
}

impl FeatureQuad {
    fn new([left, bottom, right, top]: [f32; 4], depth: f32, color: Vec3) -> Self {
        let vertices = [
            (left, bottom),
            (right, bottom),
            (right, top),
            (left, bottom),
            (right, top),
            (left, top),
        ]
        .map(|(x, y)| [x, y, depth, color.x, color.y, color.z]);
        Self {
            vertices,
            pipeline: None,
            buffer: None,
        }
    }
}

impl RenderFeature3d for FeatureQuad {
    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        assert_eq!(view.camera_position, Vec3::ZERO);
        assert_eq!(view.viewport, view.view.viewport);
        assert_eq!(view.color_format, wgpu::TextureFormat::Rgba16Float);
        assert_eq!(view.depth_format, wgpu::TextureFormat::Depth32Float);
        assert!((view.view_proj * view.inv_view_proj).abs_diff_eq(Mat4::IDENTITY, 1e-5));
        if self.pipeline.as_ref().is_none_or(|(format, samples, _)| {
            (*format, *samples) != (view.color_format, view.sample_count)
        }) {
            self.pipeline = Some((
                view.color_format,
                view.sample_count,
                pipeline(
                    gpu.device(),
                    FEATURE_QUAD,
                    view.color_format,
                    view.sample_count,
                    Some(view.depth_format),
                    &[Some(wgpu::VertexBufferLayout {
                        array_stride: size_of::<[f32; 6]>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3],
                    })],
                ),
            ));
        }
        self.buffer = Some(gpu.upload_buffer(
            "test.feature_quad",
            wgpu::BufferUsages::VERTEX,
            bytemuck::cast_slice(&self.vertices),
        )?);
        Ok(())
    }

    fn record(
        &mut self,
        _view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(&self.pipeline.as_ref().unwrap().2);
        pass.set_vertex_buffer(0, self.buffer.take().unwrap().slice(..));
        pass.draw(0..6, 0..1);
        Ok(())
    }
}

const FEATURE_QUAD: &str = r"
    struct Vertex { @builtin(position) position: vec4f, @location(0) color: vec3f }
    @vertex fn vs(@location(0) position: vec3f, @location(1) color: vec3f) -> Vertex {
        return Vertex(vec4f(position, 1.0), color);
    }
    @fragment fn fs(vertex: Vertex) -> @location(0) vec4f { return vec4f(vertex.color, 1.0); }
";

fn pipeline(
    device: &wgpu::Device,
    source: &str,
    format: wgpu::TextureFormat,
    samples: u32,
    depth: Option<wgpu::TextureFormat>,
    buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: depth.map(|format| wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Greater),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: samples,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}
