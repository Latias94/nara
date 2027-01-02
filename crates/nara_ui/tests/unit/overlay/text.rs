use super::*;
use crate::{UiGlyphAtlasPressure, WorldTextDensity};
use fret_render::{FontScope, GlyphRunSource};
use fret_wgpu::FrameStats;
use std::num::NonZeroU32;

#[test]
fn prewarm_walk_resumes_public_ranges_only_and_restores_nested_transforms() {
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap();
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    let glyphs = doc.draw_list().glyphs();
    let mut list = DrawList::new();
    let color = fret_render::Color::WHITE;
    let outer = Mat4::from_translation(Vec3::X);
    let inner = Mat4::from_scale(Vec3::splat(2.));
    list.push_transform(outer.to_cols_array_2d());
    list.push_glyph_run(&glyphs[..3], color);
    list.push_transform(inner.to_cols_array_2d());
    list.append_glyphs_at(&glyphs[3..5], [0., 0.]);
    list.push_glyph_pass(
        GlyphRunSource::PrivateText { start: 3, count: 2 },
        color,
        [0., 0.],
        0.,
    );
    list.push_glyph_run(&glyphs[5..6], color);
    list.push(DrawCmd::PopTransform);
    list.push_glyph_run(&glyphs[6..7], color);
    list.push(DrawCmd::PopTransform);
    list.push_glyph_run(&glyphs[7..8], color);
    let mut cursor = PrewarmCursor::new(&list);
    let mut warmed = Vec::new();
    let batch = NonZeroU32::new(2).unwrap();
    for more in [true, true, false] {
        let before = warmed.len();
        assert_eq!(
            cursor
                .visit(&list, batch, |matrix, _, slice| {
                    warmed.extend(slice.iter().map(|glyph| (matrix, *glyph)));
                    Ok(())
                })
                .unwrap(),
            more
        );
        assert_eq!(warmed.len() - before, 2);
    }
    assert_eq!(
        warmed,
        [
            (outer, glyphs[0]),
            (outer, glyphs[1]),
            (outer, glyphs[2]),
            (outer * inner, glyphs[5]),
            (outer, glyphs[6]),
            (Mat4::IDENTITY, glyphs[7])
        ]
    );
    list.set_font_scope(FontScope::new(123, 5));
    assert!(
        cursor
            .visit(&list, batch, |matrix, _, slice| {
                assert_eq!(matrix, outer);
                assert_eq!(slice, &glyphs[..2]);
                Ok(())
            })
            .unwrap()
    );
    // Even an entirely new list identity does not reset a request for this scope.
    let mut next = list.clone();
    next.push_transform(Mat4::IDENTITY.to_cols_array_2d());
    next.push(DrawCmd::PopTransform);
    let mut next_batch = Vec::new();
    assert!(
        cursor
            .visit(&next, batch, |_, _, slice| {
                next_batch.extend_from_slice(slice);
                Ok(())
            })
            .unwrap()
    );
    assert_eq!(next_batch, [glyphs[2], glyphs[5]]);
    let mut private = DrawList::new();
    private.append_glyphs_at(&glyphs[..1], [0., 0.]);
    private.push_glyph_pass(
        GlyphRunSource::PrivateText { start: 0, count: 1 },
        color,
        [0., 0.],
        0.,
    );
    assert!(
        !cursor
            .visit(&private, batch, |_, _, _| panic!(
                "private text reached public atlas"
            ))
            .unwrap()
    );
}

