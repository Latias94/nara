use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nara_asset::model::{MToonDescriptor, MToonOutlineWidthMode, ShadingModel3d};
use nara_core::{Affine3A, Color, LinearRgb, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World};
use nara_post_process::register_stock_post_process;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RasterPipeline, RenderInput, Renderer, WgpuRenderError, depth_state,
        post_process::{BloomMode, BloomSettings, HdrSettings},
    },
    graph::PassId,
};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use nara_render_3d::{
    Camera, CameraProjection, FeatureDescriptor, FeatureFlags, FeatureSurfaceOutputs, Gpu3dPass,
    GpuDrivenConfig, GpuDrivenMode, Material3dAsset, Material3dDescriptor, Mesh3d, MsaaSamples,
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView,
    StandardMaterial, geometry,
};

use crate::common::{read_image, wait_for_submission};

const ORTHOGRAPHIC: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 2.0,
    near: 0.0,
    far: 8.0,
};

fn build_renderer(gpu: &GpuContext, pass: Gpu3dPass) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    register_stock_post_process(renderer.passes_mut());
    pass.register(renderer.passes_mut()).unwrap();
    renderer
}

fn propagate(world: &mut World) {
    register_spatial(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(world);
}

fn render_packet(image: RenderImagePacket, camera: Entity) -> RenderFramePacket {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        ORTHOGRAPHIC.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    ));
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap()
}

fn pixel(pixels: &[[u8; 4]], extent: Extent2d, x: u32, y: u32) -> [u8; 4] {
    pixels[(y * extent.width + x) as usize]
}

