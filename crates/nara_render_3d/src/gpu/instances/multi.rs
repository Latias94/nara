use std::{collections::HashMap, sync::Arc};

use crate::gpu::gpu_driven::{InstanceBounds, instance_bounds};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_render_data_3d::{MultiMesh3d, MultiMeshLod3d, SkinnedMultiMesh3d};

use super::{
    CachedQuery, Deformation, DrawRequest, DrawSource, Entity, EntityRef, GlobalTransform,
    InheritedVisibility, InstanceTable, MeshKey, MultiMesh3dInstance, RenderLayers, World,
    caster_geometry as is_caster_geometry, coverage_alpha, has_deformation,
    skinned_multi::{PreparedSkinnedMulti, SkinnedMultiFingerprint, merge_sorted_spans},
};

#[derive(Clone, Copy)]
pub(in crate::gpu) struct MultiDraw {
    pub(in crate::gpu) lod_count: u32,
    pub(in crate::gpu) lod_arguments: usize,
    pub(super) ordinal: usize,
    pub(super) local_bounds: Option<Aabb3d>,
    pub(in crate::gpu) history: (usize, usize, u64),
    pub(in crate::gpu) skinned: bool,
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
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

#[derive(Default)]
pub(super) struct MultiExtractor {
    query: CachedQuery<Query>,
    pub(super) hosts: HashMap<Entity, CachedHost>,
    pub(super) work: SpatialWork,
}

pub(super) struct CachedHost {
    fingerprint: Fingerprint,
    revision: u64,
    geometry_revision: u64,
    palette_revision: u64,
    sparse_commits: u64,
    full_fallbacks: u64,
    lod_layout_generation: u64,
    // The order slice is the stable ordinal -> dense slot mapping. Compaction repairs
    // it in place. A shifted prefix or a rejected transform forces a full rebuild.
    start: Option<usize>,
    count: usize,
    pub(super) dense: Option<Vec<InstanceBounds>>,
    proxy_arguments: u32,
    spatial: CasterSummary,
    seen: bool,
}

#[derive(PartialEq)]
struct Fingerprint {
    host: super::Host,
    mesh: MeshKey,
    levels: [Option<ResolvedLod>; 2],
    proxy: Option<MeshKey>,
    transform: Affine3A,
    deformation: Option<Deformation>,
    skinned_multi: SkinnedMultiFingerprint,
    layers: RenderLayers,
    padding: f32,
    lod_hysteresis_bits: u32,
    lod_transition_width_bits: u32,
    history: (usize, usize, u64),
    origin: Option<nara_scene::spatial::WorldOriginOffset3d>,
}

#[derive(PartialEq)]
pub(in crate::gpu) struct ResolvedLod {
    pub(in crate::gpu) mesh: MeshKey,
    pub(in crate::gpu) transition: [f32; 2],
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct ShadowProxy<'a> {
    pub(in crate::gpu) mesh: &'a MeshKey,
    pub(in crate::gpu) arguments: u32,
    pub(in crate::gpu) padding: f32,
}

impl InstanceTable {
    pub(in crate::gpu) fn instance_revision(&self, entity: Entity) -> u64 {
        self.multi.hosts[&entity].revision
    }

    pub(super) fn host_len(&self, draw: &super::Draw) -> usize {
        draw.multi
            .map_or(1, |_| self.multi.hosts[&draw.entity].count)
    }

    pub(in crate::gpu) fn dense_bounds(&self, draw: &super::Draw) -> Option<&[InstanceBounds]> {
        if draw.dithered || draw.instance_ordinal() != Some(0) {
            return None;
        }
        self.multi.hosts[&draw.entity].dense.as_deref()
    }

    pub(in crate::gpu) fn dense_run(&self, first: u32, slots: &[u32]) -> Option<&[InstanceBounds]> {
        let bounds = self.dense_bounds(&self.draws[first as usize])?;
        slots
            .get(..bounds.len())?
            .iter()
            .copied()
            .eq((first..).take(bounds.len()))
            .then_some(bounds)
    }

    /// Ordinary draws are singletons. Each multi host occupies one continuous
    /// range of extraction order, even when its dense slots are scattered.
    pub(in crate::gpu) fn host_spans(&self) -> impl Iterator<Item = (&super::Draw, &[usize])> {
        let mut remaining = self.order.as_slice();
        std::iter::from_fn(move || {
            let draw = &self.draws[*remaining.first()?];
            let (span, tail) = remaining.split_at(self.host_len(draw));
            remaining = tail;
            Some((draw, span))
        })
    }

    #[cfg(test)]
    pub(in crate::gpu) fn proxy_padding(&self, entity: Entity) -> f32 {
        self.multi.hosts[&entity].spatial.proxy_padding
    }