#[test]
fn peer_pressure_requires_progress_after_one_retry() {
    use GlyphAtlasPressure::*;
    let mut wakes = GlyphWakes::default();
    let key = DrawList::new().cache_key();
    let idle = FrameStats::default().with(|s| {
        s.atlas_rasterizations = 4;
        s.deferred_glyph_rasters = 4;
    });
    assert!(wakes.retry(1, 1, key, PinnedByPeer, idle));
    for _ in 0..3 {
        assert!(!wakes.retry(0, 0, key, None, idle));
        assert!(!wakes.retry(1, 1, key, PinnedByPeer, idle));
    }
    assert!(wakes.retry(1, 2, key, PinnedByPeer, idle));
    assert!(!wakes.retry(1, 2, key, PinnedByPeer, idle));
    wakes.retain_slots(1);
    assert!(wakes.retry(1, 1, key, PinnedByPeer, idle));
    assert!(wakes.retry(1, 1, DrawList::new().cache_key(), PinnedByPeer, idle));
    assert!(wakes.retry(0, 0, key, PinnedByPeer, idle));
    assert!(!wakes.retry(0, 0, key, PinnedByPeer, idle));
    for progress in [
        idle.with(|s| s.deferred_glyph_rasters = 3),
        idle.with(|s| s.glyph_evictions = 1),
        idle.with(|s| s.reclaimed_tiles = 1),
    ] {
        assert!(wakes.retry(0, 0, key, PinnedByPeer, progress));
        for _ in 0..10 {
            assert!(!wakes.retry(0, 0, key, PinnedByPeer, idle));
        }
    }
    for (pressure, retry) in [
        (None, false),
        (WorkQuota, true),
        (AwaitingSubmit, false),
        (BudgetExhausted, false),
    ] {
        assert_eq!(wakes.retry(0, 0, key, pressure, idle), retry);
        assert!(wakes.retry(0, 0, key, PinnedByPeer, idle));
        assert!(!wakes.retry(0, 0, key, PinnedByPeer, idle));
    }
}

#[test]
fn camera_density_is_order_independent_layer_filtered_and_stable_near_thresholds() {
    let mut ui = Ui::default();
    let id = ui.mount(document(), panel(Mat4::from_translation(Vec3::Z * 0.5)));
    let mut surfaces = ui.surfaces.borrow_mut();
    let surface = surfaces.get_mut(&id).unwrap();
    surface.world.layers = Some(RenderLayers::layer(0));
    let camera = |scale| view(Mat4::from_scale(Vec3::new(scale, scale, 1.0)));
    let far = camera(1.0);
    let near = camera(2.29);
    let mut hidden = camera(4.0);
    hidden.view_layers = RenderLayers::layer(1).mask();
    let policy = WorldTextDensity::Quantized {
        min: 1.,
        max: 3.,
        hysteresis: 0.1,
    };
    let resolve = |last, views: &[ExtractedView]| {
        policy.resolve(last, OverlayKind::World.max_density(surface, views))
    };
    assert_eq!(resolve(None, &[far, near, hidden]), 2.5);
    assert_eq!(resolve(None, &[near, far]), 2.5);
    assert_eq!(resolve(Some(2.), &[far, near]), 2.);
    assert_eq!(resolve(Some(2.), &[far, camera(2.36)]), 2.5);
    assert_eq!(resolve(Some(2.5), &[camera(2.2)]), 2.5);
    assert_eq!(resolve(Some(2.5), &[camera(2.14)]), 2.);
    assert_eq!(resolve(None, &[camera(4.)]), 3.);
    for (input, expected) in [(0., 1.), (f32::NAN, 1.), (2.2, 2.2), (8., 4.)] {
        assert_eq!(
            UiTextRenderSettings {
                world_density: WorldTextDensity::Fixed(input),
                ..Default::default()
            }
            .sanitized()
            .world_density
            .resolve(None, 1.),
            expected
        );
    }
}

#[test]
fn view_work_sums_costs_and_reports_peak_residency_and_pressure() {
    let first = UiFrameWork {
        new_buffers: 1,
        new_textures: 2,
        instance_upload_bytes: 3,
        atlas_upload_bytes: 4,
        draw_calls: 5,
        glyphs: 6,
        atlas_rasterizations: 7,
        atlas_pages: 8,
        atlas_bytes: 900,
        glyph_evictions: 10,
        reclaimed_tiles: 11,
        deferred_glyph_rasters: 12,
        has_deferred_glyphs: true,
        glyph_atlas_pressure: UiGlyphAtlasPressure::WorkQuota,
    };
    let mut total = first;
    total.accumulate(UiFrameWork {
        atlas_pages: 7,
        atlas_bytes: 1000,
        glyphs: 3,
        glyph_atlas_pressure: UiGlyphAtlasPressure::PinnedByPeer,
        ..first
    });
    total.accumulate(Default::default());
    assert_eq!(
        total,
        UiFrameWork {
            new_buffers: 2,
            new_textures: 4,
            instance_upload_bytes: 6,
            atlas_upload_bytes: 8,
            draw_calls: 10,
            glyphs: 6,
            atlas_rasterizations: 14,
            atlas_pages: 8,
            atlas_bytes: 1000,
            glyph_evictions: 20,
            reclaimed_tiles: 22,
            deferred_glyph_rasters: 24,
            has_deferred_glyphs: true,
            glyph_atlas_pressure: UiGlyphAtlasPressure::PinnedByPeer
        }
    );
}

