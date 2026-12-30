use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
    ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
};
use nara_render_core::{
    RenderFrameBuilder, RenderFrameSourceGeneration,
    gpu::{
        GpuAllocationId, ImageMipDemand, MipStreamingConfig, PhysicalImageRevision, RasterPipeline,
        RenderMemoryBudget, RenderPass, RenderPassContext, bind_group, texture_binding,
    },
};

use super::*;

const MIP_COLORS: [[u8; 4]; 10] = [
    [255, 0, 0, 255],   // mip 0 (512x512): Bright Red
    [0, 255, 0, 255],   // mip 1 (256x256): Bright Green
    [0, 0, 255, 255],   // mip 2 (128x128): Bright Blue
    [255, 255, 0, 255], // mip 3 (64x64, tail): Bright Yellow
    [255, 255, 0, 255], // mip 4 (32x32)
    [255, 255, 0, 255], // mip 5 (16x16)
    [255, 255, 0, 255], // mip 6 (8x8)
    [255, 255, 0, 255], // mip 7 (4x4)
    [255, 255, 0, 255], // mip 8 (2x2)
    [255, 255, 0, 255], // mip 9 (1x1)
];

struct CountingColorMipProvider {
    extent: ImageExtent,
    levels: Vec<Vec<u8>>,
    calls: Arc<[AtomicUsize; 10]>,
}

impl CountingColorMipProvider {
    fn new(extent: ImageExtent, colors: &[[u8; 4]]) -> (Self, Arc<[AtomicUsize; 10]>) {
        let count = extent.mip_level_count();
        let mut levels = Vec::with_capacity(count as usize);
        for level in 0..count {
            let ext = extent.mip_extent(level).unwrap();
            let color = colors[(level as usize).min(colors.len() - 1)];
            levels.push(color.repeat(ext.pixel_count() as usize));
        }
        let calls = Arc::new(std::array::from_fn(|_| AtomicUsize::new(0)));
        (
            Self {
                extent,
                levels,
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }

    fn total_calls(calls: &[AtomicUsize; 10]) -> usize {
        calls.iter().map(|c| c.load(Ordering::Relaxed)).sum()
    }
}

impl ImageMipProvider for CountingColorMipProvider {
    fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
        let idx = level as usize;
        let bytes = self.levels.get(idx).ok_or(ImageMipLoadError::OutOfRange {
            level,
            count: self.extent.mip_level_count(),
        })?;
        self.calls[idx.min(9)].fetch_add(1, Ordering::Relaxed);
        Ok(bytes.clone())
    }
}

fn build_color_coded_10_mip_streamable(
    tag: &[u8],
    colors: &[[u8; 4]],
) -> (ImageAsset, Arc<[AtomicUsize; 10]>) {
    let extent = ImageExtent::new(512, 512);
    let mip_count = extent.mip_level_count();
    assert_eq!(mip_count, 10);
    let tail_base_mip = 3; // 64x64 tail
    let (provider, calls) = CountingColorMipProvider::new(extent, colors);
    let mut tail_pixels = Vec::new();
    for level in tail_base_mip..mip_count {
        tail_pixels.extend_from_slice(&provider.levels[level as usize]);
    }
    let stable_id = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(tag).as_bytes(),
        tag,
    );
    let desc = StreamableImageDescriptor::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        tail_base_mip,
        stable_id,
        tail_pixels,
        Arc::new(provider),
    )
    .unwrap();
    (ImageAsset::from_streamable(desc), calls)
}

type ResidencyKey = (GpuAllocationId, PhysicalImageRevision);

/// Samples local mip 0 of one or two textures (left half = image A, right half = image B)
/// while caching bind groups keyed by `(GpuAllocationId, PhysicalImageRevision)` to prove
/// immediate invalidation on mip migrations and 0 steady-state rebuilds once settled.
struct MipDiagnosticPass {
    image_a: ImageAsset,
    image_b: Option<ImageAsset>,
    pipeline: Option<wgpu::RenderPipeline>,
    cached_group: Option<(ResidencyKey, Option<ResidencyKey>, wgpu::BindGroup)>,
    bind_group_rebuilds: Arc<AtomicUsize>,
    force_targets_busy: Arc<AtomicBool>,
}

impl MipDiagnosticPass {
    fn new(image_a: ImageAsset, image_b: Option<ImageAsset>) -> Self {
        Self {
            image_a,
            image_b,
            pipeline: None,
            cached_group: None,
            bind_group_rebuilds: Arc::new(AtomicUsize::new(0)),
            force_targets_busy: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl RenderPass for MipDiagnosticPass {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if self.force_targets_busy.load(Ordering::Acquire) {
            return Err(WgpuRenderError::TargetsBusy);
        }
        let (view_a, alloc_a, rev_a) = context.sampled_image_with_residency(&self.image_a)?;
        let (view_b, key_b) = if let Some(img_b) = &self.image_b {
            let (v, id, rev) = context.sampled_image_with_residency(img_b)?;
            (v, Some((id, rev)))
        } else {
            (view_a.clone(), None)
        };
        let pipeline = self.pipeline.get_or_insert_with(|| {
            let shader = context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("mip_diagnostic_sample"),
                    source: wgpu::ShaderSource::Wgsl(
                        r"
                        @group(0) @binding(0) var tex_a: texture_2d<f32>;
                        @group(0) @binding(1) var tex_b: texture_2d<f32>;
                        @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                            return vec4f(array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.))[i], 0., 1.);
                        }
                        @fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                            if pos.x < 4.0 {
                                return textureLoad(tex_a, vec2i(0, 0), 0);
                            }
                            return textureLoad(tex_b, vec2i(0, 0), 0);
                        }
                        "
                        .into(),
                    ),
                });
            RasterPipeline::fullscreen(
                "mip_diagnostic_sample",
                &shader,
                "fs_main",
                &[Some(context.target.format.into())],
            )
            .create(context.device)
        });
        let key_a = (alloc_a, rev_a);
        let needs_rebuild = match &self.cached_group {
            Some((prev_a, prev_b, _)) => {
                *prev_a != key_a
                    || *prev_b != key_b
                    || !prev_a.0.is_live()
                    || prev_b.is_some_and(|(id, _)| !id.is_live())
            }
            None => true,
        };
        if needs_rebuild {
            let group = bind_group(
                context.device,
                "mip_diagnostic_group",
                &pipeline.get_bind_group_layout(0),
                &[texture_binding(0, &view_a), texture_binding(1, &view_b)],
            );
            self.bind_group_rebuilds.fetch_add(1, Ordering::Relaxed);
            self.cached_group = Some((key_a, key_b, group));
        }
        let group = &self.cached_group.as_ref().unwrap().2;
        {
            let mut pass = context.begin_color_pass("mip_diagnostic_draw", wgpu::LoadOp::Load);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.cached_group = None;
    }
}