    #[cfg(test)]
    pub(super) fn resolved_proxy(&self, entity: Entity) -> Option<&MeshKey> {
        self.multi.hosts.get(&entity)?.fingerprint.proxy.as_ref()
    }

    // A single overflow invalidates the host-wide expansion. Fitting, culling and
    // both draw paths must then use the ordinary shadow LOD for the entire host.
    pub(in crate::gpu) fn shadow_proxy(&self, entity: Entity) -> Option<ShadowProxy<'_>> {
        let host = self.multi.hosts.get(&entity)?;
        let padding = host.spatial.proxy_padding;
        let mesh = host.fingerprint.proxy.as_ref()?;
        padding.is_finite().then_some(ShadowProxy {
            mesh,
            arguments: host.proxy_arguments,
            padding,
        })
    }

    pub(in crate::gpu) fn multi_lods(&self, entity: Entity) -> impl Iterator<Item = &ResolvedLod> {
        self.multi
            .hosts
            .get(&entity)
            .into_iter()
            .flat_map(|cached| &cached.fingerprint.levels)
            .flatten()
    }

    pub(in crate::gpu) fn multi_lod_params(&self, entity: Entity) -> (f32, f32, u64) {
        self.multi
            .hosts
            .get(&entity)
            .map_or((0.0, 0.0, 0), |cached| {
                (
                    f32::from_bits(cached.fingerprint.lod_hysteresis_bits),
                    f32::from_bits(cached.fingerprint.lod_transition_width_bits),
                    cached.lod_layout_generation,
                )
            })
    }

    pub(in crate::gpu) fn multi_caster_buckets(&self, entity: Entity) -> Option<&[Aabb3d]> {
        self.multi
            .hosts
            .get(&entity)
            .map(|cached| cached.spatial.caster_buckets.as_slice())
    }
}

