//! 3D renderer adapter over [`nara_gpu_driven_3d`].

use nara_render_core::{
    ExtractedView, RenderFramePacket,
    gpu::{
        RenderPassContext, WgpuRenderError,
        mesh_asset::{MeshPool, Vertex, index_ranges},
    },
};

pub use nara_gpu_driven_3d::GpuDrivenConfig;
pub(super) use nara_gpu_driven_3d::*;

use crate::MsaaSamples;

use super::{
    batch::{ViewBatches, ViewDraws},
    instances::Draw,
    scene::Scene,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/gpu_driven/render_tests.rs"]
mod render_tests;

pub(in crate::gpu) fn instance_bounds(
    draw: &Draw,
    draw_slot: u32,
    lod_group_plus_one: u32,
) -> Option<InstanceBounds> {
    Some(InstanceBounds::from_aabb(
        draw.bounds?,
        draw_slot,
        lod_group_plus_one,
    ))
}

pub(super) fn standalone_indirect(scene: &Scene, draw: &Draw) -> bool {
    draw.mesh.0.aux().is_some()
        || scene
            .instances
            .materials
            .get(draw.material)
            .custom
            .is_some()
        || draw.multi.is_some_and(|m| m.lod_arguments != 0)
}

pub(super) fn record_counts(
    driven: &mut GpuDriven,
    frame: &RenderFramePacket,
    draws: &ViewDraws,
    scene: &Scene,
) {
    driven.record_view_counts(frame, |view_id| {
        let batches = draws.view(view_id).ok()?;
        let eligible = batches.indirect_arguments as usize
            + batches
                .opaque()
                .iter()
                .filter(|batch| batch.indirect.is_some())
                .filter_map(|batch| {
                    scene.instances.draws[batch.draw]
                        .multi
                        .map(|m| m.lod_arguments)
                })
                .sum::<usize>();
        Some((eligible, batches.direct_draws(scene)))
    });
}

pub(super) fn cull_main(
    driven: &mut GpuDriven,
    context: &mut RenderPassContext<'_>,
    (view, samples): (&ExtractedView, MsaaSamples),
    (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
    vertices: &mut Vec<Vertex>,
) -> Result<(), WgpuRenderError> {
    driven.cull_main(
        context,
        (view, samples == MsaaSamples::X4),
        || batches.camera.mapping.world_to_clip_matrix(),
        || batches.camera.relative_origin(None),
        |context, scratch, pool, extra| {
            fill_views(
                scratch,
                context,
                (batches, scene, slots),
                (pool, vertices),
                extra,
            )
        },
    )
}

pub(super) fn append_bounds(
    bounds: &mut Vec<InstanceBounds>,
    scene: &Scene,
    instances: &[u32],
    lod_group_plus_one: u32,
) -> Result<(), WgpuRenderError> {
    let mut remaining = instances;
    while let Some((&slot, tail)) = remaining.split_first() {
        if let Some(run) = scene.instances.dense_run(slot, remaining) {
            if lod_group_plus_one == 0 {
                bounds.extend_from_slice(run);
            } else {
                bounds.extend(run.iter().map(|row| row.with_lod_group(lod_group_plus_one)));
            }
            remaining = &remaining[run.len()..];
        } else {
            let draw = &scene.instances.draws[slot as usize];
            bounds
                .push(instance_bounds(draw, slot, lod_group_plus_one).ok_or(missing_cull_data())?);
            remaining = tail;
        }
    }
    Ok(())
}

fn fill_views(
    scratch: &mut CullScratch,
    context: &mut RenderPassContext<'_>,
    (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
    (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
    extra: &mut LodCommands,
) -> Result<(), WgpuRenderError> {
    extra.clear();
    let batches_iter = || {
        batches
            .opaque()
            .iter()
            .filter_map(|batch| batch.indirect.map(|id| (batch, id)))
    };
    scratch.bounds.clear();
    scratch.clear_templates();
    let mut next_slot: u32 = batches_iter()
        .map(|(batch, _)| batch.instances.len() as u32)
        .sum();
    scratch
        .bounds
        .try_reserve(next_slot as usize)
        .map_err(|_| WgpuRenderError::Capacity("3D culling bounds"))?;
    scratch.reserve_templates(batches.indirect_arguments as usize)?;
    let mut next_arg = batches.indirect_arguments;
    for (batch, id) in batches_iter() {
        let draw = &scene.instances.draws[batch.draw];
        let pooled = if standalone_indirect(scene, draw) {
            None
        } else {
            Some(
                pool.upload(context, &draw.mesh, vertices)?
                    .ok_or(missing_cull_data())?,
            )
        };
        let instances = &slots[batch.instances.start as usize..batch.instances.end as usize];
        let mut lod_meshes = [None, None];
        let mut transitions = [[f32::INFINITY, 0.0]; 2];
        let mut lod_count = 1u32;
        for (i, level) in draw
            .multi
            .into_iter()
            .flat_map(|_| scene.instances.multi_lods(draw.entity))
            .take(2)
            .enumerate()
        {
            lod_meshes[i] = Some(&level.mesh);
            transitions[i] = level.transition;
            lod_count = (i + 2) as u32;
        }
        let bounds_base = id.instance_base;
        let lod_group_plus_one = if lod_count > 1 { id.argument + 1 } else { 0 };
        debug_assert_eq!(scratch.bounds.len(), bounds_base as usize);
        append_bounds(&mut scratch.bounds, scene, instances, lod_group_plus_one)?;
        let lod_iter = std::iter::once((0u32, &draw.mesh)).chain(
            lod_meshes
                .into_iter()
                .enumerate()
                .filter_map(|(i, mesh)| Some(((i + 1) as u32, mesh?))),
        );
        for (lod, mesh) in lod_iter {
            let submeshes = index_ranges(&mesh.0).count() as u32;
            let current = if lod == 0 {
                id
            } else {
                let current = IndirectBatch {
                    argument: next_arg,
                    instance_base: next_slot,
                };
                next_arg += submeshes;
                next_slot += instances.len() as u32;
                extra.entry(batch.draw).or_insert([None, None])[lod as usize - 1] = Some(current);
                current
            };
            if pooled.is_none() {
                context.mesh_buffers(&mesh.0)?;
            }
            let offsets = pooled
                .as_ref()
                .map_or((0, 0), |mesh| (mesh.first_index(), mesh.base_vertex()));
            scratch.write_commands(
                &mesh.0,
                current,
                bounds_base,
                batch.instances.clone(),
                offsets,
                (lod, lod_count, transitions),
            );
        }
    }
    scratch.slot_stride = next_slot;
    Ok(())
}