fn emissive_material(rgb: LinearRgb, bloom_contribution: f32) -> StandardMaterial {
    StandardMaterial::matte(Color::BLACK, 1.0)
        .emissive(rgb)
        .bloom_contribution(bloom_contribution)
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn selective_bloom_zero_cost_fast_path_and_side_by_side_halo() {
    let gpu = crate::request_gpu();
    let extent = Extent2d::new(256, 128).unwrap();

    for (mode, msaa) in [
        (BloomMode::MipChain, MsaaSamples::Off),
        (BloomMode::Classic, MsaaSamples::Off),
        (BloomMode::MipChain, MsaaSamples::X4),
    ] {
        let mut renderer = build_renderer(&gpu, Gpu3dPass::default());
        let mut world = World::new();
        let mut camera = Camera::pbr_3d();
        camera.pbr_mut().unwrap().msaa = msaa;
        let bloom = BloomSettings {
            enabled: true,
            mode,
            threshold: 1.0,
            soft_knee: 0.0,
            intensity: 0.8,
            radius: 4.0,
        };
        let camera_entity = world.spawn((camera, HdrSettings::linear(), bloom)).id();

        let quad = Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.5)).unwrap());
        let left = world
            .spawn((
                quad.clone(),
                Transform::from_xyz(-1.1, 0.0, -3.0),
                emissive_material(LinearRgb::new(8.0, 0.0, 0.0), 1.0),
            ))
            .id();
        let right = world
            .spawn((
                quad,
                Transform::from_xyz(1.1, 0.0, -3.0),
                emissive_material(LinearRgb::new(0.0, 8.0, 0.0), 1.0),
            ))
            .id();
        propagate(&mut world);

        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();

        // Phase 1: All materials at default bloom_contribution = 1.0 -> zero-cost fast path.
        let packet = render_packet(image, camera_entity);
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let passes = report.pass_ids(packet.target());
        let outputs = report.shared_outputs(packet.target());
        assert!(
            !passes.contains(&PassId("3d.bloom_mask")),
            "{mode:?}/{msaa:?} fast path should skip 3d.bloom_mask pass: {passes:?}"
        );
        assert!(
            !outputs.contains(&Render3dShared::BLOOM_MASK_LABEL),
            "{mode:?}/{msaa:?} fast path should not allocate 3d.bloom_mask: {outputs:?}"
        );
        wait_for_submission(renderer.context(), report.submission);
        let baseline = read_image(renderer.context(), &output);
        // Left quad covers x in [42..74], right quad covers x in [182..214] (y in [48..80]).
        let baseline_left_halo = pixel(&baseline, extent, 40, 64);
        let baseline_right_halo = pixel(&baseline, extent, 216, 64);
        assert!(
            baseline_left_halo[0] >= 25,
            "{mode:?}/{msaa:?} baseline left quad should bloom: {baseline_left_halo:?}"
        );
        assert!(
            baseline_right_halo[1] >= 25,
            "{mode:?}/{msaa:?} baseline right quad should bloom: {baseline_right_halo:?}"
        );

        // Phase 2: Exempt right quad (bloom_contribution = 0.0).
        *world.get_mut::<StandardMaterial>(right).unwrap() =
            emissive_material(LinearRgb::new(0.0, 8.0, 0.0), 0.0);
        let packet = render_packet(image, camera_entity);
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let passes = report.pass_ids(packet.target());
        let outputs = report.shared_outputs(packet.target());
        assert!(
            passes.contains(&PassId("3d.bloom_mask")),
            "{mode:?}/{msaa:?} exempt material should schedule 3d.bloom_mask: {passes:?}"
        );
        assert!(
            outputs.contains(&Render3dShared::BLOOM_MASK_LABEL),
            "{mode:?}/{msaa:?} exempt material should produce 3d.bloom_mask: {outputs:?}"
        );
        wait_for_submission(renderer.context(), report.submission);
        let exempt = read_image(renderer.context(), &output);
        let left_halo = pixel(&exempt, extent, 40, 64);
        let right_halo = pixel(&exempt, extent, 216, 64);
        let right_interior = pixel(&exempt, extent, 198, 64);
        let left_interior = pixel(&exempt, extent, 58, 64);
        assert!(
            left_halo[0] >= 25,
            "{mode:?}/{msaa:?} un-exempt left quad should still bloom: {left_halo:?}"
        );
        assert_eq!(
            right_halo[1], 0,
            "{mode:?}/{msaa:?} exempt right quad must produce ZERO green halo: {right_halo:?}"
        );
        assert_eq!(
            right_halo,
            [0, 0, 0, 255],
            "{mode:?}/{msaa:?} exempt right halo probe should stay pure black: {right_halo:?}"
        );
        assert_eq!(
            right_interior,
            [0, 255, 0, 255],
            "{mode:?}/{msaa:?} exempt right quad must keep exact surface color: {right_interior:?}"
        );
        assert_eq!(
            left_interior,
            [255, 0, 0, 255],
            "{mode:?}/{msaa:?} left quad interior: {left_interior:?}"
        );

        // Phase 3: Partial bloom_contribution = 0.5 produces strictly intermediate halo.
        *world.get_mut::<StandardMaterial>(right).unwrap() =
            emissive_material(LinearRgb::new(0.0, 8.0, 0.0), 0.5);
        let packet = render_packet(image, camera_entity);
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        wait_for_submission(renderer.context(), report.submission);
        let partial = read_image(renderer.context(), &output);
        let partial_right_halo = pixel(&partial, extent, 216, 64);
        assert!(
            partial_right_halo[1] > 0 && partial_right_halo[1] < baseline_right_halo[1],
            "{mode:?}/{msaa:?} partial 0.5 bloom halo should be strictly intermediate: \
             partial={partial_right_halo:?}, baseline={baseline_right_halo:?}"
        );
        let _ = left;
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn selective_bloom_depth_equal_preserves_unexempt_occluder_over_exempt_backdrop() {
    let gpu = crate::request_gpu();
    let extent = Extent2d::new(128, 128).unwrap();
    let mut renderer = build_renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
    let camera_entity = world
        .spawn((
            camera,
            HdrSettings::linear(),
            BloomSettings {
                enabled: true,
                mode: BloomMode::MipChain,
                threshold: 1.0,
                soft_knee: 0.0,
                intensity: 0.8,
                radius: 4.0,
            },
        ))
        .id();

    // Large red exempt backdrop behind (z = -4.0), covering x/y in [-0.75, +0.75] -> px [16..112].
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(1.5)).unwrap()),
        Transform::from_xyz(0.0, 0.0, -4.0),
        emissive_material(LinearRgb::new(8.0, 0.0, 0.0), 0.0),
    ));
    // Smaller green un-exempt occluder in front (z = -2.0), covering x/y in [-0.25, +0.25] -> px [48..80].
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.5)).unwrap()),
        Transform::from_xyz(0.0, 0.0, -2.0),
        emissive_material(LinearRgb::new(0.0, 8.0, 0.0), 1.0),
    ));
    propagate(&mut world);

    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    wait_for_submission(renderer.context(), report.submission);
    let pixels = read_image(renderer.context(), &output);

    // Just outside the un-exempt green occluder (x = 84, y = 64 — on the red exempt backdrop):
    // must show strong GREEN bloom halo from the front occluder (Depth::Equal kept mask = 1.0
    // on the occluder's pixels instead of letting the occluded exempt backdrop overwrite it!).
    let around_occluder = pixel(&pixels, extent, 84, 64);
    assert!(
        around_occluder[1] >= 25,
        "un-exempt front occluder must still bloom over exempt backdrop: {around_occluder:?}"
    );

    // Just outside the large exempt red backdrop (x = 10, y = 64 — black background):
    // must have ZERO red bloom halo from the exempt backdrop!
    let outside_backdrop = pixel(&pixels, extent, 10, 64);
    assert_eq!(
        outside_backdrop[0], 0,
        "exempt red backdrop must not bleed red bloom halo onto background: {outside_backdrop:?}"
    );
}