impl MultiExtractor {
    pub(super) fn extract(
        &mut self,
        world: &World,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        self.work = SpatialWork::default();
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
            let skinned_companion = entity.get::<SkinnedMultiMesh3d>().filter(|_| {
                mesh.attributes().skin.is_some() && mesh.default_morph_weights().is_empty()
            });
            let mut levels = [None, None];
            let allow_lods = (!has_deformation(&mesh) || skinned_companion.is_some())
                && MultiMeshLod3d::valid_levels(&multi.lods);
            if allow_lods {
                for (slot, level) in levels.iter_mut().zip(&multi.lods) {
                    let Some(lod) =
                        table
                            .mesh_snapshots
                            .resolve(world, &level.mesh)
                            .filter(|lod| {
                                (if skinned_companion.is_some() {
                                    lod.default_morph_weights().is_empty()
                                } else {
                                    !has_deformation(lod)
                                }) && !lod.indices().is_empty()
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
            let lod_hysteresis = if multi.lod_hysteresis.is_finite() {
                multi.lod_hysteresis.max(0.0)
            } else {
                0.0
            };
            let lod_transition_width = if multi.lod_transition_width.is_finite() {
                multi.lod_transition_width.max(0.0)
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
            let world_from_host = world
                .get_resource::<super::CameraPresentationPoses>()
                .map_or_else(
                    || transform.affine(),
                    |poses| poses.resolve(entity.id(), transform),
                );
            // Companion SkinnedMultiMesh3d supplies per-instance skinning palettes; otherwise
            // each record places the same completed host-local pose.
            let total_instances = multi.instances.as_slice().len();
            let prepared_skinned = if let Some(skinned) = skinned_companion {
                Some(PreparedSkinnedMulti::prepare(
                    table,
                    &mesh,
                    &levels,
                    skinned,
                    records.len(),
                    total_instances,
                    bounds,
                )?)
            } else {
                None
            };
            let deformation = if prepared_skinned.is_none() && has_deformation(&mesh) {
                Some(table.prepare_deformation(
                    world,
                    entity,
                    &MeshKey(Arc::clone(&mesh)),
                    world_from_host,
                )?)
            } else {
                None
            };
            let skinned_multi_fp = prepared_skinned.as_ref().map_or_else(
                SkinnedMultiFingerprint::default,
                PreparedSkinnedMulti::fingerprint,
            );
            let palette_revision = prepared_skinned
                .as_ref()
                .map_or(0, PreparedSkinnedMulti::palette_revision);
            let history = (
                multi.instances.as_slice().len(),
                records.len(),
                multi.motion_revision(),
            );
            let (resolved, material) = table.resolve_host(
                world,
                entity,
                material.as_ref(),
                (super::Variant::Authored, true),
                multi.cast_shadows,
                multi.receive_shadows,
            );
            let fingerprint = Fingerprint {
                host: resolved,
                mesh: MeshKey(mesh.clone()),
                levels,
                proxy,
                transform: world_from_host,
                // Palettes and weights are streamed per host. Only their draw offsets,
                // winding and conservative bounds affect the per-instance records.
                deformation: deformation.map(|mut pose| {
                    // MorphFrame::finish relocates the weight region when mesh membership changes.
                    if pose.morph[2] != 0 {
                        pose.morph[1] = table.morph.weight_index(pose.morph[1]) as u32;
                    }
                    pose
                }),
                skinned_multi: skinned_multi_fp,
                layers,
                padding,
                lod_hysteresis_bits: lod_hysteresis.to_bits(),
                lod_transition_width_bits: lod_transition_width.to_bits(),
                history,
                origin,
            };
            let start = table.live;
            let previous = self.hosts.remove(&entity.id());
            // An explicitly static host must invalidate cached depth when its palette
            // changes, even when the new pose has identical conservative bounds.
            table.static_caster_changed |= fingerprint.host.shadow_mobility
                == Some(crate::ShadowMobility3d::Static)
                && !fingerprint.host.no_shadow_caster
                && previous
                    .as_ref()
                    .is_some_and(|cached| cached.palette_revision != palette_revision);
            let shadow_content_unchanged = previous.as_ref().is_some_and(|cached| {
                cached.count == records.len()
                    && cached.fingerprint == fingerprint
                    && cached.geometry_revision == multi.instances.geometry_revision()
                    && cached.palette_revision == palette_revision
            });
            let dirty_stats = multi.instances.dirty_stats();
            // Decouple LOD hysteresis layout identity from full extraction cache compatibility:
            // changing host transform, material, world origin, draw-list prefix, or skinned
            // palette base/count must NOT reset LOD history. Only instance reordering, count/
            // replacement changes, or mesh/LOD-parameter edits bump `lod_layout_generation`.
            let prev_lod_gen = previous.as_ref().map(|cached| cached.lod_layout_generation);
            let lod_layout_compatible = previous.as_ref().is_some_and(|cached| {
                cached.start.is_some()
                    && cached.count == records.len()
                    && cached.fingerprint.mesh == fingerprint.mesh
                    && cached.fingerprint.levels == fingerprint.levels
                    && cached.fingerprint.lod_hysteresis_bits == fingerprint.lod_hysteresis_bits
                    && cached.fingerprint.lod_transition_width_bits
                        == fingerprint.lod_transition_width_bits
                    && cached.fingerprint.history == fingerprint.history
                    && dirty_stats.full_fallbacks == cached.full_fallbacks
                    && (multi.instances.revision() == cached.revision
                        || dirty_stats.sparse_commits > cached.sparse_commits)
            });
            // A shifted prefix forces repacking. Compare coverage by stable instance key
            // in that case, since the old order slice may already have been overwritten.
            let repack_coverage = shadow_content_unchanged
                && previous.as_ref().is_some_and(|cached| {
                    cached.start != Some(start) && cached.revision != multi.instances.revision()
                });
            let (mut compatible, recycled_dense) = match previous {
                Some(cached)
                    if cached.start == Some(start)
                        && cached.count == records.len()
                        && cached.fingerprint == fingerprint =>
                {
                    (Some(cached), None)
                }
                other => (None, other.and_then(|cached| cached.dense)),
            };
            let palette_dirty = compatible
                .as_ref()
                .zip(skinned_companion)
                .map(|(cached, skinned)| {
                    if cached.palette_revision != palette_revision {
                        skinned.palettes.dirty_spans_since(cached.palette_revision)
                    } else {
                        Vec::new()
                    }
                })
                .unwrap_or_default();
            let palette_changed = compatible
                .as_ref()
                .is_none_or(|cached| cached.palette_revision != palette_revision)
                && prepared_skinned.is_some();
            let dirty_spans = compatible.as_ref().map_or_else(
                || std::iter::once(0..records.len()).collect(),
                |cached| {
                    merge_sorted_spans(
                        multi.instances.dirty_spans_since(cached.revision),
                        palette_dirty.clone(),
                    )
                },
            );
            let geometry = compatible
                .as_ref()
                .map(|cached| {
                    merge_sorted_spans(
                        multi
                            .instances
                            .geometry_spans_since(cached.geometry_revision),
                        palette_dirty,
                    )
                })
                .unwrap_or_default();
            let had_geometry_edits = !geometry.is_empty();
            // Pack bounds once for rigid or skinned-crowd multi-meshes (motion.rs forbids skinned
            // batches from entering rigid dense_run). Sparse geometry/pose updates refresh slots.
            let mut dense = match &mut compatible {
                Some(host) => host.dense.take(),
                None if deformation.is_none() && records.len() > 1 => {
                    let mut rows = recycled_dense.unwrap_or_default();
                    rows.clear();
                    rows.try_reserve(records.len())
                        .map_err(|_| "3D culling bounds")?;
                    Some(rows)
                }
                None => None,
            };
            let is_static_host = table.is_static_multi_host(
                &fingerprint.host,
                &fingerprint.mesh,
                material.as_ref(),
                prepared_skinned.is_some(),
            );
            let mut geometry = geometry.as_slice();
            let coverage = compatible
                .as_ref()
                .filter(|_| !dirty_spans.is_empty())
                .map(|_| Coverage::for_slot(table, table.order[start]))
                .unwrap_or(Coverage::None);
            let mut dirty_chunks = Vec::new();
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
                    if repack_coverage
                        && is_static_host
                        && !table.static_caster_changed
                        && let Some(&slot) = table.slots.get(&super::InstanceKey(
                            entity.id(),
                            super::Variant::Authored,
                            Some(ordinal),
                        ))
                    {
                        table.static_caster_changed |= Coverage::for_slot(table, slot)
                            .changed(table.appearances[slot], record);
                    }
                    if compatible.is_some() {
                        while geometry.first().is_some_and(|span| span.end <= ordinal) {
                            geometry = &geometry[1..];
                        }
                        let slot = table.order[table.live];
                        let appearance = super::DrawAppearance::new(record.custom, record.color);
                        let coverage_changed = coverage.changed(table.appearances[slot], record);
                        table.caster_changed |= coverage_changed;
                        table.static_caster_changed |= coverage_changed && is_static_host;
                        if geometry.first().is_none_or(|span| ordinal < span.start) {
                            self.work.appearance_only_slots +=
                                usize::from(table.update_appearance(slot, appearance));
                            table.live += 1;
                            ordinal += 1;
                            continue;
                        }
                    }
                    self.work.geometry_slots += 1;
                    let offset = host.transform_vector3(record.transform.translation.as_dvec3());
                    // Keep the rounding residual until projection subtracts its origin.
                    let high = (host_origin + offset).as_vec3();
                    let translation_low = ((host_origin - high.as_dvec3()) + offset).as_vec3();
                    let transform = Affine3A {
                        matrix3: world_from_host.matrix3 * record.transform.matrix3,
                        translation: high.into(),
                    };
                    let order = table.live;
                    let prior = compatible.as_ref().map(|_| caster_geometry(table, order));
                    let skinned_instance_pose = prepared_skinned.as_ref().map(|skinned| {
                        skinned.instance_deformation(ordinal, record.bounds, padding)
                    });
                    let instance_deformation = skinned_instance_pose
                        .as_ref()
                        .map(|(pose, _)| pose)
                        .or(deformation.as_ref());
                    let local_bounds = if let Some((_, skinned_bounds)) = skinned_instance_pose {
                        skinned_bounds
                    } else if let Some(pose) = &deformation {
                        pose.bounds.and_then(|deformed| {
                            let combined = union_bounds(bounds, deformed);
                            let combined = record
                                .bounds
                                .map_or(combined, |custom| union_bounds(combined, custom));
                            super::pad_vertex_bounds(combined, padding)
                        })
                    } else if padding > 0.0 || has_lods {
                        let bounds = record
                            .bounds
                            .map_or(bounds, |custom| union_bounds(bounds, custom));
                        super::pad_vertex_bounds(bounds, padding)
                    } else {
                        record.bounds
                    };
                    table.commit_draw(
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
                                    local_bounds,
                                    history,
                                    skinned: prepared_skinned.is_some(),
                                },
                                record,
                                deformation: instance_deformation,
                                translation_low,
                            }),
                        },
                        None,
                    )?;
                    if table.live != order + 1 {
                        // A rejected transform shifts the whole suffix, even across clean spans.
                        compatible = None;
                        dense = None;
                    } else if prior.is_some_and(|old| old != caster_geometry(table, order)) {
                        // Sorted, disjoint dirty spans can only repeat the last chunk.
                        let chunk = ordinal / CASTER_CHUNK_SIZE;
                        if dirty_chunks.last() != Some(&chunk) {
                            dirty_chunks.push(chunk);
                        }
                    }
                    if let Some(rows) = &mut dense {
                        let first = table.order[start];
                        let slot = table.order[order];
                        let draw = &table.draws[slot];
                        let peer = if ordinal == 0 && !rows.is_empty() {
                            first + 1
                        } else {
                            first
                        };
                        if slot == first + ordinal
                            && draw.winding_variant() == table.draws[peer].winding_variant()
                            && let Some(row) = instance_bounds(draw, slot as u32, 0)
                        {
                            if ordinal < rows.len() {
                                rows[ordinal] = row;
                            } else {
                                rows.try_reserve(1).map_err(|_| "3D culling bounds")?;
                                rows.push(row);
                            }
                        } else {
                            dense = None;
                        }
                    }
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
            let stable = table.live == start + records.len();
            let lod_layout_generation = match prev_lod_gen {
                Some(prev_gen) if lod_layout_compatible && stable => prev_gen,
                Some(prev_gen) => prev_gen.wrapping_add(1),
                None => 0,
            };
            if stable
                && dense.is_none()
                && compatible.is_some()
                && deformation.is_none()
                && records.len() > 1
                && had_geometry_edits
            {
                dense = rebuild_dense_bounds(table, start, records.len())?;
            }
            let cached = compatible.filter(|_| stable);
            // Material and per-instance coverage changes are handled separately.
            // An incompatible fingerprint may also have replaced a proxy or LOD.
            // Appearance revisions include opaque RGB edits. Only coverage changes above
            // contribute to shadow content, independently of the extraction-order prefix.
            let changed = cached.is_none() || !dirty_chunks.is_empty();
            let content_changed = !shadow_content_unchanged || !dirty_chunks.is_empty();
            table.caster_changed |=
                (changed || palette_changed) && !fingerprint.host.no_shadow_caster;
            table.static_caster_changed |= content_changed && is_static_host;
            let mut spatial = cached.map(|host| host.spatial).unwrap_or_default();
            if changed {
                spatial.update(
                    table,
                    &table.order[start..table.live],
                    &fingerprint,
                    &dirty_chunks,
                    &mut self.work,
                );
            }
            self.hosts.insert(
                entity.id(),
                CachedHost {
                    fingerprint,
                    revision: multi.instances.revision(),
                    geometry_revision: multi.instances.geometry_revision(),
                    palette_revision,
                    sparse_commits: dirty_stats.sparse_commits,
                    full_fallbacks: dirty_stats.full_fallbacks,
                    lod_layout_generation,
                    start: stable.then_some(start),
                    count: table.live - start,
                    dense,
                    proxy_arguments,
                    spatial,
                    seen: true,
                },
            );
        }
        self.hosts.retain(|_, host| host.seen);
        Ok(())
    }
}