#[test]
fn prewarm_coalesces_offsets_and_excludes_transparent_stroked_and_unsnapped_runs() {
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap();
    doc.prepare_for_inspection(320., 160., 1.).unwrap();
    let glyphs = &doc.draw_list().glyphs()[..1];
    let mut list = DrawList::new();
    let run = list.append_glyphs_at(glyphs, [0., 0.]);
    let white = fret_render::Color::WHITE;
    list.push_glyph_pass(run, white, [5., 7.], 0.);
    list.push_glyph_pass(run, white, [0., 0.], 1.);
    list.push_glyph_pass(
        run,
        fret_render::Color::from_linear(1., 1., 1., 0.),
        [0., 0.],
        0.,
    );
    list.push_transform_with_snap(
        Mat4::IDENTITY.to_cols_array_2d(),
        fret_render::SnapMode::Preserve,
    );
    list.push_transform(Mat4::IDENTITY.to_cols_array_2d());
    list.push_glyph_run(glyphs, white);
    list.push(DrawCmd::PopTransform);
    list.push(DrawCmd::PopTransform);
    list.push_glyph_run(glyphs, white);
    let mut calls = 0;
    assert!(
        !PrewarmCursor::new(&list)
            .visit(&list, NonZeroU32::MAX, |_, _, slice| {
                calls += 1;
                assert_eq!(slice.len(), 2);
                assert_eq!(slice[0].x, glyphs[0].x + 5.);
                assert_eq!(slice[0].y, glyphs[0].y + 7.);
                assert_eq!(slice[1], glyphs[0]);
                Ok(())
            })
            .unwrap()
    );
    assert_eq!(calls, 1);
}

#[test]
fn settings_are_finite_and_density_steps_remain_reachable() {
    let mut ui = Ui::default();
    let mut settings = UiTextRenderSettings::default();
    let mut gamma = crate::GammaParams::default();
    gamma.gamma = f32::NAN;
    settings.coverage.gamma = Some(gamma);
    settings.coverage.hdr_white_scale = f32::NAN;
    settings.world_density = WorldTextDensity::Fixed(f32::INFINITY);
    ui.set_default_text_render_settings(settings);
    assert_eq!(
        ui.default_text_render_settings(),
        UiTextRenderSettings::default()
    );
    let id = ui.mount_overlay(document());
    for (min, max, hysteresis, expected) in [
        (1., 1.2, 0.1, (1., 1., 0.1)),
        (1.2, 3.9, 1., (1.5, 3.5, 0.25)),
        (f32::NAN, f32::NAN, f32::NAN, (1., 4., 0.)),
    ] {
        settings.world_density = WorldTextDensity::Quantized {
            min,
            max,
            hysteresis,
        };
        ui.set_text_render_settings(id, settings);
        let stored = ui.text_render_settings(id).unwrap();
        assert_eq!(stored, stored.sanitized());
        assert_eq!(
            stored.world_density,
            WorldTextDensity::Quantized {
                min: expected.0,
                max: expected.1,
                hysteresis: expected.2
            }
        );
        let top = stored.world_density.resolve(None, 4.);
        assert_eq!(top, expected.1);
        assert_eq!(stored.world_density.resolve(Some(top), 1.), expected.0);
    }
    let mut surfaces = ui.surfaces.borrow_mut();
    let surface = surfaces.get_mut(&id).unwrap();
    for transform in [Mat4::ZERO, Mat4::from_scale(Vec3::splat(f32::NAN))] {
        surface.mode = panel(transform);
        assert_eq!(
            OverlayKind::World.max_density(surface, &[view(Mat4::IDENTITY)]),
            1.
        );
    }
}