#[derive(Default)]
struct SelectiveBloomFeature {
    opt_in: Arc<AtomicBool>,
    opaque: Option<wgpu::RenderPipeline>,
    bloom_mask: Option<wgpu::RenderPipeline>,
}

impl SelectiveBloomFeature {
    fn pipeline(
        gpu: &RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        fragment: &str,
        writes_depth: bool,
        compare: wgpu::CompareFunction,
    ) -> wgpu::RenderPipeline {
        let shader = gpu
            .device()
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("selective bloom feature test"),
                source: wgpu::ShaderSource::Wgsl(
                    r"
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let vertices = array<vec2f, 6>(
        vec2f(-0.35, -0.35), vec2f(0.35, -0.35), vec2f(-0.35, 0.35),
        vec2f(-0.35, 0.35), vec2f(0.35, -0.35), vec2f(0.35, 0.35)
    );
    return vec4f(vertices[i], 0.5, 1.0);
}
@fragment fn opaque() -> @location(0) vec4f { return vec4f(0.0, 8.0, 0.0, 1.0); }
@fragment fn bloom_mask() -> @location(0) f32 { return 0.0; }
"
                    .into(),
                ),
            });
        RasterPipeline {
            vertex: (&shader, "vs_main"),
            samples: view.sample_count,
            depth: Some(depth_state(view.depth_format, writes_depth, compare)),
            ..RasterPipeline::fullscreen(
                "selective bloom feature test",
                &shader,
                fragment,
                &[Some(view.color_format.into())],
            )
        }
        .create(gpu.device())
    }
}