fn rebuild_dense_bounds(
    table: &InstanceTable,
    start: usize,
    count: usize,
) -> Result<Option<Vec<InstanceBounds>>, &'static str> {
    let first = table.order[start];
    let winding = table.draws[first].winding_variant();
    let uniform = (0..count).all(|ordinal| {
        let slot = table.order[start + ordinal];
        slot == first + ordinal && table.draws[slot].winding_variant() == winding
    });
    if !uniform {
        return Ok(None);
    }
    let mut rows = Vec::new();
    rows.try_reserve(count).map_err(|_| "3D culling bounds")?;
    for ordinal in 0..count {
        let slot = first + ordinal;
        let Some(row) = instance_bounds(&table.draws[slot], slot as u32, 0) else {
            return Ok(None);
        };
        rows.push(row);
    }
    Ok(Some(rows))
}

// A compatible host retains its material. Stock masks (including transmission)
// read alpha, while custom hooks can also displace vertices or override coverage.
enum Coverage {
    None,
    Mask,
    Custom,
}

impl Coverage {
    fn changed(&self, old: super::DrawAppearance, record: &MultiMesh3dInstance) -> bool {
        match self {
            Self::None => false,
            Self::Mask => old.instance_color[3] != record.color.w,
            Self::Custom => old != super::DrawAppearance::new(record.custom, record.color),
        }
    }

