use std::{collections::HashMap, sync::Arc};

use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_render_data::{MultiMesh3d, MultiMeshLod3d};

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
    lods: HashMap<Entity, [Option<ResolvedLod>; 2]>,
}

pub(in crate::gpu) struct ResolvedLod {
    pub(in crate::gpu) mesh: MeshKey,
    pub(in crate::gpu) transition: [f32; 2],
}

impl InstanceTable {
    pub(in crate::gpu) fn multi_lods(&self, entity: Entity) -> impl Iterator<Item = &ResolvedLod> {
        self.multi.lods.get(&entity).into_iter().flatten().flatten()
    }
}

impl MultiExtractor {
    pub(super) fn extract(
        &mut self,
        world: &World,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        self.lods.clear();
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
            let mut bounds = mesh.bounds();
            let mut has_lods = false;
            if !has_deformation(&mesh) && MultiMeshLod3d::valid_levels(&multi.lods) {
                let mut levels = [None, None];
                for (slot, level) in levels.iter_mut().zip(&multi.lods) {
                    let Some(lod) =
                        table
                            .mesh_snapshots
                            .resolve(world, &level.mesh)
                            .filter(|lod| {
                                !has_deformation(lod)
                                    && !lod.indices().is_empty()
                                    && lod.topology() == mesh.topology()
                                    && lod.aux().is_some() == mesh.aux().is_some()
                            })
                    else {
                        break;
                    };
                    bounds = union_bounds(bounds, lod.bounds());
                    *slot = Some(ResolvedLod {
                        mesh: MeshKey(lod),
                        transition: [
                            level.min_distance,
                            level.max_screen_fraction.unwrap_or(f32::INFINITY),
                        ],
                    });
                }
                if levels[0].is_some() {
                    self.lods.insert(entity.id(), levels);
                    has_lods = true;
                }
            }
            let padding = multi.displacement_margin;
            let padding = if padding.is_finite() {
                padding.max(0.0)
            } else {
                0.0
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
                                local_bounds: if let Some(pose) = &deformation {
                                    pose.bounds.and_then(|deformed| {
                                        let combined = union_bounds(bounds, deformed);
                                        let combined = record.bounds.map_or(combined, |custom| {
                                            union_bounds(combined, custom)
                                        });
                                        super::pad_vertex_bounds(combined, padding)
                                    })
                                } else if padding > 0.0 || has_lods {
                                    let bounds = record
                                        .bounds
                                        .map_or(bounds, |custom| union_bounds(bounds, custom));
                                    super::pad_vertex_bounds(bounds, padding)
                                } else {
                                    record.bounds
                                },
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

fn union_bounds(a: Aabb3d, b: Aabb3d) -> Aabb3d {
    Aabb3d::new(a.min().min(b.min()), a.max().max(b.max())).expect("finite AABB union")
}