#[test]
fn sequential_targets_keep_one_layout_and_retry_at_the_late_peak() {
    let policy = WorldTextDensity::Quantized {
        min: 1.,
        max: 4.,
        hysteresis: 0.1,
    };
    let mut state = density::PanelDensity::default();
    assert_eq!(state.select(policy, 1.), (1., false));
    assert_eq!(state.select(policy, 3.), (1., true));
    assert_eq!(state.select(policy, 3.), (1., false));
    for _ in 0..3 {
        state.begin_frame();
        assert_eq!(state.select(policy, 1.), (3., false));
        assert_eq!(state.select(policy, 3.), (3., false));
    }
}

#[test]
fn public_and_private_glyph_residency_stay_inside_the_surface_share() {
    use fret_wgpu::{GlyphAtlasBudget, RenderBudgetPreset::*};
    use nara_render_core::gpu::{RenderBudgetPreset as NaraPreset, RenderMemoryBudget};
    for (host, preset) in [
        (NaraPreset::CompactTbdr, Compact),
        (NaraPreset::BalancedUma, Balanced),
        (NaraPreset::Desktop, Desktop),
    ] {
        let mut world = World::new();
        let mut memory = RenderMemoryBudget::for_preset(host);
        memory.max_total_ui_atlas_bytes = Some(preset.glyph_atlas_budget().max_bytes);
        world.insert_resource(memory);
        let budget = FretBudget::from_world(&world);
        assert_eq!(budget.preset, preset);
        for pages in [0, 1, 2, 1, 0] {
            let (public, private) =
                glyphs::atlas_budgets(GlyphAtlasBudget::new(pages, 4 << 20), budget);
            assert_eq!(public.max_pages + private.max_pages, pages);
            assert_eq!(public.max_bytes + private.max_bytes, 4 << 20);
            assert_eq!(private.max_pages, usize::from(pages == 2));
            assert_eq!(private.max_bytes > 0, pages == 2);
        }
        for bytes in [0, 1024, 1 << 20, 64 << 20, u64::MAX] {
            let (public, private) = glyphs::atlas_budgets(GlyphAtlasBudget::new(32, bytes), budget);
            assert_eq!(
                public.max_bytes + private.max_bytes,
                bytes.min(preset.glyph_atlas_budget().max_bytes)
            );
            assert!(private.max_bytes <= preset.private_glyph_atlas_budget().max_bytes);
            assert!(private.max_bytes > 0 || bytes <= 1024);
            assert!(public.max_pages + private.max_pages <= 32);
            assert!(private.distance_array_layers <= 1);
        }
    }
}

#[test]
fn live_memory_budget_overrides_the_desktop_profile_before_adapter_selection() {
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget, RuntimeRenderProfile};
    let mut world = World::new();
    assert!(RenderMemoryBudget::configured(&world).is_none());
    assert_eq!(
        RenderMemoryBudget::effective(&world),
        RenderMemoryBudget::for_target()
    );
    let desktop = RuntimeRenderProfile {
        contract: Default::default(),
        budget: RenderBudgetPreset::Desktop,
    };
    world.insert_resource(desktop.resolve());
    assert_eq!(
        FretBudget::from_world(&world).preset,
        fret_wgpu::RenderBudgetPreset::Desktop
    );
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::CompactTbdr,
    ));
    let compact = FretBudget::from_world(&world);
    assert_eq!(compact.preset, fret_wgpu::RenderBudgetPreset::Compact);
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_total_ui_atlas_bytes = Some(12 << 20);
    let overridden = FretBudget::from_world(&world);
    assert_eq!(overridden.preset, compact.preset);
    let (public, private) = glyphs::atlas_budgets(Default::default(), overridden);
    assert_eq!(public.max_bytes + private.max_bytes, 12 << 20);
}