    fn for_slot(table: &InstanceTable, slot: usize) -> Self {
        let draw = &table.draws[slot];
        let material = table.materials.get(draw.material);
        if !is_caster_geometry(draw) || material.alpha.blend().is_some() {
            Self::None
        } else if material.custom.is_some() {
            Self::Custom
        } else if coverage_alpha(material.alpha, draw.route.stock_transmission)
            == nara_pbr_shader::PsoAlphaMode::Mask
        {
            Self::Mask
        } else {
            Self::None
        }
    }
}

// All per-slot inputs to the spatial summary. Mesh, proxy and margin are in the fingerprint.
fn caster_geometry(table: &InstanceTable, order: usize) -> (Affine3A, Option<Aabb3d>, Vec3, f32) {
    let slot = table.order[order];
    let draw = &table.draws[slot];
    (
        draw.transform,
        draw.bounds,
        table.data[slot].translation_low(),
        draw.route.padding,
    )
}

fn union_bounds(a: Aabb3d, b: Aabb3d) -> Aabb3d {
    a.union(b)
}

const CASTER_CHUNK_SIZE: usize = 256;
const GRID: usize = 8;
type Cells = [Option<Aabb3d>; GRID * GRID];

type SpatialWork = super::MultiMesh3dUpdateMetrics;

impl SpatialWork {
    fn bounds<'a>(
        &mut self,
        table: &'a InstanceTable,
        slots: &'a [usize],
    ) -> impl Iterator<Item = (usize, Aabb3d)> + 'a {
        self.visited_bounds += slots.len();
        slots
            .iter()
            .filter_map(|&slot| Some((slot, table.draws[slot].bounds?)))
    }
}