impl RenderFeature3d for SelectiveBloomFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::WRITE_BLOOM_MASK,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn writes_bloom_mask_for_view(&self, _view: &ExtractedView) -> bool {
        self.opt_in.load(Ordering::Relaxed)
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.opaque.get_or_insert_with(|| {
            Self::pipeline(
                gpu,
                board.attachments(),
                "opaque",
                true,
                wgpu::CompareFunction::GreaterEqual,
            )
        });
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
        if output == FeatureSurfaceOutputs::BloomMask {
            self.bloom_mask.get_or_insert_with(|| {
                Self::pipeline(gpu, view, "bloom_mask", false, wgpu::CompareFunction::Equal)
            });
        }
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        _: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == FeatureSurfaceOutputs::BloomMask {
            pass.set_pipeline(self.bloom_mask.as_ref().unwrap());
            pass.draw(0..6, 0..1);
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn selective_bloom_feature_surface_output_respects_per_view_opt_in() {
    let gpu = crate::request_gpu();
    let extent = Extent2d::new(128, 128).unwrap();
    let opt_in = Arc::new(AtomicBool::new(false));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(SelectiveBloomFeature {
        opt_in: Arc::clone(&opt_in),
        opaque: None,
        bloom_mask: None,
    });
    let mut renderer = build_renderer(&gpu, pass);

    let mut world = World::new();
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
    let camera_entity = world
        .spawn((
            camera,
            HdrSettings::linear(),
            BloomSettings {
                enabled: true,
                mode: BloomMode::MipChain,
                threshold: 1.0,
                soft_knee: 0.0,
                intensity: 0.8,
                radius: 4.0,
            },
        ))
        .id();
    propagate(&mut world);

    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();

    // Opt-in = false: no feature bloom mask pass, bright feature quad blooms normally.
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    let passes = report.pass_ids(packet.target());
    assert!(
        !passes.contains(&PassId("3d.feature_bloom_mask")),
        "inactive bloom-mask feature must not schedule 3d.feature_bloom_mask: {passes:?}"
    );
    wait_for_submission(renderer.context(), report.submission);
    let pixels = read_image(renderer.context(), &output);
    let halo_active = pixel(&pixels, extent, 90, 64);
    assert!(
        halo_active[1] >= 25,
        "feature quad without bloom mask opt-in should bloom: {halo_active:?}"
    );

    // Opt-in = true: feature writes 0.0 to BloomMask -> zero halo, bright interior intact.
    opt_in.store(true, Ordering::Relaxed);
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    let passes = report.pass_ids(packet.target());
    assert!(
        passes.contains(&PassId("3d.feature_bloom_mask")),
        "active bloom-mask feature must schedule 3d.feature_bloom_mask: {passes:?}"
    );
    wait_for_submission(renderer.context(), report.submission);
    let pixels = read_image(renderer.context(), &output);
    let halo_exempt = pixel(&pixels, extent, 90, 64);
    let interior = pixel(&pixels, extent, 64, 64);
    assert_eq!(
        halo_exempt,
        [0, 0, 0, 255],
        "feature quad masked to 0.0 must produce zero bloom halo: {halo_exempt:?}"
    );
    assert_eq!(
        interior,
        [0, 255, 0, 255],
        "feature quad masked to 0.0 must keep exact surface color: {interior:?}"
    );
}

#[derive(Default)]
struct SlopedSelectiveBloomFeature {
    opt_in: Arc<AtomicBool>,
    opaque: Option<wgpu::RenderPipeline>,
    bloom_mask: Option<wgpu::RenderPipeline>,
}

impl SlopedSelectiveBloomFeature {
    fn pipeline(
        gpu: &RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        fragment: &str,
        writes_depth: bool,
        compare: wgpu::CompareFunction,
    ) -> wgpu::RenderPipeline {
        // Sloped Z across clip X so 4x MSAA sub-sample depths strictly differ from pixel-center
        // depth, exposing any mismatch if BloomMask runs at 1x against resolved max-depth.
        let shader = gpu
            .device()
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("sloped selective bloom feature test"),
                source: wgpu::ShaderSource::Wgsl(
                    r"
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let vertices = array<vec3f, 6>(
        vec3f(-0.35, -0.35, 0.30), vec3f(0.35, -0.35, 0.70), vec3f(-0.35, 0.35, 0.30),
        vec3f(-0.35, 0.35, 0.30), vec3f(0.35, -0.35, 0.70), vec3f(0.35, 0.35, 0.70)
    );
    return vec4f(vertices[i], 1.0);
}
@fragment fn opaque() -> @location(0) vec4f { return vec4f(0.0, 8.0, 0.0, 1.0); }
@fragment fn bloom_mask() -> @location(0) f32 { return 0.0; }
"
                    .into(),
                ),
            });
        RasterPipeline {
            vertex: (&shader, "vs_main"),
            samples: view.sample_count,
            depth: Some(depth_state(view.depth_format, writes_depth, compare)),
            ..RasterPipeline::fullscreen(
                "sloped selective bloom feature test",
                &shader,
                fragment,
                &[Some(view.color_format.into())],
            )
        }
        .create(gpu.device())
    }
}

