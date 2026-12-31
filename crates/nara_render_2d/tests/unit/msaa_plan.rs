use super::*;
use nara_render_core::{
    Color,
    gpu::{AttachmentWriteInfo, GraphResourceKey},
    graph::RenderGraph,
};
use wgpu::{Backend, TextureFormat, TextureUsages as Usage};

#[test]
fn msaa_graph_fuses_only_single_clear_passes_and_whitelists_tile_storage() {
    let loads = [
        ViewLoadOp::Clear(Color::BLACK),
        ViewLoadOp::ClearViewport(Color::BLACK),
        ViewLoadOp::Load,
    ];
    for backend in [Backend::Metal, Backend::Vulkan, Backend::Dx12] {
        for draws in [&[][..], &[false], &[true], &[false, true, false]] {
            let mut kinds = ProjectionKinds::default();
            for &immediate in draws {
                kinds.include(immediate);
            }
            let split = backend == Backend::Dx12 && draws.len() > 1;
            assert_eq!(kinds.splits_passes(backend), split);
            for saves in [None, Some(false), Some(true)] {
                for load in loads {
                    for canvas in [false, true] {
                        // including scissor-only canvases
                        let select = |samples| {
                            ColorPlan2d::select(
                                samples,
                                load,
                                false,
                                canvas,
                                kinds.splits_passes(backend),
                                saves == Some(true),
                            )
                            .msaa
                        };
                        assert_eq!(select(1), MsaaPlan2d::Off);
                        let plan = select(4);
                        let clear = matches!(load, ViewLoadOp::Clear(_));
                        let inline = clear && !canvas && !split;
                        let memoryless = inline && saves == Some(true);
                        let expected = if inline {
                            MsaaPlan2d::InlineResolve { memoryless }
                        } else {
                            MsaaPlan2d::MultiPass { prefill: !clear }
                        };
                        assert_eq!(
                            plan, expected,
                            "{backend:?} {draws:?} {saves:?} {load:?} canvas={canvas}"
                        );
                        check_graph(plan, !clear, inline, memoryless);
                    }
                }
            }
        }
    }
    assert!(
        MsaaPlan2d::Off
            .scratch(Extent2d::new(8, 8).unwrap(), TextureFormat::Rgba16Float)
            .is_none()
    );
}

#[test]
fn isolated_load_clears_transparent_without_promoting_load_to_memoryless() {
    for samples in [1, 4] {
        let plan = ColorPlan2d::select(samples, ViewLoadOp::Load, true, false, false, true);
        assert_eq!(plan.load, ViewLoadOp::Clear(Color::TRANSPARENT));
        if samples == 4 {
            assert_eq!(plan.msaa, MsaaPlan2d::MultiPass { prefill: false });
            check_graph(plan.msaa, false, false, false);
        } else {
            assert_eq!(plan.msaa, MsaaPlan2d::Off);
        }
    }
}

fn check_graph(plan: MsaaPlan2d, prefill: bool, inline: bool, memoryless: bool) {
    let key = GraphResourceKey::new("nara.2d", "2d.msaa_color");
    let (desc, intent) = plan
        .scratch(Extent2d::new(8, 8).unwrap(), TextureFormat::Rgba16Float)
        .unwrap();
    assert_eq!(desc.sample_count, 4);
    let expected = if memoryless {
        Usage::RENDER_ATTACHMENT | Usage::TRANSIENT_ATTACHMENT
    } else {
        Usage::RENDER_ATTACHMENT
    };
    assert_eq!(desc.usage, expected);
    assert_eq!(
        intent,
        memoryless.then_some(AttachmentIntent::single_clear_discard(
            AttachmentRole::Color
        ))
    );
    let mut graph = RenderGraph::new();
    let prior = graph.import("scene");
    let scene = graph.next_version(prior);
    let scratch = graph.transient(key.name, desc);
    let (color, reads) = if let Some(id) = plan.prefill_pass() {
        graph.add_pass(id, (), &[prior], &[scratch], &[]);
        (graph.next_version(scratch), Some(scratch))
    } else {
        (scratch, None)
    };
    let sprites = PassId("nara.2d.sprites");
    if let Some(id) = plan.resolve_pass() {
        graph.add_pass(sprites, (), reads.as_slice(), &[color], &[]);
        graph.add_pass(id, (), &[color], &[scene], &[]);
    } else {
        graph.add_pass(sprites, (), reads.as_slice(), &[color, scene], &[]);
    }
    let compiled = graph.compile().unwrap();
    let contains = |name| compiled.passes().iter().any(|p| p.id.0 == name);
    assert_eq!(contains("nara.2d.msaa_prefill"), prefill);
    assert_eq!(contains("nara.2d.msaa_resolve"), !inline);
    let info = AttachmentWriteInfo::new(
        Some(key),
        intent.unwrap_or_default(),
        compiled.write_is_discardable(color),
        Some(&compiled.slot_descriptors()[compiled.slot(color).unwrap()]),
    );
    assert_eq!(info.write_is_discardable, inline);
    assert_eq!(info.attachment_eligible_for_memoryless, memoryless);
}

#[test]
fn stencil_is_stored_even_when_the_canvas_step_has_no_graph_reader() {
    let desc = stencil_descriptor(Extent2d::new(8, 8).unwrap(), STENCIL_FORMAT);
    assert_eq!(desc.format, TextureFormat::Stencil8);
    assert_eq!(desc.usage, Usage::RENDER_ATTACHMENT);
    let key = GraphResourceKey::new("nara.2d", "2d.clip_stencil");
    let info = AttachmentWriteInfo::new(Some(key), AttachmentIntent::default(), true, Some(&desc));
    assert!(!info.attachment_eligible_for_memoryless);
}
