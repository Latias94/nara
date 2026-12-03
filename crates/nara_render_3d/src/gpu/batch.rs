use std::{cell::OnceCell, collections::HashMap, ops::Range};

use nara_render_core::{RenderFramePacket, RenderViewId, gpu::WgpuRenderError};
use nara_scene::spatial::Frustum;

use crate::CameraShading3d;

use super::{
    material::Alpha,
    mesh::MeshKey,
    scene::{Camera, Scene},
    shadows::Cascades,
};

#[derive(Default)]
pub(super) struct ViewDraws {
    views: HashMap<RenderViewId, ViewBatches>,
    pub(super) instances: Vec<u32>,
    capacity_error: Option<&'static str>,
}

impl ViewDraws {
    pub(super) fn prepare(&mut self, scene: &Scene, frame: &RenderFramePacket) {
        self.views.clear();
        self.instances.clear();
        self.capacity_error = self.capture(scene, frame).err();
    }

    fn capture(&mut self, scene: &Scene, frame: &RenderFramePacket) -> Result<(), &'static str> {
        for (index, view) in frame.views().iter().enumerate() {
            let Some(camera) = view.mapping_3d().and_then(Camera::new) else {
                continue;
            };
            let Some(frustum) = Frustum::from_clip_matrix(camera.mapping.world_to_clip_matrix())
            else {
                continue;
            };
            let batches = append_view_batches(scene, camera, frustum, &mut self.instances)?;
            let outlines = if scene.has_outlines && index >= scene.first_outline_view {
                outline_batches(scene, &batches, &self.instances)
            } else {
                Vec::new()
            };
            let transparent = batches.partition_point(|batch| {
                scene.materials[scene.draws[batch.draw].material].alpha != Alpha::Blend
            });
            self.views
                .try_reserve(1)
                .map_err(|_| "3D view draw lists")?;
            self.views.insert(
                view.id,
                ViewBatches {
                    camera,
                    shading: scene
                        .views
                        .get(&view.id)
                        .map_or(CameraShading3d::Lit, |view| view.shading),
                    batches,
                    outlines,
                    transparent,
                    cascades: OnceCell::new(),
                },
            );
        }
        Ok(())
    }

    pub(super) fn view(&self, id: RenderViewId) -> Result<&ViewBatches, WgpuRenderError> {
        if let Some(error) = self.capacity_error {
            return Err(WgpuRenderError::Capacity(error));
        }
        self.views.get(&id).ok_or(WgpuRenderError::InvalidTarget(
            "3D pass requires a valid 3D projection and frustum",
        ))
    }

    pub(super) fn needs_lighting(&self) -> bool {
        self.views.values().any(ViewBatches::needs_lighting)
    }
}

pub(super) struct ViewBatches {
    pub(super) camera: Camera,
    pub(super) shading: CameraShading3d,
    batches: Vec<DrawBatch>,
    pub(super) outlines: Vec<DrawBatch>,
    transparent: usize,
    cascades: OnceCell<Option<Cascades>>,
}

impl ViewBatches {
    pub(super) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub(super) fn needs_lighting(&self) -> bool {
        self.shading == CameraShading3d::Lit && !self.is_empty()
    }

    pub(super) fn has_decal_receivers(&self, after_opaque: bool) -> bool {
        self.shading == CameraShading3d::Lit && (!self.opaque().is_empty() || after_opaque)
    }

    pub(super) fn opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.transparent]
    }

    pub(super) fn transparent(&self) -> &[DrawBatch] {
        &self.batches[self.transparent..]
    }

    pub(super) fn cascades(&self, scene: &Scene, resolution: u32) -> Option<&Cascades> {
        if !self.needs_lighting() {
            return None;
        }
        self.cascades
            .get_or_init(|| Cascades::new(scene, self.camera, resolution))
            .as_ref()
    }
}

pub(super) struct DrawBatch {
    pub(super) draw: usize,
    pub(super) instances: Range<u32>,
}

fn outline_batches(scene: &Scene, batches: &[DrawBatch], instances: &[u32]) -> Vec<DrawBatch> {
    let mut outlines = Vec::new();
    for batch in batches {
        let mut start = batch.instances.start;
        let indices = &instances[start as usize..batch.instances.end as usize];
        let outlined = |index: u32| scene.draws[index as usize].outline;
        for run in indices.chunk_by(|&a, &b| outlined(a) == outlined(b)) {
            let end = start + run.len() as u32;
            if outlined(run[0]).is_some() {
                outlines.push(DrawBatch {
                    draw: run[0] as usize,
                    instances: start..end,
                });
            }
            start = end;
        }
    }
    outlines
}

#[derive(PartialEq, Eq, Hash)]
struct BatchKey<'a> {
    mesh: &'a MeshKey,
    material: usize,
    reflected: bool,
}

fn append_view_batches(
    scene: &Scene,
    camera: Camera,
    frustum: Frustum,
    draw_indices: &mut Vec<u32>,
) -> Result<Vec<DrawBatch>, &'static str> {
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
) -> Result<Vec<DrawBatch>, &'static str> {
    const CAPACITY: &str = "3D draw instances";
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
