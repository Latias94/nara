use super::*;
use fret_render::{ColorTransfer, MaterialId};

fn isolated_list(material: Option<MaterialId>) -> fret_render::DrawList {
    let mut list = fret_render::DrawList::new();
    let bounds = fret_render::Rect::new(0., 0., 64., 64.);
    list.push(DrawCmd::PushLayer {
        opacity: 0.5,
        blend_mode: fret_render::BlendMode::SrcOver,
        bounds,
        effect: None,
    });
    if let Some(material) = material {
        list.push_material(bounds, material, &[], 1., 4);
    } else {
        list.push_quad(
            bounds,
            fret_render::Color::WHITE,
            Default::default(),
            1.,
            Default::default(),
        );
    }
    list.push(DrawCmd::PopLayer);
    list
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pending_first_publication_reapplies_tighter_and_relaxed_limits() {
    use nara_render_core::gpu::RenderMemoryBudget;
    let context = ui_gpu();
    let target = PassTargetKey::new(wgpu::TextureFormat::Bgra8UnormSrgb);
    let list = isolated_list(None);
    let surface = UiSurface::ScreenOverlay {
        width: 64.,
        height: 64.,
        scale_factor: 1.,
    };
    let budget = |bytes| {
        let mut world = nara_ecs::World::new();
        world.insert_resource(RenderMemoryBudget {
            max_active_texture_bytes: Some(bytes),
            ..Default::default()
        });
        crate::overlay::FretBudget::from_world(&world)
    };
    for (old, new) in [(16_000_000, 0), (0, 16_000_000)] {
        let mut live = SurfaceGpu::new(&context, budget(old), Default::default()).unwrap();
        let candidate = SurfaceGpu::new(&context, budget(old), Default::default()).unwrap();
        live.publish_after_pending_validation(candidate.renderer, target, budget(new));
        let mut state = live.renderer.create_pass_state();
        let result = live
            .renderer
            .prepare(&mut state, context.queue(), &list, target, surface);
        if new == 0 {
            assert!(matches!(
                result,
                Err(fret_wgpu::RenderError::GpuAdmissionExceeded { limit: 0, .. })
            ));
        } else {
            result.unwrap();
            assert_eq!(state.layer_count(), 1);
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn bgra_material_survives_desktop_to_compact_sdr_layer_switch() {
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget};
    let context = ui_gpu();
    let mut world = nara_ecs::World::new();
    let mut budget = |preset| {
        world.insert_resource(RenderMemoryBudget::for_preset(preset));
        crate::overlay::FretBudget::from_world(&world)
    };
    let desktop = budget(RenderBudgetPreset::Desktop);
    let mut gpu = SurfaceGpu::new(&context, desktop, Default::default()).unwrap();
    let target = PassTargetKey::new(wgpu::TextureFormat::Bgra8UnormSrgb);
    let (material, snapshot) = gpu.publish_test_material(target);
    let list = isolated_list(Some(material));
    let surface = UiSurface::ScreenOverlay {
        width: 64.,
        height: 64.,
        scale_factor: 1.,
    };
    for policy in [desktop, budget(RenderBudgetPreset::CompactTbdr)] {
        gpu.apply_settings(Default::default(), policy);
        gpu.assert_material_reusable(&snapshot, target);
        let mut state = gpu.renderer.create_pass_state();
        state.set_glyph_display_transfer(ColorTransfer::Srgb);
        gpu.renderer
            .prepare_with(
                &mut state,
                context.queue(),
                &list,
                target,
                surface,
                fret_wgpu::PrepareConfig::new().with_budget_preset(policy.preset),
            )
            .unwrap();
        assert_eq!(state.layer_count(), 1);
        let mut encoder = context.device().create_command_encoder(&Default::default());
        gpu.renderer
            .prepare_layers_with(
                &mut state,
                &mut encoder,
                fret_wgpu::LayerPrepassConfig::new(
                    [64, 64],
                    fret_wgpu::BackdropSource::Clear(wgpu::Color::TRANSPARENT),
                ),
            )
            .unwrap();
        assert!(state.last_stats().layer_attachment_bytes > 0);
        context.queue().submit([encoder.finish()]);
    }
    context
        .device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    nara_render_core::gpu::Renderer::new(context)
        .check_errors()
        .unwrap();
}