impl RenderFeature3d for SlopedSelectiveBloomFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::WRITE_BLOOM_MASK,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn writes_bloom_mask_for_view(&self, _view: &ExtractedView) -> bool {
        self.opt_in.load(Ordering::Relaxed)
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.opaque.get_or_insert_with(|| {
            Self::pipeline(
                gpu,
                board.attachments(),
                "opaque",
                true,
                wgpu::CompareFunction::GreaterEqual,
            )
        });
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
        if output == FeatureSurfaceOutputs::BloomMask {
            assert_eq!(
                view.sample_count, 4,
                "4x MSAA feature bloom mask must receive 4-sample attachments"
            );
            self.bloom_mask.get_or_insert_with(|| {
                Self::pipeline(gpu, view, "bloom_mask", false, wgpu::CompareFunction::Equal)
            });
        }
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        _: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == FeatureSurfaceOutputs::BloomMask {
            pass.set_pipeline(self.bloom_mask.as_ref().unwrap());
            pass.draw(0..6, 0..1);
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn selective_bloom_msaa_x4_sloped_feature_surface_output() {
    let gpu = crate::request_gpu();
    let extent = Extent2d::new(128, 128).unwrap();
    let opt_in = Arc::new(AtomicBool::new(false));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(SlopedSelectiveBloomFeature {
        opt_in: Arc::clone(&opt_in),
        opaque: None,
        bloom_mask: None,
    });
    let mut renderer = build_renderer(&gpu, pass);

    let mut world = World::new();
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::X4;
    let camera_entity = world
        .spawn((
            camera,
            HdrSettings::linear(),
            BloomSettings {
                enabled: true,
                mode: BloomMode::MipChain,
                threshold: 1.0,
                soft_knee: 0.0,
                intensity: 0.8,
                radius: 4.0,
            },
        ))
        .id();
    propagate(&mut world);

    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();

    // Baseline: opt_in = false -> sloped quad blooms normally.
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    wait_for_submission(renderer.context(), report.submission);
    let pixels = read_image(renderer.context(), &output);
    let halo_active = pixel(&pixels, extent, 90, 64);
    assert!(
        halo_active[1] >= 25,
        "4x MSAA sloped feature quad without opt-in should bloom: {halo_active:?}"
    );

    // Exempt: opt_in = true -> 4x MSAA feature BloomMask matches sloped depth per-sample -> zero halo.
    opt_in.store(true, Ordering::Relaxed);
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
        .unwrap();
    let passes = report.pass_ids(packet.target());
    assert!(
        passes.contains(&PassId("3d.feature_bloom_mask_samples")),
        "4x MSAA feature bloom mask must schedule 3d.feature_bloom_mask_samples: {passes:?}"
    );
    assert!(
        passes.contains(&PassId("3d.bloom_mask_resolve")),
        "4x MSAA feature bloom mask must schedule 3d.bloom_mask_resolve: {passes:?}"
    );
    wait_for_submission(renderer.context(), report.submission);
    let pixels = read_image(renderer.context(), &output);
    let halo_exempt = pixel(&pixels, extent, 90, 64);
    let interior = pixel(&pixels, extent, 64, 64);
    assert_eq!(
        halo_exempt,
        [0, 0, 0, 255],
        "4x MSAA sloped feature quad masked to 0.0 must produce ZERO bloom halo: {halo_exempt:?}"
    );
    assert_eq!(
        interior,
        [0, 255, 0, 255],
        "4x MSAA sloped feature quad must keep exact bright interior: {interior:?}"
    );
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn selective_bloom_multimesh_lod1_and_dense_culled_first_instance() {
    let gpu = crate::request_gpu();
    let extent = Extent2d::new(128, 128).unwrap();

    for mode in [GpuDrivenMode::CpuDirect, GpuDrivenMode::Indirect] {
        let mut renderer = build_renderer(&gpu, Gpu3dPass::default());
        let mut world = World::new();
        world.insert_resource(GpuDrivenConfig::new(mode));
        let mut camera = Camera::pbr_3d();
        camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
        let camera_entity = world
            .spawn((
                camera,
                HdrSettings::linear(),
                BloomSettings {
                    enabled: true,
                    mode: BloomMode::MipChain,
                    threshold: 1.0,
                    soft_knee: 0.0,
                    intensity: 0.8,
                    radius: 3.0,
                },
            ))
            .id();

        // Dense MultiMesh3d: instance 0 is off-screen (frustum-culled), instance 1 is at (0, 0, -3).
        // LOD0 has bloom_contribution = 1.0, LOD1 (active at distance >= 1.0) has bloom_contribution = 0.0.
        let lod0_mesh = geometry::quad(Vec2::splat(0.5)).unwrap();
        let lod1_mesh = geometry::quad(Vec2::splat(0.5)).unwrap();
        let instances = MultiMesh3dInstances::new(vec![
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(50.0, 0.0, -3.0)),
                ..Default::default()
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, -3.0)),
                ..Default::default()
            },
        ])
        .unwrap();
        let mut multi = MultiMesh3d::from_mesh(lod0_mesh, instances);
        let lod1_exempt = emissive_material(LinearRgb::new(0.0, 8.0, 0.0), 0.0);
        multi.lods.push(MultiMeshLod3d {
            mesh: lod1_mesh.into(),
            material: Some(lod1_exempt.0.clone()),
            min_distance: 1.0,
            max_screen_fraction: None,
        });
        world.spawn((multi, emissive_material(LinearRgb::new(8.0, 0.0, 0.0), 1.0)));
        propagate(&mut world);

        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let packet = render_packet(image, camera_entity);
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let passes = report.pass_ids(packet.target());
        assert!(
            passes.contains(&PassId("3d.bloom_mask")),
            "{mode:?}: dense MultiMesh3d with culled instance 0 and LOD1 exempt must schedule 3d.bloom_mask: {passes:?}"
        );
        wait_for_submission(renderer.context(), report.submission);
        let pixels = read_image(renderer.context(), &output);
        let interior = pixel(&pixels, extent, 64, 64);
        let halo = pixel(&pixels, extent, 84, 64);
        assert_eq!(
            interior,
            [0, 255, 0, 255],
            "{mode:?}: instance 1 should render LOD1 green material: {interior:?}"
        );
        assert_eq!(
            halo,
            [0, 0, 0, 255],
            "{mode:?}: LOD1 exempt material must produce ZERO bloom halo: {halo:?}"
        );
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn selective_bloom_mtoon_inverted_hull_outline_respects_bloom_contribution() {
    let gpu = crate::request_gpu();
    let extent = Extent2d::new(128, 128).unwrap();
    let mut renderer = build_renderer(&gpu, Gpu3dPass::default());
    let mut world = World::new();
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
    let camera_entity = world
        .spawn((
            camera,
            HdrSettings::linear(),
            BloomSettings {
                enabled: true,
                mode: BloomMode::MipChain,
                threshold: 1.0,
                soft_knee: 0.0,
                intensity: 0.8,
                radius: 4.0,
            },
        ))
        .id();

    let make_mtoon = |bloom_contribution: f32| {
        let asset = Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::BLACK,
            bloom_contribution,
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::BLACK,
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.25,
                outline_color: LinearRgb::new(0.0, 8.0, 0.0),
                outline_lighting_mix: 0.0,
                ..Default::default()
            })),
            ..Default::default()
        })
        .unwrap();
        StandardMaterial::from_asset(Arc::new(asset))
    };

    // Sphere of radius 0.35 + world outline 0.25 -> total radius 0.60 (~38 px from center 64).
    let sphere = world
        .spawn((
            Mesh3d::from_mesh(geometry::sphere(0.35, 24, 16).unwrap()),
            Transform::from_xyz(0.0, 0.0, -3.0),
            make_mtoon(1.0),
        ))
        .id();
    propagate(&mut world);

    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();

    // Baseline (bloom_contribution = 1.0): HDR outline blooms outside the extruded silhouette.
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    wait_for_submission(renderer.context(), report.submission);
    let baseline = read_image(renderer.context(), &output);
    let baseline_outline = pixel(&baseline, extent, 95, 64);
    let baseline_halo = pixel(&baseline, extent, 106, 64);
    assert_eq!(
        baseline_outline,
        [0, 255, 0, 255],
        "MToon inverted-hull outline should be bright green: {baseline_outline:?}"
    );
    assert!(
        baseline_halo[1] >= 25,
        "MToon outline with bloom_contribution=1.0 should bloom: {baseline_halo:?}"
    );

    // Exempt (bloom_contribution = 0.0): outline stays bright green with ZERO bloom halo.
    *world.get_mut::<StandardMaterial>(sphere).unwrap() = make_mtoon(0.0);
    let packet = render_packet(image, camera_entity);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    wait_for_submission(renderer.context(), report.submission);
    let exempt = read_image(renderer.context(), &output);
    let exempt_outline = pixel(&exempt, extent, 95, 64);
    let exempt_halo = pixel(&exempt, extent, 106, 64);
    assert_eq!(
        exempt_outline,
        [0, 255, 0, 255],
        "MToon exempt outline must preserve exact bright green surface: {exempt_outline:?}"
    );
    assert_eq!(
        exempt_halo,
        [0, 0, 0, 255],
        "MToon exempt inverted-hull outline must produce ZERO bloom halo: {exempt_halo:?}"
    );
}
