use std::{collections::HashMap, sync::Arc};

use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_render_data::{MultiMesh3d, MultiMeshLod3d};

use super::{
    CachedQuery, Deformation, DrawRequest, DrawSource, Entity, EntityRef, GlobalTransform3d,
    InheritedVisibility, InstanceTable, MeshKey, MultiMesh3dInstance, RenderLayers, World,
    has_deformation,
};

#[derive(Clone, Copy)]
pub(in crate::gpu) struct MultiDraw {
    pub(in crate::gpu) lod_count: u32,
    pub(in crate::gpu) proxy_arguments: u32,
    pub(in crate::gpu) lod_arguments: usize,
    pub(super) ordinal: usize,
    pub(super) local_bounds: Option<Aabb3d>,
    pub(in crate::gpu) history: (usize, usize, u64),
}

#[derive(Clone, Copy)]
pub(super) struct MultiSource<'a> {
    pub(super) host: &'a super::Host,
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
    hosts: HashMap<Entity, CachedHost>,
}

struct CachedHost {
    fingerprint: Fingerprint,
    revision: u64,
    // The order slice is the stable ordinal -> dense slot mapping. Compaction repairs
    // it in place. A shifted prefix or a rejected transform forces a full rebuild.
    start: Option<usize>,
    count: usize,
    caster_buckets: Vec<Aabb3d>,
    proxy_padding: f32,
    seen: bool,
}

#[derive(PartialEq)]
struct Fingerprint {
    host: super::Host,
    mesh: MeshKey,
    levels: [Option<ResolvedLod>; 2],
    proxy: Option<MeshKey>,
    transform: Affine3A,
    layers: RenderLayers,
    padding: f32,
    history: (usize, usize, u64),
    origin: Option<nara_scene::spatial::WorldOriginOffset3d>,
}

#[derive(PartialEq)]
pub(in crate::gpu) struct ResolvedLod {
    pub(in crate::gpu) mesh: MeshKey,
    pub(in crate::gpu) transition: [f32; 2],
}

impl InstanceTable {
    /// Ordinary draws are singletons. Each multi host occupies one continuous
    /// range of extraction order, even when its dense slots are scattered.
    pub(in crate::gpu) fn host_spans(&self) -> impl Iterator<Item = (&super::Draw, &[usize])> {
        let mut remaining = self.order.as_slice();
        std::iter::from_fn(move || {
            let draw = &self.draws[*remaining.first()?];
            let len = draw
                .multi
                .map_or(1, |_| self.multi.hosts[&draw.entity].count);
            let (span, tail) = remaining.split_at(len);
            remaining = tail;
            Some((draw, span))
        })
    }

    pub(in crate::gpu) fn proxy_padding(&self, entity: Entity) -> f32 {
        self.multi.hosts[&entity].proxy_padding
    }

    pub(in crate::gpu) fn shadow_proxy(&self, entity: Entity) -> Option<&MeshKey> {
        self.multi.hosts.get(&entity)?.fingerprint.proxy.as_ref()
    }

    pub(in crate::gpu) fn multi_lods(&self, entity: Entity) -> impl Iterator<Item = &ResolvedLod> {
        self.multi
            .hosts
            .get(&entity)
            .into_iter()
            .flat_map(|cached| &cached.fingerprint.levels)
            .flatten()
    }

    pub(in crate::gpu) fn multi_caster_buckets(&self, entity: Entity) -> Option<&[Aabb3d]> {
        self.multi
            .hosts
            .get(&entity)
            .map(|cached| cached.caster_buckets.as_slice())
    }
}

