//! Bind shadow geometry and submit indirect groups and direct spans.

use super::*;

pub(super) fn record_indirect_shadow_groups<'a>(
    state: &mut DrawState<'a>,
    pass: &mut wgpu::RenderPass<'_>,
    (commands, groups): (&'a [DrawCommand], &[IndirectShadowGroup]),
    (views, offset): (&PbrViewGroups, u32),
    indirect: ShadowIndirectView<'a>,
    (layer, min_lod_bias, far): (u32, usize, bool),
    pass_static: Option<bool>,
) -> GpuResult<usize> {
    let mut bound_view = None;
    let mut draws = 0;
    for (index, run) in indirect.runs.iter().enumerate() {
        let group = &groups[run.batch_range.start];
        if pass_static.is_some_and(|want| group.is_static != want) {
            continue;
        }
        let draw = &commands[group.command as usize];
        if bound_view != Some(draw.view) {
            pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
            bound_view = Some(draw.view);
        }
        let first_lod = min_lod_bias.min(group.lod_count - 1);
        let levels = if far && draw.has_proxy() {
            3..4
        } else {
            first_lod..group.lod_count
        };
        let level = run.level;
        if levels.contains(&level) {
            if !draw.bind_mesh_level(state, pass, level, Some(indirect.clear_custom_group)) {
                continue;
            }
            draws += indirect.draw_run(state, pass, layer, index, group.instance_count);
        }
        draw.unbind_aux(pass);
    }
    Ok(draws)
}

pub(super) enum ShadowSource<'a> {
    Scene(&'a crate::gpu::Scene<'a>),
    #[cfg(not(target_family = "wasm"))]
    Prepared(&'a [[Option<&'a nara_asset::model::MeshAsset>; 4]]),
}

pub(super) fn record_spans<'a>(
    pass: &mut wgpu::RenderPass<'_>,
    (state, source): (&mut DrawState<'a>, ShadowSource<'_>),
    commands: &'a [DrawCommand],
    spans: &[ShadowCommand],
    views: &PbrViewGroups,
    offset: u32,
    (layer, bias, pass_static): (usize, bool, Option<bool>),
) -> GpuResult<usize> {
    let mut bound_view = None;
    let mut bound = None;
    let mut draws = 0;
    for (command, lod, slots) in layer_spans_filtered(spans, layer, bias, pass_static, |id, lod| {
        commands[id as usize].effective_lod(lod, layer)
    }) {
        let draw = &commands[command as usize];
        if bound != Some((command, lod)) {
            if bound_view != Some(draw.view) {
                pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
                bound_view = Some(draw.view);
            }
            if !draw.bind_mesh_level(state, pass, lod, None) {
                bound = None;
                continue;
            }
            bound = Some((command, lod));
        }
        match source {
            ShadowSource::Scene(scene) => {
                draws += draw.draw_bound_lod(state, pass, scene, slots, lod)
            }
            #[cfg(not(target_family = "wasm"))]
            ShadowSource::Prepared(meshes) => {
                state.clear_indirect_slots(pass);
                let mesh = meshes[command as usize][lod].expect("prepared shadow LOD");
                for range in index_ranges(mesh) {
                    state.stats.direct_draw_calls += 1;
                    pass.draw_indexed(range, 0, slots.clone());
                    draws += 1;
                }
            }
        }
    }
    Ok(draws)
}