#[derive(Default)]
struct CasterSummary {
    caster_buckets: Vec<Aabb3d>,
    proxy_padding: f32,
    grid_domain: Option<GridDomain>,
    chunks: Vec<CasterChunk>,
}

#[derive(Default)]
struct CasterChunk {
    overall: Option<Aabb3d>,
    proxy_expansion: f32,
    cells: Vec<(u8, Aabb3d)>,
}

#[derive(Clone, Copy)]
struct GridDomain {
    min: [f32; 2],
    span: [f32; 2],
}

impl GridDomain {
    fn new(bounds: Aabb3d) -> Self {
        let size = bounds.size();
        Self {
            min: [bounds.min().x, bounds.min().z],
            span: [size.x.max(1e-3), size.z.max(1e-3)],
        }
    }

    // Compare against the last actual grid, never the previous frame. Clamping changes
    // cell membership only. The stored world bounds are never clipped to a cell edge.
    fn fits(self, next: Self) -> bool {
        (0..2).all(|axis| {
            let span = self.span[axis];
            let offset = next.min[axis] - self.min[axis];
            (0.5 * span..=2.0 * span).contains(&next.span[axis])
                && offset >= -0.5 * span
                && offset + next.span[axis] <= 1.5 * span
        })
    }

    fn insert(self, cells: &mut Cells, bounds: Aabb3d) {
        let center = bounds.center();
        let cell = |value: f32, axis: usize| {
            (((value - self.min[axis]) / self.span[axis]) * GRID as f32)
                .clamp(0.0, (GRID - 1) as f32) as usize
        };
        include(
            &mut cells[cell(center.z, 1) * GRID + cell(center.x, 0)],
            bounds,
        );
    }
}

fn include(target: &mut Option<Aabb3d>, bounds: Aabb3d) {
    *target = Some(target.map_or(bounds, |old| union_bounds(old, bounds)));
}

impl CasterChunk {
    // Populate cells against the pinned domain during the same visit as the maxima.
    // A cold build needs a separate cell pass once all chunks establish the domain.
    fn rebuild(
        &mut self,
        table: &InstanceTable,
        slots: &[usize],
        proxy: Option<Aabb3d>,
        domain: Option<GridDomain>,
        work: &mut SpatialWork,
    ) {
        work.rebuilt_chunks += 1;
        self.overall = None;
        self.proxy_expansion = 0.0;
        let mut cells = [None; GRID * GRID];
        for (slot, b) in work.bounds(table, slots) {
            include(&mut self.overall, b);
            if let Some(local) = proxy {
                self.proxy_expansion = self
                    .proxy_expansion
                    .max(proxy_expansion(table, slot, b, local));
            }
            if let Some(grid) = domain {
                grid.insert(&mut cells, b);
            }
        }
        if domain.is_some() {
            self.store_cells(cells);
        }
    }

    fn store_cells(&mut self, cells: Cells) {
        self.cells.clear();
        self.cells.extend(
            cells
                .into_iter()
                .enumerate()
                .filter_map(|(i, b)| Some((i as u8, b?))),
        );
    }
}

// Keep chunk maxima unrounded so removing the former maximum can shrink the margin.
fn proxy_expansion(table: &InstanceTable, slot: usize, base: Aabb3d, local: Aabb3d) -> f32 {
    let draw = &table.draws[slot];
    let low = table.data[slot].translation_low();
    let Some(world) = local
        .transformed(draw.transform)
        .and_then(|b| b.transformed(Affine3A::from_translation(low)))
        .and_then(|b| super::pad_vertex_bounds(b, draw.route.padding))
    else {
        return f32::INFINITY;
    };
    (base.min() - world.min())
        .max_element()
        .max((world.max() - base.max()).max_element())
}

impl CasterSummary {
    fn update(
        &mut self,
        table: &InstanceTable,
        slots: &[usize],
        fingerprint: &Fingerprint,
        dirty: &[usize],
        work: &mut SpatialWork,
    ) {
        let proxy = fingerprint
            .proxy
            .as_ref()
            .and_then(|key| super::pad_vertex_bounds(key.0.bounds(), fingerprint.padding));
        let mut raw = if fingerprint.proxy.is_some() && proxy.is_none() {
            f32::INFINITY
        } else {
            0.0
        };
        self.caster_buckets.clear();
        if slots.len() <= GRID * GRID {
            for (slot, b) in work.bounds(table, slots) {
                self.caster_buckets.push(b);
                if let Some(local) = proxy {
                    raw = raw.max(proxy_expansion(table, slot, b, local));
                }
            }
        } else {
            raw = raw.max(self.update_chunks(table, slots, proxy, dirty, work));
        }
        self.proxy_padding = if raw > 0.0 { raw.next_up() } else { 0.0 };
    }