fn offscreen_packet(extent: Extent2d, frame_index: u64) -> RenderFramePacket {
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index,
        &views,
    );
    builder.add_image(image);
    builder.build().unwrap().packets()[0].clone()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_color_coded_10_mip_lifecycle_hysteresis_and_zero_steady_state_allocs() {
    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let info = gpu_ctx.adapter().get_info();
    eprintln!(
        "Mip streaming lifecycle proof on {} ({:?})",
        info.name, info.backend
    );
    let mut renderer = Renderer::new(gpu_ctx.clone());
    let (image, decode_calls) = build_color_coded_10_mip_streamable(b"diag-10mip-a", &MIP_COLORS);
    let hash = image.content_hash();

    let pass = MipDiagnosticPass::new(image, None);
    let rebuilds = Arc::clone(&pass.bind_group_rebuilds);
    renderer
        .passes_mut()
        .register_overlay(PassId("test.mip_diag"), pass)
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig {
            enabled: true,
            tail_max_extent: 64,
            hysteresis_quarter_mips: 2, // 0.5 mip hysteresis band
            demote_grace_frames: 4,
            unused_evict_frames: 32,
            max_mip_transitions_per_frame: 4,
            migration_headroom_bytes: 16 * 1024 * 1024,
        },
        ..RenderMemoryBudget::desktop()
    });

    let mut frame_idx = 1u64;
    let mut render_and_sample = |renderer: &mut Renderer, world: &World| {
        let packet = offscreen_packet(extent, frame_idx);
        frame_idx += 1;
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        let ctx = renderer.context();
        let pixels = read(
            ctx.device(),
            ctx.queue(),
            output.native_texture().unwrap(),
            extent,
        );
        renderer.poll_gpu().unwrap();
        (pixels[0], report.work)
    };

    // 1. Cold tail load: 0 provider decodes, Yellow readback (0 blank/white frames!).
    let (px, _) = render_and_sample(&mut renderer, &world);
    assert_eq!(
        px, MIP_COLORS[3],
        "cold load must render tail (Yellow), never blank white"
    );
    assert_eq!(CountingColorMipProvider::total_calls(&decode_calls), 0);
    assert_eq!(renderer.image_resident_base_mip(hash), Some(3));
    assert_eq!(rebuilds.load(Ordering::Relaxed), 1);

    // 2. Promote Tail (3) -> Mid (2): decodes ONLY mip 2; copies mips 3..10 GPU-to-GPU!
    renderer.submit_mip_demand(ImageMipDemand::new(hash, 2, 100));
    let (px_transition, _) = render_and_sample(&mut renderer, &world);
    assert_eq!(
        px_transition, MIP_COLORS[3],
        "transition frame samples live tail with 0 blank frames"
    );
    assert_eq!(renderer.image_resident_base_mip(hash), Some(2));
    assert_eq!(decode_calls[2].load(Ordering::Relaxed), 1);
    assert_eq!(decode_calls[0].load(Ordering::Relaxed), 0);
    assert_eq!(decode_calls[1].load(Ordering::Relaxed), 0);
    assert_eq!(renderer.mip_residency_stats().promotions, 1);

    // Next frame samples committed Blue (mip 2) and rebuilds BindGroup exactly once.
    renderer.submit_mip_demand(ImageMipDemand::new(hash, 2, 100));
    let (px_mid, _) = render_and_sample(&mut renderer, &world);
    assert_eq!(px_mid, MIP_COLORS[2], "promoted mid mip must sample Blue");
    assert_eq!(rebuilds.load(Ordering::Relaxed), 2);

    // 3. Promote Mid (2) -> Mip0 (0): decodes ONLY mips 0 and 1; copies mips 2..10 GPU-to-GPU!
    renderer.submit_mip_demand(ImageMipDemand::new(hash, 0, 100));
    let _ = render_and_sample(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash), Some(0));
    assert_eq!(decode_calls[0].load(Ordering::Relaxed), 1);
    assert_eq!(decode_calls[1].load(Ordering::Relaxed), 1);
    assert_eq!(decode_calls[2].load(Ordering::Relaxed), 1);
    assert_eq!(renderer.mip_residency_stats().promotions, 2);

    renderer.submit_mip_demand(ImageMipDemand::new(hash, 0, 100));
    let (px_full, _) = render_and_sample(&mut renderer, &world);
    assert_eq!(px_full, MIP_COLORS[0], "promoted mip 0 must sample Red");
    let rebuilds_at_steady = rebuilds.load(Ordering::Relaxed);
    assert_eq!(rebuilds_at_steady, 3);

    // 4. Hysteresis band (0.0 .. 0.25 mip < 0.5 mip threshold) & brief 1-frame spikes:
    // ZERO oscillation and ZERO steady-state GPU texture/bind-group allocations!
    for step in 0..8 {
        let quarter = if step % 2 == 0 { 0 } else { 1 };
        renderer.submit_mip_demand_quarter_mips(hash, quarter, false, 100);
        let (px_steady, work) = render_and_sample(&mut renderer, &world);
        assert_eq!(px_steady, MIP_COLORS[0]);
        assert_eq!(
            work.created_texture_calls, 0,
            "steady state must create 0 GPU textures"
        );
        assert_eq!(rebuilds.load(Ordering::Relaxed), rebuilds_at_steady);
    }
    assert_eq!(renderer.mip_residency_stats().promotions, 2);
    assert_eq!(renderer.mip_residency_stats().demotions, 0);

    // 5. Demote Mip0 (0) -> Mid (2) sustained past demote_grace_frames (4): ZERO provider decodes!
    let decodes_before_demote = CountingColorMipProvider::total_calls(&decode_calls);
    for _ in 0..4 {
        renderer.submit_mip_demand(ImageMipDemand::new(hash, 2, 100));
        let _ = render_and_sample(&mut renderer, &world);
    }
    assert_eq!(renderer.image_resident_base_mip(hash), Some(2));
    assert_eq!(renderer.mip_residency_stats().demotions, 1);
    assert_eq!(
        CountingColorMipProvider::total_calls(&decode_calls),
        decodes_before_demote,
        "demotion must perform 0 CPU decodes"
    );

    renderer.submit_mip_demand(ImageMipDemand::new(hash, 2, 100));
    let (px_demoted, _) = render_and_sample(&mut renderer, &world);
    assert_eq!(
        px_demoted, MIP_COLORS[2],
        "demoted mid mip must sample Blue"
    );
    use nara_window::{MemoryPressureLevel as Level, PlatformServiceState};
    let mut previous_bytes = renderer.mip_residency_stats().active_bytes;
    for (level, mip) in [
        (Level::Normal, 0),
        (Level::Warning, 1),
        (Level::Critical, 3),
        (Level::Normal, 0),
    ] {
        world.insert_resource(PlatformServiceState {
            memory_pressure: level,
            ..Default::default()
        });
        renderer.submit_mip_demand(ImageMipDemand::new(hash, 0, 100));
        let _ = render_and_sample(&mut renderer, &world);
        assert_eq!(renderer.image_resident_base_mip(hash), Some(mip));
        let bytes = renderer.mip_residency_stats().active_bytes;
        if level == Level::Normal {
            assert!(bytes > previous_bytes);
        } else {
            assert!(bytes < previous_bytes);
        }
        previous_bytes = bytes;
    }
    for _ in 0..2 {
        renderer.submit_mip_demand(ImageMipDemand::new(hash, 0, 100));
        let (pixel, work) = render_and_sample(&mut renderer, &world);
        assert_eq!(pixel, MIP_COLORS[0]);
        assert_eq!(work.created_texture_calls, 0);
    }
    wait(renderer.context().device(), None);
    renderer.poll_gpu().unwrap();
    assert_eq!(renderer.mip_residency_stats().unretired_bytes, 0);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_transactional_rollback_on_targets_busy_preserves_live_texture() {
    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    let (image, _) = build_color_coded_10_mip_streamable(b"diag-rollback", &MIP_COLORS);
    let hash = image.content_hash();

    let pass = MipDiagnosticPass::new(image, None);
    let force_busy = Arc::clone(&pass.force_targets_busy);
    renderer
        .passes_mut()
        .register_overlay(PassId("test.mip_rollback"), pass)
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let world = World::new();

    // Frame 1: cold load tail (Yellow).
    let (out1, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 1)),
        )
        .unwrap();
    let _ = read(
        renderer.context().device(),
        renderer.context().queue(),
        out1.native_texture().unwrap(),
        extent,
    );
    // Frame 2: promote tail (3) -> mid (2, Blue).
    renderer.submit_mip_demand(ImageMipDemand::new(hash, 2, 100));
    let (out2, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 2)),
        )
        .unwrap();
    let _ = read(
        renderer.context().device(),
        renderer.context().queue(),
        out2.native_texture().unwrap(),
        extent,
    );
    let prev_alloc = renderer.image_allocation_id(hash).unwrap();
    let prev_rev = renderer.image_physical_revision(hash).unwrap();
    assert_eq!(renderer.image_resident_base_mip(hash), Some(2));
    assert!(prev_alloc.is_live());

    // Frame 3: request promotion to mip 0 (Red), but simulate TargetsBusy rollback!
    force_busy.store(true, Ordering::Release);
    renderer.submit_mip_demand(ImageMipDemand::new(hash, 0, 100));
    assert!(matches!(
        renderer.render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 3))
        ),
        Err(WgpuRenderError::TargetsBusy)
    ));

    // Codex P0-3 invariant: rolled-back migration leaves previous texture, allocation ID,
    // revision, and base mip 100% intact and zeroes pending_migration_bytes.
    assert_eq!(renderer.mip_residency_stats().pending_migration_bytes, 0);
    assert_eq!(renderer.image_allocation_id(hash), Some(prev_alloc));
    assert!(prev_alloc.is_live());
    assert_eq!(renderer.image_physical_revision(hash), Some(prev_rev));
    assert_eq!(renderer.image_resident_base_mip(hash), Some(2));

    // Frame 4: clear TargetsBusy and confirm previous Blue texture renders cleanly!
    force_busy.store(false, Ordering::Release);
    let (out4, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 4)),
        )
        .unwrap();
    let px = read(
        renderer.context().device(),
        renderer.context().queue(),
        out4.native_texture().unwrap(),
        extent,
    )[0];
    assert_eq!(
        px, MIP_COLORS[2],
        "rolled-back texture must remain intact Blue"
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_tight_budget_demotes_gracefully_invalidates_bind_groups_and_settles() {
    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    let (img_a, _) = build_color_coded_10_mip_streamable(b"budget-a", &MIP_COLORS);
    let (img_b, _) = build_color_coded_10_mip_streamable(b"budget-b", &MIP_COLORS);
    let hash_a = img_a.content_hash();
    let hash_b = img_b.content_hash();

    let pass = MipDiagnosticPass::new(img_a, Some(img_b));
    let rebuilds = Arc::clone(&pass.bind_group_rebuilds);
    renderer
        .passes_mut()
        .register_overlay(PassId("test.mip_budget"), pass)
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget::desktop());

    let mut frame_idx = 1u64;
    let mut step = |renderer: &mut Renderer, world: &World| {
        let packet = offscreen_packet(extent, frame_idx);
        frame_idx += 1;
        let (out, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        let pixels = read(
            renderer.context().device(),
            renderer.context().queue(),
            out.native_texture().unwrap(),
            extent,
        );
        renderer.poll_gpu().unwrap();
        (pixels[0], pixels[6], report.work)
    };

    // Cold load both at tail (Yellow), then promote BOTH to mip 0 (Red, ~1.398 MiB each).
    let (a0, b0, _) = step(&mut renderer, &world);
    assert_eq!((a0, b0), (MIP_COLORS[3], MIP_COLORS[3]));

    renderer.submit_mip_demand(ImageMipDemand::new(hash_a, 0, 200));
    renderer.submit_mip_demand(ImageMipDemand::new(hash_b, 0, 50));
    let _ = step(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash_a), Some(0));
    assert_eq!(renderer.image_resident_base_mip(hash_b), Some(0));
    let full_bytes = renderer.mip_residency_stats().active_bytes;
    assert!(
        full_bytes > 2_500_000,
        "both 512x512 mip chains should exceed 2.5 MiB, got {full_bytes}"
    );

    // Tighten sampled_image_budget_bytes to 1.45 MiB: fits A at mip 0 (~1.333 MiB) + B at tail
    // mip 3 (~21 KiB) while rejecting B at mip 2 (~85 KiB) so B settles at tail without bouncing.
    let tight_budget = 1_450_000u64;
    world.insert_resource(RenderMemoryBudget {
        sampled_image_budget_bytes: Some(tight_budget),
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    renderer.submit_mip_demand(ImageMipDemand::new(hash_a, 0, 200));
    renderer.submit_mip_demand(ImageMipDemand::new(hash_b, 0, 50));
    let _ = step(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash_a), Some(0));
    assert_eq!(renderer.image_resident_base_mip(hash_b), Some(3));
    let stats_after = renderer.mip_residency_stats();
    assert!(
        stats_after.active_bytes <= tight_budget,
        "active_bytes {} must fit within tight budget {}",
        stats_after.active_bytes,
        tight_budget
    );
    assert!(stats_after.demotions >= 1);

    // Next frame samples A=Red (mip 0), B=Yellow (tail, NOT blank white!) and invalidates BindGroup.
    renderer.submit_mip_demand(ImageMipDemand::new(hash_a, 0, 200));
    renderer.submit_mip_demand(ImageMipDemand::new(hash_b, 0, 50));
    let (a_settled, b_settled, _) = step(&mut renderer, &world);
    assert_eq!(a_settled, MIP_COLORS[0]);
    assert_eq!(b_settled, MIP_COLORS[3]);

    // Steady state after settling: 0 texture creations, 0 bind-group rebuilds, 0 unretired bytes!
    wait(renderer.context().device(), None);
    renderer.poll_gpu().unwrap();
    assert_eq!(renderer.mip_residency_stats().unretired_bytes, 0);
    let settled_rebuilds = rebuilds.load(Ordering::Relaxed);
    for _ in 0..3 {
        renderer.submit_mip_demand(ImageMipDemand::new(hash_a, 0, 200));
        renderer.submit_mip_demand(ImageMipDemand::new(hash_b, 0, 50));
        let (a_px, b_px, work) = step(&mut renderer, &world);
        assert_eq!((a_px, b_px), (MIP_COLORS[0], MIP_COLORS[3]));
        assert_eq!(work.created_texture_calls, 0);
        assert_eq!(rebuilds.load(Ordering::Relaxed), settled_rebuilds);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_bc7_block_compressed_promote_and_demote_handles_1x1_tail() {
    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let scope = gpu_ctx
        .device()
        .push_error_scope(wgpu::ErrorFilter::Validation);
    let mut renderer = Renderer::new(gpu_ctx.clone());

    // Encode solid-color BC7 Mode 6 4x4 blocks (mode bit 6 = 0x40, 7-bit endpoints + shared P-bit
    // = 1 so channel 255 decodes to 255 and channel 0 decodes to 1, all index bits = 0).
    fn bc7_mode6_solid_block([r, g, b, a]: [u8; 4]) -> [u8; 16] {
        let r7 = u128::from(r >> 1);
        let g7 = u128::from(g >> 1);
        let b7 = u128::from(b >> 1);
        let a7 = u128::from(a >> 1);
        let bits: u128 = (1u128 << 6)
            | (r7 << 7)
            | (r7 << 14)
            | (g7 << 21)
            | (g7 << 28)
            | (b7 << 35)
            | (b7 << 42)
            | (a7 << 49)
            | (a7 << 56)
            | (1u128 << 63)
            | (1u128 << 64);
        bits.to_le_bytes()
    }

    let extent = ImageExtent::new(128, 128);
    let mip_count = extent.mip_level_count(); // 8 mips: 128..=1
    let tail_base_mip = 2; // 32x32..1x1 tail (includes 2x2 and 1x1 block-padded levels!)
    let mut bc7_levels = Vec::with_capacity(mip_count as usize);
    for level in 0..mip_count {
        let ext = extent.mip_extent(level).unwrap();
        let blocks = ext.width.div_ceil(4) as usize * ext.height.div_ceil(4) as usize;
        let block = bc7_mode6_solid_block(MIP_COLORS[level as usize]);
        let mut bytes = Vec::with_capacity(blocks * 16);
        for _ in 0..blocks {
            bytes.extend_from_slice(&block);
        }
        bc7_levels.push(bytes);
    }
    let mut tail_bytes = Vec::new();
    for bytes in &bc7_levels[tail_base_mip as usize..] {
        tail_bytes.extend_from_slice(bytes);
    }
    struct Bc7Provider(Vec<Vec<u8>>);
    impl ImageMipProvider for Bc7Provider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            Ok(self.0[level as usize].clone())
        }
    }
    let stable_id = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Bc7,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(b"bc7-streamable").as_bytes(),
        b"bc7-streamable",
    );
    let streamable_bc7 = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Bc7,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            tail_base_mip,
            stable_id,
            tail_bytes,
            Arc::new(Bc7Provider(bc7_levels)),
        )
        .unwrap(),
    );
    let hash = streamable_bc7.content_hash();

    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.bc7_mip"),
            MipDiagnosticPass::new(streamable_bc7, None),
        )
        .unwrap();

    let target_extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig {
            tail_max_extent: 32,
            demote_grace_frames: 1,
            ..MipStreamingConfig::minimal_test()
        },
        ..RenderMemoryBudget::desktop()
    });

    // Cold tail load (mip 2 = Blue) -> promote to mip 0 (Red) -> demote back to mip 2 (Blue).
    for (frame_idx, demand_mip) in [
        (1, None),
        (2, Some(0)),
        (3, Some(0)),
        (4, Some(2)),
        (5, Some(2)),
    ] {
        if let Some(m) = demand_mip {
            renderer.submit_mip_demand(ImageMipDemand::new(hash, m, 100));
        }
        let (out, _) = renderer
            .render_to_image(
                &world,
                &RenderInput::capture(&world, offscreen_packet(target_extent, frame_idx)),
            )
            .unwrap();
        let px = read(
            renderer.context().device(),
            renderer.context().queue(),
            out.native_texture().unwrap(),
            target_extent,
        )[0];
        if frame_idx == 1 {
            assert!(
                px[2] > 240 && px[0] < 15,
                "BC7 tail mip 2 should be Blue, got {px:?}"
            );
        } else if frame_idx == 3 {
            assert!(
                px[0] > 240 && px[2] < 15,
                "BC7 promoted mip 0 should be Red, got {px:?}"
            );
        } else if frame_idx == 5 {
            assert!(
                px[2] > 240 && px[0] < 15,
                "BC7 demoted mip 2 should be Blue, got {px:?}"
            );
        }
    }
    wait(renderer.context().device(), None);
    renderer.poll_gpu().unwrap();
    assert!(
        pollster::block_on(scope.pop()).is_none(),
        "BC7 mip migrations with 1x1 tail must produce zero WebGPU validation errors"
    );
    renderer.check_errors().unwrap();
}