impl MultiExtractor {
    pub(super) fn extract(
        &mut self,
        world: &World,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        for host in self.hosts.values_mut() {
            host.seen = false;
        }
        let origin = world.get_resource().copied();
        for (entity, multi, transform, visibility) in self.query.iter(world) {
            let records = multi.visible_instances();
            if !visibility.get() || records.is_empty() {
                continue;
            }
            let Some(mesh) = table.mesh_snapshots.resolve(world, &multi.mesh) else {
                continue;
            };
            let mut bounds = mesh.bounds();
            let mut levels = [None, None];
            if !has_deformation(&mesh) && MultiMeshLod3d::valid_levels(&multi.lods) {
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
            }
            let lod_arguments = levels
                .iter()
                .flatten()
                .map(|lod| nara_render_core::gpu::mesh_asset::index_ranges(&lod.mesh.0).count())
                .sum();
            let lod_count = levels.iter().flatten().count() as u32;
            let proxy = multi
                .shadow_proxy
                .as_ref()
                .and_then(|slot| table.mesh_snapshots.resolve(world, slot))
                .filter(|p| MultiMesh3d::valid_shadow_proxy(Some(&mesh), p))
                .map(MeshKey);
            let proxy_arguments = proxy.as_ref().map_or(0, |key| {
                nara_render_core::gpu::mesh_asset::index_ranges(&key.0).count() as u32
            });
            let has_lods = levels[0].is_some();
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
            let history = (
                multi.instances.as_slice().len(),
                records.len(),
                multi.motion_revision(),
            );
            let (resolved, material) = table.resolve_host(
                world,
                entity,
                material.as_ref(),
                multi.cast_shadows,
                multi.receive_shadows,
            );
            let fingerprint = Fingerprint {
                host: resolved,
                mesh: MeshKey(mesh.clone()),
                levels,
                proxy,
                transform: world_from_host,
                layers,
                padding,
                history,
                origin,
            };
            let start = table.live;
            let dirty_spans = self
                .hosts
                .get(&entity.id())
                .filter(|cached| {
                    deformation.is_none()
                        && cached.start == Some(start)
                        && cached.fingerprint == fingerprint
                })
                .map_or_else(
                    || std::iter::once(0..records.len()).collect(),
                    |cached| multi.instances.dirty_spans_since(cached.revision),
                );
            let any_dirty = dirty_spans
                .iter()
                .any(|span| span.start < records.len() && span.start < span.end);
            table.caster_changed |= !fingerprint.host.no_shadow_caster && any_dirty;
            let host = Mat4::from(world_from_host).as_dmat4();
            let host_origin = host.w_axis.truncate();
            let mut cursor = 0usize;
            for span in dirty_spans {
                let span_start = span.start.clamp(cursor, records.len());
                let span_end = span.end.clamp(span_start, records.len());
                if span_start == span_end {
                    continue;
                }
                table.live += span_start - cursor;
                let mut ordinal = span_start;
                while ordinal < records.len() {
                    if ordinal >= span_end && table.live == start + ordinal {
                        break;
                    }
                    let record = &records[ordinal];
                    let offset = host.transform_vector3(record.transform.translation.as_dvec3());
                    // Keep the rounding residual until projection subtracts its origin.
                    let high = (host_origin + offset).as_vec3();
                    let translation_low = ((host_origin - high.as_dvec3()) + offset).as_vec3();
                    let transform = Affine3A {
                        matrix3: world_from_host.matrix3 * record.transform.matrix3,
                        translation: high.into(),
                    };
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
                                host: &fingerprint.host,
                                draw: MultiDraw {
                                    ordinal,
                                    lod_arguments,
                                    lod_count,
                                    proxy_arguments,
                                    local_bounds: if let Some(pose) = &deformation {
                                        pose.bounds.and_then(|deformed| {
                                            let combined = union_bounds(bounds, deformed);
                                            let combined =
                                                record.bounds.map_or(combined, |custom| {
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
                                    history,
                                },
                                record,
                                deformation: deformation.as_ref(),
                                translation_low,
                            }),
                        },
                    )?;
                    ordinal += 1;
                }
                cursor = ordinal;
                if cursor >= records.len() {
                    break;
                }
            }
            if cursor < records.len() && table.live == start + cursor {
                table.live = start + records.len();
            }
            let (caster_buckets, proxy_padding) = self
                .hosts
                .remove(&entity.id())
                .filter(|cached| {
                    !any_dirty
                        && deformation.is_none()
                        && cached.start == Some(start)
                        && cached.fingerprint == fingerprint
                })
                .map(|cached| (cached.caster_buckets, cached.proxy_padding))
                .unwrap_or_else(|| {
                    let range = start..table.live;
                    let margin = fingerprint.proxy.as_ref().map_or(0.0, |proxy| {
                        proxy_expansion(
                            table,
                            &table.order[range.clone()],
                            proxy.0.bounds(),
                            padding,
                        )
                    });
                    (build_caster_buckets(table, range), margin)
                });
            self.hosts.insert(
                entity.id(),
                CachedHost {
                    fingerprint,
                    revision: multi.instances.revision(),
                    start: (table.live == start + records.len()).then_some(start),
                    count: table.live - start,
                    caster_buckets,
                    proxy_padding,
                    seen: true,
                },
            );
        }
        self.hosts.retain(|_, host| host.seen);
        Ok(())
    }
}

// One conservative world-space expansion fits in the shadow group's spare word.
// Compute it only on host edits. Main-view LOD and near shadows retain their bounds.
fn proxy_expansion(table: &InstanceTable, slots: &[usize], proxy: Aabb3d, padding: f32) -> f32 {
    let Some(local) = super::pad_vertex_bounds(proxy, padding) else {
        return f32::INFINITY;
    };
    let mut expansion = 0.0f32;
    for &slot in slots {
        let draw = &table.draws[slot];
        let Some(base) = draw.bounds else { continue };
        let low = table.data[slot].translation_low();
        let Some(world) = local
            .transformed(draw.transform)
            .and_then(|b| b.transformed(Affine3A::from_translation(low)))
            .and_then(|b| super::pad_vertex_bounds(b, draw.route.padding))
        else {
            return f32::INFINITY;
        };
        expansion = expansion
            .max((base.min() - world.min()).max_element())
            .max((world.max() - base.max()).max_element());
    }
    if expansion > 0.0 {
        expansion.next_up()
    } else {
        0.0
    }
}

fn union_bounds(a: Aabb3d, b: Aabb3d) -> Aabb3d {
    Aabb3d::new(a.min().min(b.min()), a.max().max(b.max())).expect("finite AABB union")
}

fn build_caster_buckets(table: &InstanceTable, order_range: std::ops::Range<usize>) -> Vec<Aabb3d> {
    const GRID: usize = 8;
    let count = order_range.len();
    if count <= GRID * GRID {
        return table.order[order_range]
            .iter()
            .filter_map(|&slot| table.draws[slot].bounds)
            .collect();
    }
    let mut overall: Option<Aabb3d> = None;
    for &slot in &table.order[order_range.clone()] {
        if let Some(b) = table.draws[slot].bounds {
            overall = Some(overall.map_or(b, |acc| union_bounds(acc, b)));
        }
    }
    let Some(overall) = overall else {
        return Vec::new();
    };
    let span_x = (overall.max().x - overall.min().x).max(1e-3);
    let span_z = (overall.max().z - overall.min().z).max(1e-3);
    let mut cells: [Option<Aabb3d>; GRID * GRID] = [None; GRID * GRID];
    for &slot in &table.order[order_range] {
        let Some(b) = table.draws[slot].bounds else {
            continue;
        };
        let c = b.center();
        let gx = (((c.x - overall.min().x) / span_x) * GRID as f32).clamp(0.0, (GRID - 1) as f32)
            as usize;
        let gz = (((c.z - overall.min().z) / span_z) * GRID as f32).clamp(0.0, (GRID - 1) as f32)
            as usize;
        let cell = &mut cells[gz * GRID + gx];
        *cell = Some(cell.map_or(b, |acc| union_bounds(acc, b)));
    }
    cells.into_iter().flatten().collect()
}
