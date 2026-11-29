use std::{collections::HashMap, ops::Range};

use nara_render_core::gpu::WgpuRenderError;
use nara_scene::spatial::Frustum;

use super::{
    material::Alpha,
    mesh::MeshKey,
    scene::{Camera, Scene},
};

pub(super) struct DrawBatch {
    pub(super) draw: usize,
    pub(super) instances: Range<u32>,
}

#[derive(PartialEq, Eq, Hash)]
struct BatchKey<'a> {
    mesh: &'a MeshKey,
    material: usize,
    reflected: bool,
}

pub(super) fn append_view_batches(
    scene: &Scene,
    camera: Camera,
    frustum: Frustum,
    draw_indices: &mut Vec<u32>,
) -> Result<Vec<DrawBatch>, WgpuRenderError> {
    let mut visible: Vec<_> = scene
        .draws
        .iter()
        .enumerate()
        .filter(|(_, draw)| {
            draw.bounds
                .is_none_or(|bounds| frustum.intersects_aabb(bounds))
        })
        .map(|(index, draw)| {
            let blend = scene.materials[draw.material].alpha == Alpha::Blend;
            (index, blend, camera.distance(draw.center))
        })
        .collect();
    visible.sort_unstable_by(|&(a, a_blend, a_distance), &(b, b_blend, b_distance)| {
        a_blend
            .cmp(&b_blend)
            .then_with(|| {
                if a_blend {
                    b_distance.total_cmp(&a_distance)
                } else {
                    a_distance.total_cmp(&b_distance)
                }
            })
            .then(a.cmp(&b))
    });
    append_batches(
        visible.into_iter().map(|(index, blend, _)| {
            let draw = &scene.draws[index];
            let key = (!blend && draw.mesh.0.attributes().skin.is_none()).then_some(BatchKey {
                mesh: &draw.mesh,
                material: draw.material,
                reflected: draw.reflected,
            });
            (index, key)
        }),
        draw_indices,
    )
}

fn append_batches<K: Eq + std::hash::Hash>(
    visible: impl ExactSizeIterator<Item = (usize, Option<K>)>,
    draw_indices: &mut Vec<u32>,
) -> Result<Vec<DrawBatch>, WgpuRenderError> {
    const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D draw instances");
    let start = u32::try_from(draw_indices.len()).map_err(|_| CAPACITY)?;
    let count = u32::try_from(visible.len()).map_err(|_| CAPACITY)?;
    let end = start.checked_add(count).ok_or(CAPACITY)?;
    let mut groups = HashMap::new();
    let mut batches = Vec::<DrawBatch>::new();
    let mut members = Vec::with_capacity(count as usize);
    for (draw, key) in visible {
        let next = batches.len();
        let index = key.map_or(next, |key| *groups.entry(key).or_insert(next));
        if index == next {
            batches.push(DrawBatch {
                draw,
                instances: 0..0,
            });
        }
        batches[index].instances.end += 1;
        members.push((index, u32::try_from(draw).map_err(|_| CAPACITY)?));
    }

    let mut cursor = start;
    for batch in &mut batches {
        let count = batch.instances.end;
        batch.instances = cursor..cursor;
        cursor += count;
    }
    draw_indices.resize(end as usize, 0);
    for (index, draw) in members {
        let cursor = &mut batches[index].instances.end;
        draw_indices[*cursor as usize] = draw;
        *cursor += 1;
    }
    Ok(batches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_groups_batch_across_gaps_and_other_draws_keep_their_order() {
        let mut indices = vec![42];
        let batches = append_batches(
            [
                (7, Some("mesh-a")),
                (9, Some("mesh-b")),
                (3, Some("mesh-a")),
                (6, None),
                (4, None),
            ]
            .into_iter(),
            &mut indices,
        )
        .unwrap();
        assert_eq!(indices, [42, 7, 3, 9, 6, 4]);
        let commands: Vec<_> = batches
            .iter()
            .map(|batch| (batch.draw, batch.instances.clone()))
            .collect();
        assert_eq!(commands, [(7, 1..3), (9, 3..4), (6, 4..5), (4, 5..6)]);
    }
}