    fn update_chunks(
        &mut self,
        table: &InstanceTable,
        slots: &[usize],
        proxy: Option<Aabb3d>,
        dirty: &[usize],
        work: &mut SpatialWork,
    ) -> f32 {
        let full = self.chunks.is_empty();
        self.chunks.resize_with(
            slots.len().div_ceil(CASTER_CHUNK_SIZE),
            CasterChunk::default,
        );
        let mut dirty = dirty.iter().copied().peekable();
        let mut overall = None;
        let mut raw = 0.0f32;
        for (i, (chunk, slice)) in self
            .chunks
            .iter_mut()
            .zip(slots.chunks(CASTER_CHUNK_SIZE))
            .enumerate()
        {
            if full || dirty.next_if_eq(&i).is_some() {
                chunk.rebuild(table, slice, proxy, self.grid_domain, work);
            }
            if let Some(bounds) = chunk.overall {
                include(&mut overall, bounds);
            }
            raw = raw.max(chunk.proxy_expansion);
        }
        let Some(target) = overall.map(GridDomain::new) else {
            self.grid_domain = None;
            return raw;
        };
        if !self.grid_domain.is_some_and(|domain| domain.fits(target)) {
            self.grid_domain = Some(target);
            for (chunk, slice) in self.chunks.iter_mut().zip(slots.chunks(CASTER_CHUNK_SIZE)) {
                let mut cells = [None; GRID * GRID];
                for (_, b) in work.bounds(table, slice) {
                    target.insert(&mut cells, b);
                }
                chunk.store_cells(cells);
            }
        }
        let mut merged = [None; GRID * GRID];
        for chunk in &self.chunks {
            for &(index, bounds) in &chunk.cells {
                include(&mut merged[index as usize], bounds);
            }
        }
        self.caster_buckets.extend(merged.into_iter().flatten());
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Mesh3d, MultiMesh3dInstances, StandardMaterial, geometry, gpu::lod::LodViews};
    use nara_asset::model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, VertexSkin,
    };
    use nara_core::{Color, Quat};
    use nara_ecs::Schedule;
    use nara_scene::{
        WorldOriginOffset3d,
        spatial::{Transform, propagate_spatial, register_spatial},
    };

    fn skinned_unit_mesh() -> Arc<MeshAsset> {
        let base = geometry::cuboid(Vec3::ONE).unwrap();
        let count = base.positions().len();
        Arc::new(
            MeshAsset::new(
                base.positions().to_vec(),
                base.indices().iter().collect::<Vec<u32>>(),
                MeshAttributes {
                    normals: base.attributes().normals.clone(),
                    skin: Some(vec![
                        VertexSkin {
                            joints: [0, 0, 0, 0],
                            weights: [1.0, 0.0, 0.0, 0.0],
                        };
                        count
                    ]),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }

    fn propagate(world: &mut World) {
        register_spatial(world);
        let mut schedule = Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(world);
    }

    #[test]
    fn stock_ao_multimesh_is_automatically_static() {
        for (vertex, instance) in [(true, false), (false, true), (true, true)] {
            let mut world = World::new();
            let mut multi = MultiMesh3d::from_mesh(
                geometry::cuboid(Vec3::ONE).unwrap(),
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
            );
            let material = StandardMaterial::from_color(Color::WHITE)
                .vertex_alpha_as_ao(vertex)
                .instance_custom_x_as_ao(instance);
            multi.material = Some(material.0.clone());
            let entity = world.spawn(multi).id();
            let mut table = InstanceTable::default();
            assert!(table.sync(&world, &LodViews::default()));
            let fp = &table.multi.hosts[&entity].fingerprint;
            assert!(!fp.host.has_custom_shader);
            assert!(table.is_static_multi_host(
                &fp.host,
                &fp.mesh,
                material.0.inline_asset(),
                false
            ));
        }
    }

    #[test]
    fn static_multimesh_palette_edits_invalidate_cascades() {
        let mut world = World::new();
        let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap();
        let mut skin = SkinnedMultiMesh3d::new(1).unwrap();
        skin.palettes
            .set_unique_palettes(1, vec![Mat4::IDENTITY], Vec::new())
            .unwrap();
        let host = world
            .spawn((
                MultiMesh3d::from_mesh(skinned_unit_mesh(), instances),
                skin,
                crate::ShadowMobility3d::Static,
            ))
            .id();
        let mut table = InstanceTable::default();
        assert!(table.sync(&world, &LodViews::default()));
        let before = table.static_caster_revision;
        world
            .get_mut::<SkinnedMultiMesh3d>(host)
            .unwrap()
            .palettes
            .set_unique_palettes(1, vec![Mat4::from_translation(Vec3::X)], Vec::new())
            .unwrap();
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        assert_ne!(table.static_caster_revision, before);
    }

    #[test]
    fn lod_layout_generation_ignores_host_transform_material_origin_and_skinned_palette_updates() {
        let mut world = World::new();
        let lod0 = skinned_unit_mesh();
        let lod1 = skinned_unit_mesh();
        let instances = MultiMesh3dInstances::new(vec![
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
                ..Default::default()
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(2.0, 0.0, 0.0)),
                ..Default::default()
            },
        ])
        .unwrap();
        let mut skinned = SkinnedMultiMesh3d::new(2).unwrap();
        skinned
            .palettes
            .set_shared_palettes(2, vec![Mat4::IDENTITY; 2], vec![0, 0], Vec::new())
            .unwrap();
        let mat_a = StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgb(0.8, 0.2, 0.2),
                ..Default::default()
            })
            .unwrap(),
        ));
        let mat_b = StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgb(0.2, 0.8, 0.3),
                ..Default::default()
            })
            .unwrap(),
        ));
        let host = world
            .spawn((
                MultiMesh3d::from_mesh(Arc::clone(&lod0), instances)
                    .with_lods([MultiMeshLod3d {
                        mesh: lod1.into(),
                        min_distance: 15.0,
                        max_screen_fraction: None,
                    }])
                    .with_lod_hysteresis(1.5),
                mat_a,
                skinned,
                Transform::IDENTITY,
            ))
            .id();
        propagate(&mut world);

        let mut table = InstanceTable::default();
        let mut sync = |world: &World| {
            table.begin_extraction();
            assert!(table.sync(world, &LodViews::default()));
            table.multi_lod_params(host).2
        };

        let gen0 = sync(&world);

        // 1. Moving host Transform must NOT bump lod_layout_generation.
        world.get_mut::<Transform>(host).unwrap().translation = Vec3::new(4.0, 1.0, -3.0);
        propagate(&mut world);
        assert_eq!(sync(&world), gen0, "host transform edit must keep LOD gen");

        // 2. Changing host material must NOT bump lod_layout_generation.
        world.entity_mut(host).insert(mat_b);
        assert_eq!(sync(&world), gen0, "host material edit must keep LOD gen");

        // 3. Rebasing world origin must NOT bump lod_layout_generation.
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [64.0, 0.0, -32.0],
            generation: 1,
            last_delta: Vec3::new(64.0, 0.0, -32.0),
        });
        assert_eq!(sync(&world), gen0, "world origin shift must keep LOD gen");

        // 4. Spawning an unrelated entity (shifting table.live) must NOT bump lod_layout_generation.
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
            Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
        ));
        propagate(&mut world);
        assert_eq!(sync(&world), gen0, "prefix shift must keep LOD gen");

        // 5. Updating SkinnedMultiMesh3d palette count and base offset must NOT bump lod_layout_generation.
        world
            .get_mut::<SkinnedMultiMesh3d>(host)
            .unwrap()
            .palettes
            .set_shared_palettes(
                2,
                vec![
                    Mat4::from_rotation_y(0.2),
                    Mat4::IDENTITY,
                    Mat4::from_rotation_y(-0.3),
                    Mat4::IDENTITY,
                ],
                vec![0, 1],
                Vec::new(),
            )
            .unwrap();
        assert_eq!(
            sync(&world),
            gen0,
            "skinned palette count/layout update must keep LOD gen"
        );

        // 6. Sparse per-instance transform edit must NOT bump lod_layout_generation.
        world
            .get_mut::<MultiMesh3d>(host)
            .unwrap()
            .instances
            .set_transform_if_changed(
                0,
                Affine3A::from_rotation_translation(Quat::from_rotation_y(0.4), Vec3::X * -1.5),
            )
            .unwrap();
        assert_eq!(sync(&world), gen0, "sparse instance edit must keep LOD gen");

        // 7. Full replace_all MUST bump lod_layout_generation.
        world
            .get_mut::<MultiMesh3d>(host)
            .unwrap()
            .instances
            .replace_all(vec![
                MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(2.0, 0.0, 0.0)),
                    ..Default::default()
                },
                MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
                    ..Default::default()
                },
            ])
            .unwrap();
        let gen1 = sync(&world);
        assert_eq!(gen1, gen0 + 1, "replace_all must bump LOD gen");

        // 8. Changing LOD hysteresis MUST bump lod_layout_generation.
        world.get_mut::<MultiMesh3d>(host).unwrap().lod_hysteresis = 2.5;
        let gen2 = sync(&world);
        assert_eq!(gen2, gen1 + 1, "lod_hysteresis change must bump LOD gen");

        // 9. Changing visible_count MUST bump lod_layout_generation.
        world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = Some(1);
        let gen3 = sync(&world);
        assert_eq!(gen3, gen2 + 1, "visible_count change must bump LOD gen");
    }
}