fn build_streamable_rgba8(
    extent: ImageExtent,
    tail_base_mip: u32,
    tag: &[u8],
    colors: &[[u8; 4]],
) -> (ImageAsset, Arc<[AtomicUsize; 10]>) {
    let mip_count = extent.mip_level_count();
    let (provider, calls) = CountingColorMipProvider::new(extent, colors);
    let mut tail_pixels = Vec::new();
    for level in tail_base_mip..mip_count {
        tail_pixels.extend_from_slice(&provider.levels[level as usize]);
    }
    let stable_id = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(tag).as_bytes(),
        tag,
    );
    let desc = StreamableImageDescriptor::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        tail_base_mip,
        stable_id,
        tail_pixels,
        Arc::new(provider),
    )
    .unwrap();
    (ImageAsset::from_streamable(desc), calls)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_full_res_view_on_tail_resident_image_promotes_without_livelock() {
    let sibling = build_color_coded_10_mip_streamable(b"pressure-victim", &MIP_COLORS).0;
    let victim = sibling.content_hash();
    struct SwitchableFullResPass {
        sibling: ImageAsset,
        image: ImageAsset,
        require_full_res: Arc<AtomicBool>,
        pipeline: Option<wgpu::RenderPipeline>,
    }

    impl RenderPass for SwitchableFullResPass {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let _ = context.sampled_image(&self.sibling)?;
            let view = if self.require_full_res.load(Ordering::Acquire) {
                context.sampled_image_full_res(&self.image)?
            } else {
                context.sampled_image(&self.image)?
            };
            let pipeline = self.pipeline.get_or_insert_with(|| {
                let shader = context
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("full_res_switch_sample"),
                        source: wgpu::ShaderSource::Wgsl(
                            r"
                            @group(0) @binding(0) var tex: texture_2d<f32>;
                            @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                                return vec4f(array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.))[i], 0., 1.);
                            }
                            @fragment fn fs_main() -> @location(0) vec4f {
                                return textureLoad(tex, vec2i(0, 0), 0);
                            }
                            "
                            .into(),
                        ),
                    });
                RasterPipeline::fullscreen(
                    "full_res_switch_sample",
                    &shader,
                    "fs_main",
                    &[Some(context.target.format.into())],
                )
                .create(context.device)
            });
            let group = bind_group(
                context.device,
                "full_res_switch_group",
                &pipeline.get_bind_group_layout(0),
                &[texture_binding(0, &view)],
            );
            {
                let mut pass = context.begin_color_pass("full_res_switch_draw", wgpu::LoadOp::Load);
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            context.record_draw_calls(1);
            Ok(())
        }

        fn clear_caches(&mut self) {
            self.pipeline = None;
        }
    }

    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    let (image, calls) = build_color_coded_10_mip_streamable(b"full-res-livelock", &MIP_COLORS);
    let hash = image.content_hash();
    let require_full_res = Arc::new(AtomicBool::new(false));
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.full_res_switch"),
            SwitchableFullResPass {
                sibling,
                image,
                require_full_res: Arc::clone(&require_full_res),
                pipeline: None,
            },
        )
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig {
            max_mip_transitions_per_frame: 1,
            ..MipStreamingConfig::minimal_test()
        },
        ..RenderMemoryBudget::desktop()
    });
    renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 0)),
        )
        .unwrap();
    renderer.submit_mip_demand(ImageMipDemand::pinned(victim));

    // Frame 1: normal sampled_image mounts tail (mip 3 = Yellow).
    let (out1, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 1)),
        )
        .unwrap();
    let px1 = read(
        renderer.context().device(),
        renderer.context().queue(),
        out1.native_texture().unwrap(),
        extent,
    )[0];
    assert_eq!(px1, MIP_COLORS[3]);
    assert_eq!(renderer.image_resident_base_mip(hash), Some(3));

    assert_eq!(renderer.image_resident_base_mip(victim), Some(0));
    renderer.set_memory_pressure(nara_core::MemoryPressureLevel::Critical);
    // Frame 2: consumer switches to full_res_view on the tail-resident image -> returns TargetsBusy
    // and records pinned demand without baking the tail mip.
    require_full_res.store(true, Ordering::Release);
    assert!(matches!(
        renderer.render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 2))
        ),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(renderer.image_resident_base_mip(hash), Some(3));

    assert_eq!(renderer.image_resident_base_mip(victim), Some(0));
    // Frame 3: stage_pending_migrations stages mip 0 ahead of consumer passes, full_res_view
    // resolves the pending mip-0 view, and the frame SUCCEEDS sampling Red mip 0 (no livelock!).
    let (out3, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 3)),
        )
        .unwrap();
    let px3 = read(
        renderer.context().device(),
        renderer.context().queue(),
        out3.native_texture().unwrap(),
        extent,
    )[0];
    assert_eq!(
        px3, MIP_COLORS[0],
        "full_res_view must resolve pending mip-0 promotion and sample true mip-0 Red"
    );
    assert_eq!(renderer.image_resident_base_mip(hash), Some(0));
    assert_eq!(calls[0].load(Ordering::Relaxed), 1);
    assert_eq!(renderer.image_resident_base_mip(victim), Some(0));
    renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 4)),
        )
        .unwrap();
    assert_eq!(renderer.image_resident_base_mip(victim), Some(3));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_2048_rgba8_and_4layer_1024_d2_array_promote_under_16mib_and_8mib_staging_caps() {
    struct ArraySamplePass {
        image_desktop: ImageAsset,
        image_wasm: Option<ImageAsset>,
        array: Option<Arc<[ImageAsset]>>,
        pipeline: Option<wgpu::RenderPipeline>,
        array_pipeline: Option<wgpu::RenderPipeline>,
    }

    impl RenderPass for ArraySamplePass {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let view_a = context.sampled_image(&self.image_desktop)?;
            let view_b = if let Some(img) = &self.image_wasm {
                context.sampled_image(img)?
            } else {
                view_a.clone()
            };
            let pipeline = self.pipeline.get_or_insert_with(|| {
                let shader = context
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("large_mip_sample"),
                        source: wgpu::ShaderSource::Wgsl(
                            r"
                            @group(0) @binding(0) var tex_a: texture_2d<f32>;
                            @group(0) @binding(1) var tex_b: texture_2d<f32>;
                            @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                                return vec4f(array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.))[i], 0., 1.);
                            }
                            @fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                                if pos.x < 4.0 {
                                    return textureLoad(tex_a, vec2i(0, 0), 0);
                                }
                                return textureLoad(tex_b, vec2i(0, 0), 0);
                            }
                            "
                            .into(),
                        ),
                    });
                RasterPipeline::fullscreen(
                    "large_mip_sample",
                    &shader,
                    "fs_main",
                    &[Some(context.target.format.into())],
                )
                .create(context.device)
            });
            let group = bind_group(
                context.device,
                "large_mip_group",
                &pipeline.get_bind_group_layout(0),
                &[texture_binding(0, &view_a), texture_binding(1, &view_b)],
            );
            {
                let mut pass = context.begin_color_pass("large_mip_draw", wgpu::LoadOp::Load);
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            if let Some(layers) = &self.array {
                let array_view = context.sampled_image_array(layers)?;
                let array_pipeline = self.array_pipeline.get_or_insert_with(|| {
                    let shader = context
                        .device
                        .create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some("large_array_sample"),
                            source: wgpu::ShaderSource::Wgsl(
                                r"
                                @group(0) @binding(0) var arr: texture_2d_array<f32>;
                                @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                                    return vec4f(array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.))[i], 0., 1.);
                                }
                                @fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                                    if pos.y < 4.0 {
                                        discard;
                                    }
                                    return textureLoad(arr, vec2i(0, 0), 0, 0);
                                }
                                "
                                .into(),
                            ),
                        });
                    RasterPipeline::fullscreen(
                        "large_array_sample",
                        &shader,
                        "fs_main",
                        &[Some(context.target.format.into())],
                    )
                    .create(context.device)
                });
                let arr_group = bind_group(
                    context.device,
                    "large_array_group",
                    &array_pipeline.get_bind_group_layout(0),
                    &[texture_binding(0, &array_view)],
                );
                let mut pass = context.begin_color_pass("large_array_draw", wgpu::LoadOp::Load);
                pass.set_pipeline(array_pipeline);
                pass.set_bind_group(0, &arr_group, &[]);
                pass.draw(0..3, 0..1);
            }
            context.record_draw_calls(1);
            Ok(())
        }

        fn clear_caches(&mut self) {
            self.pipeline = None;
            self.array_pipeline = None;
        }
    }

    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let extent = Extent2d::new(8, 8).unwrap();

    // (a1) 2048x2048 RGBA8 (tail mip 5 = 64x64; mips 0..5 = 21.3 MiB) promotes cleanly in 2 frames
    // under desktop 16 MiB staging cap (frame 1: tail -> mip 1 [5.31 MiB], frame 2: mip 1 -> mip 0 [16 MiB]).
    let (img_2048, _) = build_streamable_rgba8(
        ImageExtent::new(2048, 2048),
        5,
        b"img-2048-16m",
        &MIP_COLORS,
    );
    let hash_2048 = img_2048.content_hash();

    // (b) 4-layer 1024x1024 RGBA8 D2Array (tail mip 4 = 64x64; mips 0..4 = 21.25 MiB) promotes
    // cleanly in 2 frames under 16 MiB staging cap!
    let array_layers: Arc<[ImageAsset]> = Arc::from([
        build_streamable_rgba8(ImageExtent::new(1024, 1024), 4, b"arr-1024-l0", &MIP_COLORS).0,
        build_streamable_rgba8(ImageExtent::new(1024, 1024), 4, b"arr-1024-l1", &MIP_COLORS).0,
        build_streamable_rgba8(ImageExtent::new(1024, 1024), 4, b"arr-1024-l2", &MIP_COLORS).0,
        build_streamable_rgba8(ImageExtent::new(1024, 1024), 4, b"arr-1024-l3", &MIP_COLORS).0,
    ]);

    let mut renderer = Renderer::new(gpu_ctx.clone());
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.large_16mib"),
            ArraySamplePass {
                image_desktop: img_2048,
                image_wasm: None,
                array: Some(Arc::clone(&array_layers)),
                pipeline: None,
                array_pipeline: None,
            },
        )
        .unwrap();

    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        staging_bytes_per_frame: Some(16 * 1024 * 1024),
        sampled_image_budget_bytes: Some(256 * 1024 * 1024),
        mip_streaming: MipStreamingConfig::desktop(),
        ..RenderMemoryBudget::desktop()
    });

    let mut frame_idx = 1u64;
    let mut render_px = |renderer: &mut Renderer, world: &World| {
        let packet = offscreen_packet(extent, frame_idx);
        frame_idx += 1;
        let (out, _) = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        let px = read(
            renderer.context().device(),
            renderer.context().queue(),
            out.native_texture().unwrap(),
            extent,
        );
        renderer.poll_gpu().unwrap();
        px
    };

    // Cold load: image at mip 5, array at mip 4.
    let _ = render_px(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash_2048), Some(5));
    assert_eq!(renderer.array_resident_base_mip(&array_layers), Some(4));

    // Step 1 (16 MiB cap): 2048^2 steps tail(5) -> mip 1 (5.31 MiB), array steps tail(4) -> mip 1 (5.25 MiB).
    renderer.submit_mip_demand(ImageMipDemand::new(hash_2048, 0, 200));
    renderer.submit_array_mip_demand(&array_layers, 0, false, 100);
    let _ = render_px(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash_2048), Some(1));
    assert_eq!(renderer.array_resident_base_mip(&array_layers), Some(1));

    // Step 2 (16 MiB cap): 2048^2 promotes mip 1 -> mip 0 (16 MiB); array waits one frame for staging budget.
    renderer.submit_mip_demand(ImageMipDemand::new(hash_2048, 0, 200));
    renderer.submit_array_mip_demand(&array_layers, 0, false, 100);
    let _ = render_px(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash_2048), Some(0));

    // Step 3 (16 MiB cap): 4-layer 1024^2 promotes mip 1 -> mip 0 (16 MiB).
    renderer.submit_mip_demand(ImageMipDemand::new(hash_2048, 0, 200));
    renderer.submit_array_mip_demand(&array_layers, 0, false, 100);
    let _ = render_px(&mut renderer, &world);
    assert_eq!(renderer.array_resident_base_mip(&array_layers), Some(0));

    // Readback proves both 2048^2 image (row 0) and 4-layer 1024^2 array (row 4) sample Red mip 0!
    let px = render_px(&mut renderer, &world);
    assert_eq!(px[0], MIP_COLORS[0]);
    assert_eq!(px[4 * 8], MIP_COLORS[0]);
    renderer.check_errors().unwrap();

    // (a2) Under wasm_standard 8 MiB staging cap: 2048x2048 mip 0 alone is 16 MiB > 8 MiB!
    // Must step tail(5) -> mip 1 (5.31 MiB <= 8 MiB), then allow one oversized single-level step to mip 0!
    let (img_wasm, _) =
        build_streamable_rgba8(ImageExtent::new(2048, 2048), 5, b"img-2048-8m", &MIP_COLORS);
    let hash_wasm = img_wasm.content_hash();
    let mut wasm_renderer = Renderer::new(gpu_ctx);
    wasm_renderer
        .passes_mut()
        .register_overlay(
            PassId("test.large_8mib"),
            ArraySamplePass {
                image_desktop: img_wasm,
                image_wasm: None,
                array: None,
                pipeline: None,
                array_pipeline: None,
            },
        )
        .unwrap();
    let mut wasm_world = World::new();
    wasm_world.insert_resource(RenderMemoryBudget {
        staging_bytes_per_frame: Some(8 * 1024 * 1024),
        sampled_image_budget_bytes: Some(128 * 1024 * 1024),
        mip_streaming: MipStreamingConfig::wasm_standard(),
        ..RenderMemoryBudget::wasm_standard()
    });
    let _ = render_px(&mut wasm_renderer, &wasm_world);
    assert_eq!(wasm_renderer.image_resident_base_mip(hash_wasm), Some(5));

    wasm_renderer.submit_mip_demand(ImageMipDemand::new(hash_wasm, 0, 100));
    let _ = render_px(&mut wasm_renderer, &wasm_world);
    assert_eq!(wasm_renderer.image_resident_base_mip(hash_wasm), Some(1));

    wasm_renderer.submit_mip_demand(ImageMipDemand::new(hash_wasm, 0, 100));
    let _ = render_px(&mut wasm_renderer, &wasm_world);
    assert_eq!(wasm_renderer.image_resident_base_mip(hash_wasm), Some(0));

    let wasm_px = render_px(&mut wasm_renderer, &wasm_world);
    assert_eq!(wasm_px[0], MIP_COLORS[0]);
    wasm_renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_quarter_mip_hysteresis_holds_at_101_and_149_and_demotes_at_150() {
    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    let (image, _) = build_color_coded_10_mip_streamable(b"hysteresis-quarter", &MIP_COLORS);
    let hash = image.content_hash();

    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.hysteresis"),
            MipDiagnosticPass::new(image, None),
        )
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig {
            enabled: true,
            tail_max_extent: 64,
            hysteresis_quarter_mips: 2, // 0.5 mip band => threshold at r=0 is (0+1)*4 + 2 = 6 (lod 1.50)
            demote_grace_frames: 3,
            unused_evict_frames: 32,
            max_mip_transitions_per_frame: 4,
            migration_headroom_bytes: 16 * 1024 * 1024,
        },
        ..RenderMemoryBudget::desktop()
    });

    let mut frame_idx = 1u64;
    let mut step = |renderer: &mut Renderer| {
        let packet = offscreen_packet(extent, frame_idx);
        frame_idx += 1;
        let _ = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        renderer.poll_gpu().unwrap();
    };

    // Cold load + promote to mip 0.
    step(&mut renderer);
    renderer.submit_mip_demand(ImageMipDemand::new(hash, 0, 100));
    step(&mut renderer);
    assert_eq!(renderer.image_resident_base_mip(hash), Some(0));

    // lod = 1.01 (quarter = 4) and lod = 1.49 (quarter = 5) MUST stay at mip 0 with 0 demotions.
    for _ in 0..5 {
        renderer.submit_mip_demand(ImageMipDemand::from_lod(hash, 1.01, 9, 100));
        step(&mut renderer);
        assert_eq!(renderer.image_resident_base_mip(hash), Some(0));
    }
    for _ in 0..5 {
        renderer.submit_mip_demand(ImageMipDemand::from_lod(hash, 1.49, 9, 100));
        step(&mut renderer);
        assert_eq!(renderer.image_resident_base_mip(hash), Some(0));
    }
    assert_eq!(renderer.mip_residency_stats().demotions, 0);

    // lod = 1.50 (quarter = 6) meets threshold and demotes cleanly after demote_grace_frames (3).
    for _ in 0..3 {
        renderer.submit_mip_demand(ImageMipDemand::from_lod(hash, 1.50, 9, 100));
        step(&mut renderer);
    }
    assert_eq!(renderer.image_resident_base_mip(hash), Some(1));
    assert_eq!(renderer.mip_residency_stats().demotions, 1);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_budget_victims_does_not_double_count_natural_demotion_savings() {
    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    let (img_a, _) = build_color_coded_10_mip_streamable(b"double-count-a", &MIP_COLORS);
    let (img_b, _) = build_color_coded_10_mip_streamable(b"double-count-b", &MIP_COLORS);
    let hash_a = img_a.content_hash();
    let hash_b = img_b.content_hash();

    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.budget_nodouble"),
            MipDiagnosticPass::new(img_a, Some(img_b)),
        )
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget::desktop());

    let mut frame_idx = 1u64;
    let mut step = |renderer: &mut Renderer, world: &World| {
        let packet = offscreen_packet(extent, frame_idx);
        frame_idx += 1;
        let _ = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        renderer.poll_gpu().unwrap();
    };

    // Cold load both + promote both to mip 0 (~1.398 MiB each).
    step(&mut renderer, &world);
    renderer.submit_mip_demand(ImageMipDemand::new(hash_a, 0, 200));
    renderer.submit_mip_demand(ImageMipDemand::new(hash_b, 0, 50));
    step(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(hash_a), Some(0));
    assert_eq!(renderer.image_resident_base_mip(hash_b), Some(0));

    // Tighten budget to 1.45 MiB AND simultaneously submit a natural demotion for B -> mip 1 (~350 KiB).
    // A (1.398 MiB) + B@mip1 (0.350 MiB) = 1.748 MiB > 1.45 MiB; budget_victims must compute
    // incremental savings relative to B@mip1 and push B all the way to tail mip 3 (22 KiB) in 1 frame!
    let tight_budget = 1_450_000u64;
    world.insert_resource(RenderMemoryBudget {
        sampled_image_budget_bytes: Some(tight_budget),
        mip_streaming: MipStreamingConfig {
            hysteresis_quarter_mips: 0,
            demote_grace_frames: 1,
            ..MipStreamingConfig::minimal_test()
        },
        ..RenderMemoryBudget::desktop()
    });
    renderer.submit_mip_demand(ImageMipDemand::new(hash_a, 0, 200));
    renderer.submit_mip_demand(ImageMipDemand::new(hash_b, 1, 50));
    step(&mut renderer, &world);

    assert_eq!(renderer.image_resident_base_mip(hash_a), Some(0));
    assert_eq!(
        renderer.image_resident_base_mip(hash_b),
        Some(3),
        "budget_victims must not double-count natural demotion savings and must push B to tail mip 3"
    );
    assert!(
        renderer.mip_residency_stats().active_bytes <= tight_budget,
        "active_bytes {} must fit within tight budget {tight_budget}",
        renderer.mip_residency_stats().active_bytes
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_failing_provider_isolates_error_and_allows_healthy_sibling_promotion() {
    struct FailingMipProvider;
    impl ImageMipProvider for FailingMipProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            Err(ImageMipLoadError::Decode {
                level,
                message: "simulated corrupt mip payload".into(),
            })
        }
    }

    let extent_tex = ImageExtent::new(512, 512);
    let mip_count = extent_tex.mip_level_count();
    let tail_base = 3;
    let mut tail_pixels = Vec::new();
    for level in tail_base..mip_count {
        let ext = extent_tex.mip_extent(level).unwrap();
        tail_pixels.extend_from_slice(&MIP_COLORS[3].repeat(ext.pixel_count() as usize));
    }
    let broken_id = ImageContentHash::for_streamable(
        extent_tex,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(b"broken-sibling").as_bytes(),
        b"broken-sibling",
    );
    let broken_img = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent_tex,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            broken_id,
            tail_pixels,
            Arc::new(FailingMipProvider),
        )
        .unwrap(),
    );
    let broken_hash = broken_img.content_hash();

    let (healthy_img, _) = build_color_coded_10_mip_streamable(b"healthy-sibling", &MIP_COLORS);
    let healthy_hash = healthy_img.content_hash();

    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.error_isolation"),
            MipDiagnosticPass::new(broken_img, Some(healthy_img)),
        )
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let world = World::new();

    // Frame 1: both cold-load tail Yellow.
    let (out1, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 1)),
        )
        .unwrap();
    let px1 = read(
        renderer.context().device(),
        renderer.context().queue(),
        out1.native_texture().unwrap(),
        extent,
    );
    assert_eq!((px1[0], px1[6]), (MIP_COLORS[3], MIP_COLORS[3]));

    // Frame 2: demand mip 0 for BOTH broken (higher priority so evaluated first!) and healthy.
    // Broken provider Decode error MUST be isolated; healthy sibling promotes cleanly!
    renderer.submit_mip_demand(ImageMipDemand::new(broken_hash, 0, 500));
    renderer.submit_mip_demand(ImageMipDemand::new(healthy_hash, 0, 100));
    let _ = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 2)),
        )
        .expect("non-fatal decode error on one candidate must not abort the frame");
    assert_eq!(renderer.image_resident_base_mip(broken_hash), Some(3));
    assert_eq!(renderer.image_resident_base_mip(healthy_hash), Some(0));

    // Frame 3: left half keeps broken image's live Yellow tail; right half renders healthy Red mip 0!
    let (out3, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(&world, offscreen_packet(extent, 3)),
        )
        .unwrap();
    let px3 = read(
        renderer.context().device(),
        renderer.context().queue(),
        out3.native_texture().unwrap(),
        extent,
    );
    assert_eq!(px3[0], MIP_COLORS[3]);
    assert_eq!(px3[6], MIP_COLORS[0]);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_d2_array_unused_eviction_and_budget_victims_demote_to_tail() {
    struct ArrayTouchPass {
        layers: Arc<[ImageAsset]>,
        pin_img: ImageAsset,
    }
    impl RenderPass for ArrayTouchPass {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let _ = context.sampled_image_array(&self.layers)?;
            let _ = context.sampled_image(&self.pin_img)?;
            Ok(())
        }
    }

    let gpu_ctx = crate::gpu::isolated_gpu(None, Default::default());
    let mut renderer = Renderer::new(gpu_ctx);
    let layers: Arc<[ImageAsset]> = Arc::from([
        build_color_coded_10_mip_streamable(b"arr-evict-l0", &MIP_COLORS).0,
        build_color_coded_10_mip_streamable(b"arr-evict-l1", &MIP_COLORS).0,
    ]);
    let (pin_img, _) = build_color_coded_10_mip_streamable(b"arr-evict-pin", &MIP_COLORS);
    let pin_hash = pin_img.content_hash();

    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.arr_evict"),
            ArrayTouchPass {
                layers: Arc::clone(&layers),
                pin_img,
            },
        )
        .unwrap();

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig {
            unused_evict_frames: 3,
            max_mip_transitions_per_frame: 1,
            ..MipStreamingConfig::minimal_test()
        },
        ..RenderMemoryBudget::desktop()
    });

    let mut frame_idx = 1u64;
    let mut step = |renderer: &mut Renderer, world: &World| {
        let packet = offscreen_packet(extent, frame_idx);
        frame_idx += 1;
        let _ = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        renderer.poll_gpu().unwrap();
    };

    // Cold load + promote array to mip 0 (~2.796 MiB).
    step(&mut renderer, &world);
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(3));
    renderer.submit_mip_demand(ImageMipDemand::new(pin_hash, 0, 1));
    renderer.submit_array_mip_demand(&layers, 0, true, u32::MAX);
    step(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(pin_hash), Some(3));
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(0));

    // A single coarse request must not evict the newly pinned array.
    renderer.submit_array_mip_demand(&layers, 2, false, 100);
    step(&mut renderer, &world);
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(0));

    // Merge the finer fractional layer request with an integer array demand.
    // A request in the band resets the streak, then four requests at LOD 1.5 demote.
    for (quarters, expected) in [(5, 0), (6, 0), (6, 0), (6, 0), (6, 1)] {
        renderer.submit_array_mip_demand(&layers, 2, false, 100);
        renderer.submit_mip_demand(ImageMipDemand::from_quarter_mips(
            layers[1].content_hash(),
            quarters,
            1,
        ));
        step(&mut renderer, &world);
        assert_eq!(renderer.array_resident_base_mip(&layers), Some(expected));
    }

    // Stop demanding array for `unused_evict_frames` (3) frames -> demotes to tail mip 3!
    for _ in 0..3 {
        step(&mut renderer, &world);
    }
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(3));
    assert!(renderer.mip_residency_stats().demotions >= 1);

    // Reverse the competition under the same one-transition budget.
    renderer.submit_mip_demand(ImageMipDemand::pinned(pin_hash));
    renderer.submit_array_mip_demand(&layers, 0, false, u32::MAX);
    step(&mut renderer, &world);
    assert_eq!(renderer.image_resident_base_mip(pin_hash), Some(0));
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(3));
    for _ in 0..3 {
        step(&mut renderer, &world);
    }
    assert_eq!(renderer.image_resident_base_mip(pin_hash), Some(3));

    world
        .resource_mut::<RenderMemoryBudget>()
        .mip_streaming
        .max_mip_transitions_per_frame = 4;
    // Re-promote BOTH array (lower priority = 20) and single image (higher priority = 200) to mip 0,
    // then tighten sampled_image_budget_bytes to 1.6 MiB -> budget_victims must demote the array!
    renderer.submit_array_mip_demand(&layers, 0, false, 20);
    renderer.submit_mip_demand(ImageMipDemand::new(pin_hash, 0, 200));
    step(&mut renderer, &world);
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(0));
    assert_eq!(renderer.image_resident_base_mip(pin_hash), Some(0));

    let tight_budget = 1_450_000u64;
    world.insert_resource(RenderMemoryBudget {
        sampled_image_budget_bytes: Some(tight_budget),
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    renderer.submit_array_mip_demand(&layers, 0, false, 20);
    renderer.submit_mip_demand(ImageMipDemand::new(pin_hash, 0, 200));
    step(&mut renderer, &world);

    assert_eq!(renderer.image_resident_base_mip(pin_hash), Some(0));
    assert_eq!(renderer.array_resident_base_mip(&layers), Some(3));
    assert!(renderer.mip_residency_stats().active_bytes <= tight_budget);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_streaming_only_committed_unpaused_streaks_demote_images_and_arrays() {
    struct Touch {
        layers: Arc<[ImageAsset]>,
        busy: Arc<AtomicBool>,
    }
    impl RenderPass for Touch {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let _ = context.sampled_image(&self.layers[0])?;
            let _ = context.sampled_image_array(&self.layers)?;
            if self.busy.load(Ordering::Acquire) {
                return Err(WgpuRenderError::TargetsBusy);
            }
            Ok(())
        }
    }
    let mut renderer = Renderer::new(crate::gpu::isolated_gpu(None, Default::default()));
    let layers: Arc<[ImageAsset]> = Arc::from([
        build_color_coded_10_mip_streamable(b"history-a", &MIP_COLORS).0,
        build_color_coded_10_mip_streamable(b"history-b", &MIP_COLORS).0,
    ]);
    let hash = layers[0].content_hash();
    let busy = Arc::new(AtomicBool::new(false));
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.history"),
            Touch {
                layers: layers.clone(),
                busy: busy.clone(),
            },
        )
        .unwrap();
    let mut world = World::new();
    let mut frame = 0;
    let mut step = |mip: Option<u32>, fail, slots, expected| {
        world.insert_resource(RenderMemoryBudget {
            mip_streaming: MipStreamingConfig {
                unused_evict_frames: 2,
                demote_grace_frames: 2,
                max_mip_transitions_per_frame: slots,
                ..MipStreamingConfig::minimal_test()
            },
            ..RenderMemoryBudget::desktop()
        });
        if let Some(mip) = mip {
            renderer.submit_mip_demand(ImageMipDemand::new(hash, mip, 1));
        }
        busy.store(fail, Ordering::Release);
        frame += 1;
        let packet = offscreen_packet(Extent2d::new(8, 8).unwrap(), frame);
        let result = renderer.render_to_image(&world, &RenderInput::capture(&world, packet));
        if fail {
            assert!(matches!(result, Err(WgpuRenderError::TargetsBusy)));
        } else {
            result.unwrap();
        }
        assert_eq!(
            renderer.image_resident_base_mip(hash),
            Some(expected),
            "image frame {frame}"
        );
        assert_eq!(
            renderer.array_resident_base_mip(&layers),
            Some(expected),
            "array frame {frame}"
        );
    };
    step(None, false, 2, 3);
    for demand in [Some(5), None] {
        step(Some(0), false, 2, 0);
        step(demand, true, 2, 0);
        step(demand, false, 2, 0);
        step(Some(0), false, 0, 0);
        step(demand, false, 2, 0);
        step(demand, false, 2, 3);
    }
    renderer.check_errors().unwrap();
}
