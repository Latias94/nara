use std::{cell::OnceCell, collections::HashMap, ops::Range, sync::Arc};

use nara_render_core::{RenderFramePacket, RenderViewId, gpu::WgpuRenderError};
use nara_scene::spatial::Frustum;

use crate::CameraShading3d;

use super::{
    material::Alpha,
    scene::{Camera, Scene},
    shadows::Cascades,
};

#[derive(Default)]
pub(super) struct ViewDraws {
    views: HashMap<RenderViewId, usize>,
    batches: Vec<ViewBatches>,
    scratch: BatchScratch,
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
        if let Some(error) = scene.instances.capacity_error {
            return Err(error);
        }
        for (index, view) in frame.views().iter().enumerate() {
            let Some(camera) = view.mapping_3d().and_then(Camera::new) else {
                continue;
            };
            let Some(frustum) = Frustum::from_clip_matrix(camera.mapping.world_to_clip_matrix())
            else {
                continue;
            };
            let slot = self.views.len();
            let shading = scene
                .views
                .get(&view.id)
                .map_or(CameraShading3d::Lit, |view| view.shading);
            if self.batches.len() == slot {
                self.batches
                    .try_reserve(1)
                    .map_err(|_| "3D view draw lists")?;
                self.batches.push(ViewBatches {
                    camera,
                    shading,
                    batches: Vec::new(),
                    outlines: Vec::new(),
                    transparent: 0,
                    cascades: OnceCell::new(),
                });
            }
            let batches = &mut self.batches[slot];
            batches.camera = camera;
            batches.shading = shading;
            batches.cascades.take();
            self.scratch.append_view(
                scene,
                camera,
                frustum,
                &mut self.instances,
                &mut batches.batches,
            )?;
            batches.outlines.clear();
            if scene.has_outlines && index >= scene.first_outline_view {
                outline_batches(
                    scene,
                    &batches.batches,
                    &self.instances,
                    &mut batches.outlines,
                )?;
            }
            batches.transparent = batches.batches.partition_point(|batch| {
                scene
                    .instances
                    .materials
                    .get(scene.instances.draws[batch.draw].material)
                    .alpha
                    != Alpha::Blend
            });
            self.views
                .try_reserve(1)
                .map_err(|_| "3D view draw lists")?;
            self.views.insert(view.id, slot);
        }
        Ok(())
    }

    pub(super) fn view(&self, id: RenderViewId) -> Result<&ViewBatches, WgpuRenderError> {
        if let Some(error) = self.capacity_error {
            return Err(WgpuRenderError::Capacity(error));
        }
        self.views
            .get(&id)
            .map(|&slot| &self.batches[slot])
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D pass requires a valid 3D projection and frustum",
            ))
    }

    pub(super) fn needs_lighting(&self) -> bool {
        self.views
            .values()
            .any(|&slot| self.batches[slot].needs_lighting())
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

fn outline_batches(
    scene: &Scene,
    batches: &[DrawBatch],
    instances: &[u32],
    outlines: &mut Vec<DrawBatch>,
) -> Result<(), &'static str> {
    for batch in batches {
        let mut start = batch.instances.start;
        let indices = &instances[start as usize..batch.instances.end as usize];
        let outlined = |index: u32| scene.outline(index as usize);
        for run in indices.chunk_by(|&first, &second| outlined(first) == outlined(second)) {
            let end = start + run.len() as u32;
            if outlined(run[0]).is_some() {
                outlines.try_reserve(1).map_err(|_| "3D outline batches")?;
                outlines.push(DrawBatch {
                    draw: run[0] as usize,
                    instances: start..end,
                });
            }
            start = end;
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq, Hash)]
struct BatchKey {
    mesh: usize,
    material: usize,
    reflected: bool,
}

#[derive(Default)]
struct BatchScratch {
    visible: Vec<(usize, bool, f32)>,
    groups: HashMap<BatchKey, usize>,
    members: Vec<(usize, u32)>,
}

impl BatchScratch {
    fn append_view(
        &mut self,
        scene: &Scene,
        camera: Camera,
        frustum: Frustum,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(), &'static str> {
        self.visible.clear();
        for (index, draw) in scene.instances.draws.iter().enumerate() {
            if draw
                .bounds
                .is_some_and(|bounds| !frustum.intersects_aabb(bounds))
            {
                continue;
            }
            self.visible
                .try_reserve(1)
                .map_err(|_| "3D visible draws")?;
            let blend = scene.instances.materials.get(draw.material).alpha == Alpha::Blend;
            self.visible
                .push((index, blend, camera.distance(draw.center)));
        }
        self.visible.sort_unstable_by(
            |&(first, first_blend, first_distance), &(second, second_blend, second_distance)| {
                first_blend
                    .cmp(&second_blend)
                    .then_with(|| {
                        if first_blend {
                            second_distance.total_cmp(&first_distance)
                        } else {
                            first_distance.total_cmp(&second_distance)
                        }
                    })
                    .then_with(|| {
                        scene.instances.draws[first]
                            .order
                            .cmp(&scene.instances.draws[second].order)
                    })
            },
        );
        append_batches(
            self.visible.iter().map(|&(index, blend, _)| {
                let draw = &scene.instances.draws[index];
                let key = (!blend && draw.mesh.0.attributes().skin.is_none()).then_some(BatchKey {
                    mesh: Arc::as_ptr(&draw.mesh.0) as usize,
                    material: draw.material,
                    reflected: draw.reflected,
                });
                (index, key)
            }),
            draw_indices,
            batches,
            &mut self.groups,
            &mut self.members,
        )
    }
}

fn append_batches(
    visible: impl ExactSizeIterator<Item = (usize, Option<BatchKey>)>,
    draw_indices: &mut Vec<u32>,
    batches: &mut Vec<DrawBatch>,
    groups: &mut HashMap<BatchKey, usize>,
    members: &mut Vec<(usize, u32)>,
) -> Result<(), &'static str> {
    const CAPACITY: &str = "3D draw instances";
    let start = u32::try_from(draw_indices.len()).map_err(|_| CAPACITY)?;
    let count = u32::try_from(visible.len()).map_err(|_| CAPACITY)?;
    let end = start.checked_add(count).ok_or(CAPACITY)?;
    groups.clear();
    batches.clear();
    members.clear();
    members.try_reserve(count as usize).map_err(|_| CAPACITY)?;
    draw_indices
        .try_reserve(count as usize)
        .map_err(|_| CAPACITY)?;
    for (draw, key) in visible {
        let next = batches.len();
        let index = if let Some(key) = key {
            groups.try_reserve(1).map_err(|_| CAPACITY)?;
            *groups.entry(key).or_insert(next)
        } else {
            next
        };
        if index == next {
            batches.try_reserve(1).map_err(|_| CAPACITY)?;
            batches.push(DrawBatch {
                draw,
                instances: 0..0,
            });
        }
        batches[index].instances.end += 1;
        members.push((index, u32::try_from(draw).map_err(|_| CAPACITY)?));
    }

    let mut cursor = start;
    for batch in batches.iter_mut() {
        let count = batch.instances.end;
        batch.instances = cursor..cursor;
        cursor += count;
    }
    draw_indices.resize(end as usize, 0);
    for &(index, draw) in members.iter() {
        let cursor = &mut batches[index].instances.end;
        draw_indices[*cursor as usize] = draw;
        *cursor += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_groups_batch_across_gaps_and_other_draws_keep_their_order() {
        let mut indices = vec![42];
        let mut batches = Vec::new();
        let mut scratch = BatchScratch::default();
        let key = |mesh| {
            Some(BatchKey {
                mesh,
                material: 0,
                reflected: false,
            })
        };
        let mut allocation = None;
        for _ in 0..3 {
            indices.truncate(1);
            append_batches(
                [(7, key(1)), (9, key(2)), (3, key(1)), (6, None), (4, None)].into_iter(),
                &mut indices,
                &mut batches,
                &mut scratch.groups,
                &mut scratch.members,
            )
            .unwrap();
            let pointers = (batches.as_ptr(), scratch.members.as_ptr(), indices.as_ptr());
            assert_eq!(*allocation.get_or_insert(pointers), pointers);
            assert_eq!(indices, [42, 7, 3, 9, 6, 4]);
            let commands: Vec<_> = batches
                .iter()
                .map(|batch| (batch.draw, batch.instances.clone()))
                .collect();
            assert_eq!(commands, [(7, 1..3), (9, 3..4), (6, 4..5), (4, 5..6)]);
        }
    }
}
