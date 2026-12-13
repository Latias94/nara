use std::{collections::HashMap, sync::Arc};

use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_render_data::MultiMesh3d;

use super::{
    CachedQuery, Deformation, DrawRequest, DrawSource, Entity, EntityRef, GlobalTransform3d,
    InheritedVisibility, InstanceKey, InstanceTable, MeshKey, MultiMesh3dInstance, RenderLayers,
    Variant, World, has_deformation,
};

#[derive(Clone, Copy)]
pub(in crate::gpu) struct MultiDraw {
    pub(super) ordinal: usize,
    pub(super) local_bounds: Option<Aabb3d>,
    pub(super) receive_shadows: bool,
    pub(in crate::gpu) history: (usize, usize, u64),
}

#[derive(Clone, Copy)]
pub(super) struct MultiSource<'a> {
    pub(super) draw: MultiDraw,
    pub(super) record: &'a MultiMesh3dInstance,
    pub(super) deformation: Option<&'a Deformation>,
    pub(super) translation_low: Vec3,
}

type Query = (
    EntityRef<'static>,
    &'static MultiMesh3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct MultiExtractor {
    query: CachedQuery<Query>,
    revisions: HashMap<Entity, (Affine3A, u64)>,
}

impl MultiExtractor {
    pub(super) fn extract(
        &mut self,
        world: &World,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        self.revisions
            .retain(|entity, _| world.get::<MultiMesh3d>(*entity).is_some());
        for (entity, multi, transform, visibility) in self.query.iter(world) {
            let records = multi.visible_instances();
            if !visibility.get() || records.is_empty() {
                continue;
            }
            let Some(mesh) = table.mesh_snapshots.resolve(world, &multi.mesh) else {
                continue;
            };
            let material = multi
                .material
                .as_ref()
                .and_then(|slot| table.material_snapshots.resolve(world, slot));
            let layers = entity
                .get::<RenderLayers>()
                .copied()
                .unwrap_or(RenderLayers(multi.layers));
            let world_from_host = transform.affine();
            // Each record places the same completed host-local pose.
            let deformation = if has_deformation(&mesh) {
                Some(table.prepare_deformation(
                    world,
                    entity,
                    &MeshKey(Arc::clone(&mesh)),
                    world_from_host,
                )?)
            } else {
                None
            };
            let dirty = self
                .revisions
                .insert(entity.id(), (world_from_host, multi.instances.revision()))
                .filter(|&(previous, _)| previous == world_from_host)
                .map_or(0..records.len(), |(_, revision)| {
                    multi.instances.dirty_range_since(revision)
                });
            let history = (
                multi.instances.as_slice().len(),
                records.len(),
                multi.motion_revision(),
            );
            let host = Mat4::from(world_from_host).as_dmat4();
            let host_origin = host.w_axis.truncate();
            for (ordinal, record) in records.iter().enumerate() {
                let key = InstanceKey(entity.id(), Variant::Authored, Some(ordinal));
                let cached = table.slots.get(&key).filter(|_| !dirty.contains(&ordinal));
                let (transform, translation_low) = cached.map_or_else(
                    || {
                        let offset =
                            host.transform_vector3(record.transform.translation.as_dvec3());
                        // Keep the rounding residual until projection subtracts its origin.
                        let high = (host_origin + offset).as_vec3();
                        let low = ((host_origin - high.as_dvec3()) + offset).as_vec3();
                        (
                            Affine3A {
                                matrix3: world_from_host.matrix3 * record.transform.matrix3,
                                translation: high.into(),
                            },
                            low,
                        )
                    },
                    |&slot| {
                        (
                            table.draws[slot].transform,
                            table.data[slot].translation_low(),
                        )
                    },
                );
                table.extract_draw(
                    world,
                    DrawSource {
                        entity,
                        mesh: &mesh,
                        transform,
                        layers,
                        request: DrawRequest {
                            shadow: multi.cast_shadows,
                            ..DrawRequest::AUTHORED
                        },
                        lod_group: false,
                        override_material: material.as_ref(),
                        multi: Some(MultiSource {
                            draw: MultiDraw {
                                ordinal,
                                local_bounds: record.bounds,
                                receive_shadows: multi.receive_shadows,
                                history,
                            },
                            record,
                            deformation: deformation.as_ref(),
                            translation_low,
                        }),
                    },
                )?;
            }
        }
        Ok(())
    }
}
