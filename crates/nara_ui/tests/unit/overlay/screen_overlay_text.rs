use super::*;
use crate::{
    DistanceFieldMode, GammaParams, GlyphAtlasBudget, UiGlyphAtlasPressure, UiGlyphCoveragePolicy,
};
use nara_render_core::gpu::{RenderInput, RenderTargetView, Renderer};
use std::num::NonZeroU32;

fn settings() -> UiTextRenderSettings {
    UiTextRenderSettings {
        distance_field: DistanceFieldMode::Mtsdf,
        atlas_budget: GlyphAtlasBudget::new(3, 8 * 1024 * 1024),
        max_new_glyphs_per_prepare: NonZeroU32::MIN,
        coverage: UiGlyphCoveragePolicy {
            gamma: Some(GammaParams::from_gamma_and_contrast(1.8, 0.2)),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn test_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

fn screen_frames(
    gpu: &nara_render_core::gpu::GpuContext,
) -> (wgpu::Texture, impl FnMut(&mut Renderer) -> bool + '_) {
    gpu.callbacks().set_wake_hook(Some(Arc::new(|| {})));
    let window = Window {
        resolution: WindowResolution::new(320, 160),
        ..Default::default()
    };
    let extent = Extent2d::new(320, 160).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let color = test_target(gpu.device(), 320, 160, format);
    let output = color.create_view(&Default::default());
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut world = World::new();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        ..view(Mat4::IDENTITY)
    });
    let mut index = 0;
    let frame = move |renderer: &mut Renderer| {
        index += 1;
        let packet = build_render_frame_packet_for_source(
            generation,
            index,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let target = packet.target();
        let mut report = renderer
            .render_to_view(
                &world,
                &RenderInput::capture(&world, packet),
                RenderTargetView {
                    view: &output,
                    format,
                    extent,
                },
            )
            .unwrap();
        renderer
            .present_window(&mut world, &mut report, target)
            .unwrap();
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.check_errors().unwrap();
        gpu.callbacks().take_redraw_request()
    };
    (color, frame)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn compact_host_budget_overrides_desktop_adapter_and_live_limits() {
    use fret_wgpu::RenderBudgetPreset::Compact;
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget, RuntimeRenderProfile};
    let context = ui_gpu();
    let device = context.device();
    let adapter = context.adapter();
    let mut world = World::new();
    let window = Window {
        resolution: WindowResolution::new(320, 160),
        ..Default::default()
    };
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(Extent2d::new(320, 160).unwrap()).unwrap(),
        ..view(Mat4::IDENTITY)
    });
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Some(window.id),
        [&window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    let mut overlay = FretOverlay::new(&Ui::default(), OverlayKind::Screen);
    let fallback = overlay.render_budget(&context);
    assert_eq!(
        fallback.preset,
        fret_wgpu::RenderBudgetPreset::recommended_for(adapter)
    );
    overlay.prepare(&world, &packet);
    assert_eq!(
        overlay.render_budget(&context),
        FretBudget::from_world(&world)
    );
    let desktop = RuntimeRenderProfile {
        contract: Default::default(),
        budget: RenderBudgetPreset::Desktop,
    };
    world.insert_resource(desktop.resolve());
    overlay.prepare(&world, &packet);
    let original = overlay.render_budget(&context);
    assert_eq!(original.preset, fret_wgpu::RenderBudgetPreset::Desktop);
    let mut gpu = SurfaceGpu::new(&context, original, Default::default()).unwrap();
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::CompactTbdr,
    ));
    overlay.prepare(&world, &packet);
    let compact = overlay.render_budget(&context);
    gpu.sync_renderer(&context, compact, Default::default())
        .unwrap();
    assert_eq!(gpu.budget.preset, Compact);
    assert_eq!(
        gpu.renderer.private_glyph_atlas_budget(),
        Compact.private_glyph_atlas_budget()
    );
    {
        let mut memory = world.resource_mut::<RenderMemoryBudget>();
        memory.max_active_texture_bytes = Some(16_000_000);
        memory.max_total_ui_atlas_bytes = Some(2 << 20);
    }
    overlay.prepare(&world, &packet);
    let custom = overlay.render_budget(&context);
    gpu.sync_renderer(&context, custom, Default::default())
        .unwrap();
    assert_eq!(custom.preset, Compact);
    assert_eq!(custom.admission_limits(device).max_offscreen_megapixels, 2);
    assert_eq!(
        gpu.renderer.private_glyph_atlas_budget().max_bytes,
        128 << 10
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn device_replacement_reapplies_settings_and_retires_completion_wakes() {
    let first = ui_gpu();
    let second = ui_gpu();
    let mut gpu = SurfaceGpu::new(
        &first,
        crate::overlay::FretBudget::for_adapter(first.adapter()),
        Default::default(),
    )
    .unwrap();
    // The distance mode now belongs to each prepare. Observe the actual glyph bake
    // on both devices so a stale or omitted PrepareConfig cannot pass this test.
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap();
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    let mut list = DrawList::new();
    list.set_font_scope(doc.draw_list().font_scope());
    list.push_glyph_run(&doc.draw_list().glyphs()[..1], fret_render::Color::WHITE);
    let check_mode = |gpu: &mut SurfaceGpu, queue: &wgpu::Queue, expected| {
        let mut state = gpu.renderer.create_pass_state();
        let admission = RenderAdmission {
            key: PassTargetKey::new(wgpu::TextureFormat::Rgba8Unorm),
            budget: gpu.budget,
            settings: gpu.applied_settings,
            attachment_size: [320, 160],
            viewport: [0., 0., 320., 160., 0., 1.],
            surface: UiSurface::WorldSpace3D {
                width: 320.,
                height: 160.,
                pixels_per_unit: 100.,
                raster_scale: 1.,
                model_matrix: Mat4::IDENTITY.to_cols_array_2d(),
            },
            metrics: ViewportMetrics::new([320., 160.]),
            custom_projection: false,
            stamp: RenderPresentationStamp {
                source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame_index: 1,
                submission_id: None,
            },
            elapsed: 0.,
        };
        use fret_render::TextRenderMode;
        for explicit in [
            TextRenderMode::Coverage,
            TextRenderMode::PixelCrisp {
                base_ppem: 12,
                world_aa: true,
            },
            TextRenderMode::Sdf,
            TextRenderMode::Mtsdf,
        ] {
            assert_eq!(admission.prewarm_mode(explicit), explicit);
        }
        let stats = gpu
            .renderer
            .prepare_with(
                &mut state,
                queue,
                &list,
                admission.key,
                admission.surface,
                admission.config(doc.fonts()),
            )
            .unwrap();
        assert_eq!(gpu.applied_settings.distance_field, expected);
        assert_eq!(stats.glyph_instances, 1);
        assert_eq!(stats.atlas_rasterizations, 1);
        assert_eq!(
            stats.mtsdf_vector_rasterizations > 0 || stats.mtsdf_edt_fallbacks.total() > 0,
            expected == DistanceFieldMode::Mtsdf
        );
    };
    check_mode(&mut gpu, first.queue(), DistanceFieldMode::Sdf);
    for context in [&first, &second] {
        gpu.sync_renderer(
            context,
            crate::overlay::FretBudget::for_adapter(context.adapter()),
            settings(),
        )
        .unwrap();
        assert_eq!(gpu.device, *context.device());
        assert_eq!(gpu.epoch, context.epoch());
        assert_eq!(gpu.applied_settings, settings());
        check_mode(&mut gpu, context.queue(), DistanceFieldMode::Mtsdf);
    }
    let key = DrawList::new().cache_key();
    let pinned = GlyphAtlasPressure::PinnedByPeer;
    assert!(gpu.wakes.retry(0, 0, key, pinned, Default::default()));
    assert!(!gpu.wakes.retry(0, 0, key, pinned, Default::default()));
    gpu.sync_renderer(
        &second,
        crate::overlay::FretBudget::for_adapter(second.adapter()),
        Default::default(),
    )
    .unwrap();
    assert!(gpu.wakes.retry(0, 0, key, pinned, Default::default()));
    let hub = second.callbacks();
    hub.set_wake_hook(Some(Arc::new(|| {})));
    let waker = hub.redraw_waker().unwrap();
    drop(gpu.wakes.completion(waker.clone()).unwrap());
    assert!(!hub.take_redraw_request());
    let callback = gpu.wakes.completion(waker.clone()).unwrap();
    assert!(gpu.wakes.completion(waker.clone()).is_none());
    let encoder = second.device().create_command_encoder(&Default::default());
    encoder.on_submitted_work_done(callback);
    second
        .device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    assert!(!hub.take_redraw_request());
    second.queue().submit([encoder.finish()]);
    second
        .device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    assert!(hub.take_redraw_request());
    let stale = gpu.wakes.completion(waker).unwrap();
    drop(gpu);
    stale();
    assert!(!hub.take_redraw_request());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_draw_list_converges_under_quota_and_chunked_prewarm_stops_waking() {
    let gpu = ui_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    let mut ui = Ui::default();
    ui.set_default_text_render_settings(settings());
    assert_eq!(ui.default_text_render_settings(), settings());
    let id = ui.mount_overlay(
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap(),
    );
    ui.set_default_text_render_settings(Default::default());
    assert_eq!(ui.text_render_settings(id), Some(settings()));
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let (color, mut frame) = screen_frames(&gpu);
    let extent = Extent2d::new(320, 160).unwrap();
    assert!(frame(&mut renderer));
    let initial = ui.work(id).unwrap();
    assert!(initial.has_deferred_glyphs && initial.deferred_glyph_rasters > 0);
    assert_eq!(
        initial.glyph_atlas_pressure,
        UiGlyphAtlasPressure::WorkQuota
    );
    assert_eq!(initial.atlas_rasterizations, 1);
    assert!(initial.atlas_pages > 0 && initial.atlas_bytes > 0);
    let key = ui.document(id).unwrap().draw_list().cache_key();
    for _ in 0..=initial.glyphs {
        let wake = frame(&mut renderer);
        let work = ui.work(id).unwrap();
        assert_eq!(ui.document(id).unwrap().draw_list().cache_key(), key);
        assert_eq!(wake, work.has_deferred_glyphs);
        assert!(work.atlas_rasterizations <= 1);
        if !wake {
            break;
        }
    }
    assert!(!ui.work(id).unwrap().has_deferred_glyphs);
    assert_eq!(
        ui.work(id).unwrap().glyph_atlas_pressure,
        UiGlyphAtlasPressure::None
    );
    assert!(!frame(&mut renderer));
    assert_eq!(ui.work(id).unwrap().atlas_rasterizations, 0);
    let pixels = readback(&gpu, &color, extent);

    for (&actual, expected) in pixels[..3].iter().zip([0x38, 0xa8, 0x89]) {
        assert!(actual.abs_diff(expected) <= 1);
    }
    assert!(ui.request_glyph_atlas_reclaim(id));
    assert!(ui.set_text_render_settings(id, Default::default()));
    assert!(ui.queue_glyph_prewarm(id, NonZeroU32::new(2).unwrap()));
    let chunks = initial.glyphs.div_ceil(2);
    for chunk in 1..=chunks {
        // Animation changes the draw list identity on every frame.
        let mut document = ui.document_mut(id).unwrap();
        let list = document.test_draw_list_mut();
        list.push_transform(Mat4::from_translation(Vec3::X * chunk as f32).to_cols_array_2d());
        list.push(DrawCmd::PopTransform);
        drop(document);
        assert_eq!(frame(&mut renderer), chunk < chunks);
        let surfaces = ui.surfaces.borrow();
        assert!(!surfaces[&id].reclaim_glyph_atlas);
        assert_eq!(surfaces[&id].prewarm_batch.is_some(), chunk < chunks);
    }
    assert!(!frame(&mut renderer));
    ui.unmount(id).unwrap();
    // A cold atlas would otherwise hit the one-raster quota on its first prepare.
    let cold = ui.mount_overlay(
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap(),
    );
    ui.set_text_render_settings(cold, settings());
    ui.queue_glyph_prewarm(cold, NonZeroU32::MAX);
    assert!(!frame(&mut renderer));
    let work = ui.work(cold).unwrap();
    assert_eq!(work.atlas_rasterizations, 0);
    assert!(!work.has_deferred_glyphs);
    assert!(work.atlas_pages > 0);
    assert_eq!(readback(&gpu, &color, extent), pixels);
    assert!(ui.surfaces.borrow()[&cold].prewarm_batch.is_none());
    assert!(!ui.queue_glyph_prewarm(id, NonZeroU32::MIN));
    assert!(!ui.request_glyph_atlas_reclaim(id));
    assert!(!ui.set_text_render_settings(id, settings()));
    assert_eq!(ui.text_render_settings(id), None);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn admission_encodes_linear_world_and_srgb_screen_pixels_and_scales_hdr_white() {
    use wgpu::TextureFormat::*;
    let gpu = ui_gpu();
    let device = gpu.device();
    let mut renderer = WgpuUiRenderer::new(device, gpu.adapter()).unwrap();
    let mut state = renderer.create_pass_state();
    let mut list = DrawList::new();
    list.push_quad(
        fret_render::Rect::new(0., 0., 16., 16.),
        fret_render::Color::from_linear(0.25, 0.25, 0.25, 1.),
        Default::default(),
        1.,
        Default::default(),
    );
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap();
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    let mut glyph = doc.draw_list().glyphs()[0];
    glyph.x = 1.;
    glyph.y = 13.;
    glyph.key.size_px_q4 = 12 * 16;
    list.set_font_scope(doc.draw_list().font_scope());
    list.push_glyph_run(&[glyph], fret_render::Color::WHITE);
    let mut linear = Vec::new();
    let surface = UiSurface::Offscreen {
        width: 16.,
        height: 16.,
        scale_factor: 1.,
    };
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let world = UiSurface::WorldSpace3D {
        width: 16.,
        height: 16.,
        pixels_per_unit: 1.,
        raster_scale: 1.,
        model_matrix: Mat4::IDENTITY.to_cols_array_2d(),
    };
    let screen = UiSurface::ScreenOverlay {
        width: 16.,
        height: 16.,
        scale_factor: 1.,
    };
    // Keep the glyph raster identical across policies to isolate display compensation.
    renderer.set_gamma(GammaParams::from_gamma_and_contrast(1.8, 0.2));
    for (destination, format, expected, world_transfer) in [
        (surface, Rgba8Unorm, 64, crate::ColorTransfer::Linear),
        (surface, Rgba16Float, 0x3400, crate::ColorTransfer::Linear),
        (screen, Rgba8Unorm, 137, crate::ColorTransfer::Linear),
        (world, Rgba8Unorm, 64, crate::ColorTransfer::Linear),
        (screen, Bgra8Unorm, 137, crate::ColorTransfer::Linear),
        (world, Bgra8Unorm, 64, crate::ColorTransfer::Linear),
        (world, Rgba16Float, 0x3800, crate::ColorTransfer::Linear), // 0.25 * 2.0 in binary16
        (world, Rgba8Unorm, 64, crate::ColorTransfer::Srgb),
    ] {
        let texture = test_target(device, 16, 16, format);
        let output = texture.create_view(&Default::default());
        let key = PassTargetKey::new(format);
        RenderAdmission {
            key,
            budget: FretBudget::for_adapter(gpu.adapter()),
            settings: UiTextRenderSettings {
                coverage: UiGlyphCoveragePolicy {
                    hdr_white_scale: 2.,
                    world_display_transfer: world_transfer,
                    ..Default::default()
                },
                ..Default::default()
            },
            attachment_size: [16, 16],
            viewport: [0., 0., 16., 16., 0., 1.],
            surface: destination,
            metrics: ViewportMetrics::new([16., 16.]),
            custom_projection: false,
            stamp,
            elapsed: 0.,
        }
        .configure_state(&mut state);
        let stats = renderer
            .prepare_with_resolver(
                &mut state,
                gpu.queue(),
                &list,
                key,
                surface,
                &fret_render::font_resolver(|id| doc.font(id)),
            )
            .unwrap();
        assert_eq!(stats.glyph_instances, 1);
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &output,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            renderer
                .render_screen(&state, &mut UiRenderPass::new(&mut pass, [16, 16]))
                .unwrap();
        }
        gpu.queue().submit([encoder.finish()]);
        let pixels = readback(&gpu, &texture, Extent2d::new(16, 16).unwrap());
        if format == Rgba8Unorm {
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] > expected as u8 + 20 && p[0] < 254)
            );
            match destination {
                UiSurface::Offscreen { .. } => linear = pixels.clone(),
                UiSurface::WorldSpace3D { .. } if world_transfer == crate::ColorTransfer::Srgb => {
                    assert_eq!(pixels[..4], linear[..4]);
                    assert_ne!(pixels, linear);
                }
                UiSurface::WorldSpace3D { .. } => assert_eq!(pixels, linear),
                UiSurface::ScreenOverlay { .. } => assert_ne!(pixels, linear),
            }
        }
        let red = if format == Rgba16Float {
            u16::from_le_bytes([pixels[0], pixels[1]])
        } else {
            u16::from(pixels[0])
        };
        assert!(
            red.abs_diff(expected) <= 1,
            "{format:?} expected {expected}, read {red}"
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn oversized_clipped_prewarm_does_not_block_visible_text_or_next_frame() {
    let gpu = ui_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    let mut ui = Ui::default();
    let id = ui.mount_overlay(
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap(),
    );
    let budget = GlyphAtlasBudget::new(1, 128 * 128);
    ui.set_text_render_settings(
        id,
        UiTextRenderSettings {
            atlas_budget: budget,
            ..Default::default()
        },
    );
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let (color, mut frame) = screen_frames(&gpu);
    let extent = Extent2d::new(320, 160).unwrap();
    assert!(!frame(&mut renderer));
    let visible = readback(&gpu, &color, extent);
    let count = ui.work(id).unwrap().glyphs;
    {
        let mut doc = ui.document_mut(id).unwrap();
        let mut large = doc.draw_list().glyphs()[0];
        let mut clipped = Vec::new();
        for size in 96..110 {
            large.key.size_px_q4 = size * 16;
            large.x = 4096.;
            clipped.push(large);
        }
        let mut probe = WgpuUiRenderer::new(gpu.device(), gpu.adapter()).unwrap();
        probe.set_glyph_atlas_budget(budget);
        let surface = UiSurface::ScreenOverlay {
            width: 320.,
            height: 160.,
            scale_factor: 1.,
        };
        let progress = probe
            .prewarm_glyphs(
                gpu.queue(),
                fret_wgpu::GlyphPrewarmRequest::new(
                    doc.draw_list().font_scope(),
                    (surface, Mat4::IDENTITY.to_cols_array_2d()),
                    &clipped,
                    fret_render::GlyphRunSource::Text {
                        start: 0,
                        count: clipped.len() as u32,
                    },
                ),
                doc.fonts(),
            )
            .unwrap();
        assert!(progress.deferred > 0);
        assert_eq!(progress.pressure, GlyphAtlasPressure::BudgetExhausted);
        doc.test_draw_list_mut()
            .push_glyph_run(&clipped, fret_render::Color::WHITE);
    }
    // Success would leave one glyph pending. Failure cancels the entire request.
    ui.queue_glyph_prewarm(id, NonZeroU32::new(count as u32 + 13).unwrap());
    for _ in 0..2 {
        assert!(!frame(&mut renderer));
        assert_eq!(ui.work(id).unwrap().glyphs, count + 14);
        assert!(ui.surfaces.borrow()[&id].prewarm_batch.is_none());
        assert_eq!(readback(&gpu, &color, extent), visible);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn quota_one_rejects_an_oversized_reload_before_publishing() {
    let gpu = ui_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    let mut ui = Ui::default();
    let id = ui.mount_overlay(
        UiDocument::from_fretb(
            include_bytes!("../../fixtures/overlay_background.fretb"),
            "Hud",
        )
        .unwrap(),
    );
    let settings = UiTextRenderSettings {
        atlas_budget: GlyphAtlasBudget::new(1, 32 * 32),
        max_new_glyphs_per_prepare: NonZeroU32::MIN,
        ..Default::default()
    };
    ui.set_text_render_settings(id, settings);
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let (color, mut frame) = screen_frames(&gpu);
    let extent = Extent2d::new(320, 160).unwrap();
    assert!(!frame(&mut renderer));
    let pixels = readback(&gpu, &color, extent);
    let key = ui.document(id).unwrap().draw_list().cache_key();
    // Prove the same budget would have admitted the throttled first frame.
    let mut candidate =
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap();
    candidate.prepare_for_inspection(320., 160., 1.).unwrap();
    let mut probe = SurfaceGpu::new(
        &gpu,
        crate::overlay::FretBudget::for_adapter(gpu.adapter()),
        settings,
    )
    .unwrap();
    let mut state = probe.renderer.create_pass_state();
    let stats = probe
        .renderer
        .prepare_with_resolver(
            &mut state,
            gpu.queue(),
            candidate.draw_list(),
            PassTargetKey::new(color.format()),
            UiSurface::ScreenOverlay {
                width: 320.,
                height: 160.,
                scale_factor: 1.,
            },
            &fret_render::font_resolver(|id| candidate.font(id)),
        )
        .unwrap();
    assert_eq!(stats.atlas_rasterizations, 1);
    assert_eq!(state.glyph_atlas_pressure(), GlyphAtlasPressure::WorkQuota);
    let patch = crate::mounted_asset::UiBundlePatch {
        program: crate::test_bundle(include_bytes!("../../fixtures/overlay_text.fretb")),
        resources: Arc::default(),
    };
    ui.surfaces.borrow_mut().get_mut(&id).unwrap().pending_patch = Some(patch.clone());
    assert!(!frame(&mut renderer));
    {
        let surfaces = ui.surfaces.borrow();
        let surface = &surfaces[&id];
        let error = surface.reload_error.as_deref().unwrap();
        assert!(error.to_lowercase().contains("atlas"), "{error}");
        assert!(surface.pending_patch.is_none());
        assert_eq!(surface.document.draw_list().cache_key(), key);
        assert_eq!(readback(&gpu, &color, extent), pixels);
    }
    ui.set_text_render_settings(
        id,
        UiTextRenderSettings {
            atlas_budget: Default::default(),
            ..settings
        },
    );
    ui.surfaces.borrow_mut().get_mut(&id).unwrap().pending_patch = Some(patch);
    frame(&mut renderer);
    assert!(ui.surfaces.borrow()[&id].reload_error.is_none());
    assert!(ui.work(id).unwrap().glyphs > 1);
    assert!(ui.work(id).unwrap().atlas_rasterizations <= 1);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn failed_rasters_stall_until_prepared_peer_pins_are_released() {
    let context = ui_gpu();
    let mut gpu = SurfaceGpu::new(
        &context,
        crate::overlay::FretBudget::for_adapter(context.adapter()),
        UiTextRenderSettings {
            atlas_budget: GlyphAtlasBudget::new(1, 4 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap();
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    let mut list = DrawList::new();
    list.set_font_scope(doc.draw_list().font_scope());
    list.push_glyph_run(&doc.draw_list().glyphs()[..1], fret_render::Color::WHITE);
    let fonts = doc.fonts();
    let world = UiSurface::WorldSpace3D {
        width: 320.,
        height: 160.,
        pixels_per_unit: 100.,
        raster_scale: 1.,
        model_matrix: Mat4::IDENTITY.to_cols_array_2d(),
    };
    let key = PassTargetKey::new(wgpu::TextureFormat::Rgba8Unorm);
    let prepare = |gpu: &mut SurfaceGpu, slot: usize| {
        gpu.renderer
            .prepare_with(
                &mut gpu.states[slot],
                context.queue(),
                &list,
                key,
                world,
                fret_wgpu::PrepareConfig::new()
                    .with_fonts(fonts)
                    .with_distance_field_mode(gpu.applied_settings.distance_field),
            )
            .unwrap()
    };
    for _ in 0..3 {
        gpu.states.push(gpu.renderer.create_pass_state());
    }
    assert_eq!(prepare(&mut gpu, 0).glyph_instances, 1);
    let device = context.device();
    context.callbacks().set_wake_hook(Some(Arc::new(|| {})));
    let color = test_target(device, 320, 160, key.color_format());
    let output = color.create_view(&Default::default());
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &output,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations::default(),
            })],
            ..Default::default()
        });
        gpu.renderer
            .render_with_projection(
                &gpu.states[0],
                &mut UiRenderPass::new(&mut pass, [320, 160]),
                Mat4::IDENTITY.to_cols_array_2d(),
            )
            .unwrap();
    }
    gpu.apply_settings(
        UiTextRenderSettings {
            distance_field: DistanceFieldMode::Mtsdf,
            ..gpu.applied_settings
        },
        gpu.budget,
    );
    for retry in [true, false] {
        let stats = prepare(&mut gpu, 1);
        let pressure = gpu.states[1].glyph_atlas_pressure();
        assert_eq!(pressure, GlyphAtlasPressure::PinnedByPeer);
        assert!(stats.atlas_rasterizations > 0);
        assert_eq!(
            gpu.wakes.retry(1, 1, list.cache_key(), pressure, stats),
            retry
        );
    }
    release_peer_pins(&mut gpu.states, &mut gpu.wakes, 1);
    assert_eq!(gpu.states.len(), 2);
    assert_eq!(prepare(&mut gpu, 1).deferred_glyph_rasters, 1);
    assert_eq!(
        gpu.states[1].glyph_atlas_pressure(),
        GlyphAtlasPressure::AwaitingSubmit
    );
    let hub = context.callbacks();
    encoder.on_submitted_work_done(gpu.wakes.completion(hub.redraw_waker().unwrap()).unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    assert!(!hub.take_redraw_request());
    context.queue().submit([encoder.finish()]);
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    assert!(hub.take_redraw_request());
    assert_eq!(prepare(&mut gpu, 1).glyph_instances, 1);
    assert_eq!(
        gpu.states[1].glyph_atlas_pressure(),
        GlyphAtlasPressure::None
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn switching_from_fixed_to_quantized_density_resets_the_panel() {
    use crate::WorldTextDensity::*;
    let gpu = ui_gpu();
    let mut settings = settings();
    settings.world_density = Fixed(1.3);
    let mut surface = super::super::SurfaceGpu::new(
        &gpu,
        crate::overlay::FretBudget::for_adapter(gpu.adapter()),
        settings,
    )
    .unwrap();
    assert_eq!(surface.density.select(settings.world_density, 1.3).0, 1.3);
    settings.world_density = Quantized {
        min: 1.,
        max: 4.,
        hysteresis: 0.25,
    };
    surface.apply_settings(settings, surface.budget);
    assert_eq!(surface.density.select(settings.world_density, 1.3).0, 1.5);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn snapshot_budget_is_shared_after_live_removal_and_under_pressure() {
    use nara_core::MemoryPressureLevel::*;
    use nara_render_core::gpu::{
        RenderBudgetPreset, RenderMemoryBudget, RenderMemoryPressure, RuntimeRenderProfile,
    };
    let mut renderer = Renderer::new(ui_gpu());
    let mut world = World::new();
    let mut ui = Ui::default();
    let ids = [0, 1].map(|_| {
        ui.mount_overlay(
            UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud")
                .unwrap(),
        )
    });
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let snapshot = RuntimeRenderProfile {
        contract: Default::default(),
        budget: RenderBudgetPreset::CompactTbdr,
    }
    .resolve();
    world.insert_resource(snapshot);
    for (live, pressure, expected) in [
        (false, Nominal, 8),
        (true, Nominal, 12),
        (false, Nominal, 8),
        (false, Elevated, 4),
        (false, Critical, 2),
    ] {
        if live {
            world.insert_resource(RenderMemoryBudget {
                max_total_ui_atlas_bytes: Some(12 << 20),
                ..RenderMemoryBudget::for_target()
            });
        } else {
            world.remove_resource::<RenderMemoryBudget>();
        }
        world.insert_resource(RenderMemoryPressure(pressure));
        renderer.sync_memory_pressure(&world, false);
        let budget = renderer.effective_memory_budget(&world);
        if !live {
            assert_eq!(budget, snapshot.memory);
        }
        assert_eq!(
            ids.map(|id| ui.effective_glyph_atlas_budget(id).unwrap().max_bytes),
            [expected << 19; 2]
        );
    }
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn two_surface_layers_share_one_submission_allowance() {
    use nara_render_core::gpu::RenderMemoryBudget;
    let gpu = ui_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    let mut world = World::new();
    let mut ui = Ui::default();
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let layer = || {
        UiDocument::new(
            crate::parse_blueprint(
                r#"@fret(1)
export component Panel() {
    stack(w: 1280px, h: 1280px, opacity: 0.5, bg: #008800) {
        frame(w: 1280px, h: 1280px, bg: #880000)
    }
}"#,
            )
            .unwrap(),
            "Panel",
        )
        .unwrap()
    };
    let extent = Extent2d::new(1280, 1280).unwrap();
    let window = Window {
        resolution: WindowResolution::new(1280, 1280),
        ..Default::default()
    };
    let format = wgpu::TextureFormat::Bgra8UnormSrgb;
    let color = test_target(gpu.device(), 1280, 1280, format);
    let output = color.create_view(&Default::default());
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut draw = |index, limit| {
        world.insert_resource(RenderMemoryBudget {
            max_active_texture_bytes: Some(limit),
            ..RenderMemoryBudget::desktop()
        });
        let views = ExtractedViews::default();
        let mut builder = nara_render_core::RenderFrameBuilder::new(generation, index, &views);
        builder.primary_window(Some(window.id));
        builder.add_window(&window, true);
        let frame = builder.build().unwrap();
        renderer.render_frame(
            &world,
            &frame,
            &[(
                window.id,
                RenderTargetView {
                    view: &output,
                    format,
                    extent,
                },
            )],
        )
    };
    let first = ui.mount_overlay(layer());
    draw(1, 16 << 20).unwrap();
    assert!(
        ui.document(first)
            .unwrap()
            .draw_list()
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, DrawCmd::PushLayer { .. }))
    );
    let second = ui.mount_overlay(layer());
    assert!(
        matches!(draw(2, 16 << 20),Err(WgpuRenderError::Validation(message)) if message.contains("GPU admission exceeded"))
    );
    draw(3, 32 << 20).unwrap();
    ui.unmount(first).unwrap();
    draw(4, 16 << 20).unwrap();
    assert!(ui.work(second).unwrap().draw_calls > 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn two_surface_page_limits_shrink_without_retaining_private_capacity() {
    let context = ui_gpu();
    let budget = FretBudget::from_world(&World::new());
    let mut gpu = SurfaceGpu::new(&context, budget, Default::default()).unwrap();
    for pages in [2, 1, 0, 2] {
        let requested = GlyphAtlasBudget::new(pages, 4 << 20);
        gpu.apply_settings(
            UiTextRenderSettings {
                atlas_budget: requested,
                ..Default::default()
            },
            budget,
        );
        let (public, private) = glyphs::atlas_budgets(gpu.applied_settings.atlas_budget, budget);
        assert_eq!(gpu.renderer.private_glyph_atlas_budget(), private);
        assert_eq!(public.max_pages + private.max_pages, pages);
        assert_eq!(public.max_bytes + private.max_bytes, requested.max_bytes);
        assert_eq!(private.max_pages, usize::from(pages == 2));
    }
}
