use std::{collections::HashMap, sync::Arc};

use crate::gpu::gpu_driven::{InstanceBounds, instance_bounds};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_render_data_3d::{MultiMesh3d, MultiMeshLod3d, SkinnedMultiMesh3d};

use super::{
    CachedQuery, Deformation, DrawRequest, DrawSource, Entity, EntityRef, GlobalTransform,
    InheritedVisibility, InstanceTable, MeshKey, MultiMesh3dInstance, RenderLayers, World,
    caster_geometry as is_caster_geometry, coverage_alpha, has_deformation,
    skinned_multi::{
        PaletteCache, PreparedSkinnedMulti, SkinnedMultiFingerprint, merge_sorted_spans,
    },
};

mod caster_summary;
use caster_summary::{CASTER_CHUNK_SIZE, CasterSummary};

#[derive(Clone, Copy)]
pub(in crate::gpu) struct MultiDraw {
    pub(in crate::gpu) max_distance: f32,
    pub(in crate::gpu) distance_link: Option<Entity>,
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
    palettes: Option<PaletteCache>,
    sparse_commits: u64,
    full_fallbacks: u64,
    lod_layout_generation: u64,
    // The order slice is the stable ordinal -> dense slot mapping. Compaction repairs
    // it in place. A shifted prefix or a rejected transform forces a full rebuild.
    order_start: usize,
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
    levels: [Option<ResolvedMultiLod>; 3],
    proxy: Option<MeshKey>,
    transform: Affine3A,
    deformation: Option<Deformation>,
    skinned_multi: SkinnedMultiFingerprint,
    layers: RenderLayers,
    padding: f32,
    max_distance: f32,
    distance_link: Option<Entity>,
    logical_bounds: Option<Aabb3d>,
    authored_levels: usize,
    lod_hysteresis_bits: u32,
    lod_transition_width_bits: u32,
    history: (usize, usize, u64),
    origin: Option<nara_scene::spatial::WorldOriginOffset3d>,
}

#[derive(PartialEq)]
pub(in crate::gpu) struct ResolvedMultiLod {
    pub(in crate::gpu) mesh: MeshKey,
    pub(in crate::gpu) transition: [f32; 2],
    material: Option<LodMaterial>,
    debug_bits: u32,
}

// The material table owns the corresponding surface, coverage and texture snapshot.
#[derive(PartialEq)]
struct LodMaterial {
    slot: usize,
    id: super::MaterialId,
    key: super::materials::MaterialKey,
    route: super::MaterialRoute,
    double_sided: bool,
}

impl ResolvedMultiLod {
    pub(in crate::gpu) fn material_id(&self) -> Option<&super::MaterialId> {
        self.material.as_ref().map(|material| &material.id)
    }

    pub(in crate::gpu) fn surface_override(&self) -> u32 {
        // CPU-selected MultiMesh draws consume the same slot word as GPU compaction.
        let surface = self.material.as_ref().map_or(0, |m| m.slot as u32 + 1);
        debug_assert!(surface < 1 << 24);
        surface | (self.debug_bits << 24)
    }

    pub(in crate::gpu) fn draw(&self, base: &super::Draw) -> super::Draw {
        let mut draw = base.clone();
        draw.mesh = self.mesh.clone();
        if let Some(material) = &self.material {
            draw.material = material.slot;
            draw.material_id = material.id.clone();
            draw.route = material.route;
            draw.double_sided = material.double_sided || draw.uncertain_winding;
        }
        draw
    }
}

impl InstanceTable {
    fn resolve_lod_material(
        &mut self,
        world: &World,
        entity: EntityRef<'_>,
        slot: &nara_asset::AssetSlot<nara_asset::model::Material3dAsset>,
        revision: Option<&crate::MultiMeshImpostorRevision>,
    ) -> Result<Option<LodMaterial>, &'static str> {
        let Some(base) = self.material_snapshots.resolve(world, slot) else {
            return Ok(None);
        };
        let descriptor = base.descriptor();
        if matches!(
            descriptor.alpha_mode,
            nara_asset::model::AlphaMode::Blend(_)
        ) || descriptor.transmission_factor > 0.
            || base.textures().any(|image| image.resolve(world).is_none())
        {
            return Ok(None);
        }
        let id = (entity.id(), super::MaterialVariantKey::for_slot(slot));
        let shader = self
            .descriptor_shaders
            .resolve(
                world,
                entity,
                Some(&base),
                &id,
                &mut self.live_materials,
                &self.last_good,
            )
            .cloned();
        if descriptor.custom_shader.is_some()
            && (shader
                .as_ref()
                .is_none_or(|s| self.live_materials.reload_failed(s))
                || self.descriptor_shaders.blocked.contains_key(&id))
        {
            return Ok(None);
        }
        if let Some(expected) = revision
            && (base != expected.material
                || shader
                    .as_ref()
                    .is_none_or(|s| s.digest() != expected.shader_digest)
                || !base
                    .textures()
                    .map(|t| t.resolve(world).map(|image| image.content_hash()))
                    .eq(expected.images.map(Some)))
        {
            return Ok(None);
        }
        let inputs =
            super::MaterialInputs::from_entity(world, entity, Some(&base), shader.as_ref());
        let route = super::MaterialRoute::new(&inputs, None);
        if route.scene_color {
            return Ok(None);
        }
        let key = inputs.key();
        let slot = self.materials.acquire(world, inputs)?;
        Ok(Some(LodMaterial {
            slot,
            id,
            key,
            route,
            double_sided: descriptor.double_sided,
        }))
    }

    pub(super) fn remap_multi_materials(&mut self, remapped: &HashMap<usize, usize>) {
        for host in self.multi.hosts.values_mut() {
            for material in host
                .fingerprint
                .levels
                .iter_mut()
                .flatten()
                .filter_map(|lod| lod.material.as_mut())
            {
                if let Some(&slot) = remapped.get(&material.slot) {
                    material.slot = slot;
                }
            }
        }
    }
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

    pub(in crate::gpu) fn replacement_ready(&self, draw: &super::Draw, target: Entity) -> bool {
        let Some(other) = self.multi.hosts.get(&target) else {
            return false;
        };
        let host = &self.multi.hosts[&draw.entity];
        let (source, replacement) = (&host.fingerprint, &other.fingerprint);
        let Some(last) = replacement
            .authored_levels
            .checked_sub(1)
            .and_then(|index| replacement.levels.get(index))
            .and_then(Option::as_ref)
        else {
            return false;
        };
        host.count == other.count
            && source.transform == replacement.transform
            && source.logical_bounds == replacement.logical_bounds
            && source.lod_transition_width_bits == replacement.lod_transition_width_bits
            && source.lod_hysteresis_bits == replacement.lod_hysteresis_bits
            && last.transition == [source.max_distance, f32::INFINITY]
            && last.material.is_some()
    }

    pub(in crate::gpu) fn multi_slots(&self, draw: &super::Draw) -> &[usize] {
        let start = self.multi.hosts[&draw.entity].order_start;
        &self.order[start..start + self.host_len(draw)]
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

    pub(in crate::gpu) fn multi_lods(
        &self,
        entity: Entity,
    ) -> impl Iterator<Item = &ResolvedMultiLod> {
        self.multi
            .hosts
            .get(&entity)
            .into_iter()
            .flat_map(|cached| &cached.fingerprint.levels)
            .flatten()
    }

    /// Visits LOD0 and every resolved per-LOD material override for `draw`, paired
    /// with each level's `stock_transmission` flag.
    pub(in crate::gpu) fn draw_materials<'a>(
        &'a self,
        draw: &'a super::Draw,
    ) -> impl Iterator<Item = (&'a super::materials::Material, bool)> + 'a {
        let base = std::iter::once((
            self.materials.get(draw.material),
            draw.route.stock_transmission,
        ));
        let lods = draw
            .multi
            .into_iter()
            .flat_map(move |_| self.multi_lods(draw.entity))
            .filter_map(move |level| {
                let mat = level.material.as_ref()?;
                Some((self.materials.get(mat.slot), mat.route.stock_transmission))
            });
        base.chain(lods)
    }

    pub(in crate::gpu) fn draw_has_aux(&self, draw: &super::Draw) -> bool {
        draw.mesh.0.aux().is_some()
            || (draw.multi.is_some()
                && self
                    .multi_lods(draw.entity)
                    .any(|level| level.mesh.0.aux().is_some()))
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

    pub(in crate::gpu) fn caster_intersects(
        &self,
        draw: &super::Draw,
        intersects: impl Fn(Aabb3d) -> bool,
    ) -> bool {
        if draw.multi.is_some() {
            return self.multi.hosts.get(&draw.entity).is_none_or(|host| {
                host.spatial.has_unknown_bounds
                    || host.spatial.caster_buckets.iter().copied().any(intersects)
            });
        }
        draw.bounds.is_none_or(intersects)
    }

    pub(in crate::gpu) fn multi_caster_buckets(&self, entity: Entity) -> Option<&[Aabb3d]> {
        self.multi
            .hosts
            .get(&entity)
            .map(|cached| cached.spatial.caster_buckets.as_slice())
    }
}

impl CachedHost {
    fn release_lods(&self, table: &mut InstanceTable) {
        for material in self
            .fingerprint
            .levels
            .iter()
            .flatten()
            .filter_map(|lod| lod.material.as_ref())
        {
            table.materials.release(material.slot);
        }
    }
}

impl MultiExtractor {
    pub(super) fn lod_shadow_materials(&self) -> impl Iterator<Item = (usize, bool)> + '_ {
        self.hosts
            .values()
            .filter(|host| host.count > 0 && !host.fingerprint.host.no_shadow_caster)
            .flat_map(|host| host.fingerprint.levels.iter().flatten())
            .filter_map(|lod| {
                let mat = lod.material.as_ref()?;
                Some((mat.slot, mat.route.stock_transmission))
            })
    }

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
            let logical_bounds = entity.get::<crate::MultiMeshLodBounds>().map(|b| b.0);
            let mut bounds = logical_bounds.map_or(mesh.bounds(), |b| b.union(mesh.bounds()));
            let skinned_companion = entity.get::<SkinnedMultiMesh3d>().filter(|_| {
                mesh.attributes().skin.is_some() && mesh.default_morph_weights().is_empty()
            });
            let material = multi
                .material
                .as_ref()
                .and_then(|slot| table.material_snapshots.resolve(world, slot));
            let (resolved, material) = table.resolve_host(
                world,
                entity,
                material.as_ref(),
                (super::Variant::Authored, true),
                multi.cast_shadows,
                multi.receive_shadows,
            );
            let mut levels = [None, None, None];
            let allow_lods = (!has_deformation(&mesh) || skinned_companion.is_some())
                && MultiMeshLod3d::valid_levels(&multi.lods);
            if allow_lods {
                for (index, (slot, level)) in levels.iter_mut().zip(&multi.lods).enumerate() {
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
                                    && (skinned_companion.is_none()
                                        || lod.aux().is_some() == mesh.aux().is_some())
                            })
                    else {
                        break;
                    };
                    let revision = entity
                        .get::<crate::MultiMeshImpostorRevision>()
                        .filter(|_| index + 1 == multi.lods.len());
                    if revision
                        .is_some_and(|expected| expected.mesh != lod || level.material.is_none())
                    {
                        break;
                    }
                    let material = if let Some(slot) = &level.material {
                        if skinned_companion.is_some()
                            || mesh.indices().is_empty()
                            || mesh.topology() != nara_asset::model::MeshTopology::TriangleList
                        {
                            break;
                        }
                        let Some(material) =
                            table.resolve_lod_material(world, entity, slot, revision)?
                        else {
                            break;
                        };
                        Some(material)
                    } else {
                        None
                    };
                    bounds = union_bounds(bounds, lod.bounds());
                    let key = material.as_ref().map_or(&resolved.material, |m| &m.key);
                    let impostor = revision.is_some() || key.is_impostor();
                    *slot = Some(ResolvedMultiLod {
                        mesh: MeshKey(lod),
                        debug_bits: (index as u32 + 1) | (u32::from(impostor) << 2),
                        material,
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
            use crate::gpu::lod::nonnegative;
            let padding = nonnegative(multi.displacement_margin);
            let lod_hysteresis = nonnegative(multi.lod_hysteresis);
            let lod_transition_width = nonnegative(multi.lod_transition_width);
            let layers = entity
                .get::<RenderLayers>()
                .copied()
                .unwrap_or(RenderLayers(multi.layers));
            let world_from_host = crate::gpu::presentation_pose(world, entity.id(), transform);
            // Companion SkinnedMultiMesh3d supplies per-instance skinning palettes; otherwise
            // each record places the same completed host-local pose.
            let total_instances = multi.instances.as_slice().len();
            let prepared_skinned = if let Some(skinned) = skinned_companion {
                Some(PreparedSkinnedMulti::prepare(
                    table,
                    &mesh,
                    &levels,
                    skinned,
                    (records.len(), total_instances),
                    self.hosts
                        .get_mut(&entity.id())
                        .filter(|host| {
                            host.fingerprint.mesh == MeshKey(mesh.clone())
                                && host.fingerprint.levels == levels
                                && host.fingerprint.logical_bounds == logical_bounds
                        })
                        .and_then(|host| host.palettes.take())
                        .unwrap_or_default(),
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
            let palette_revision = skinned_companion.map_or(0, |skin| skin.palettes.revision());
            let history = (
                multi.instances.as_slice().len(),
                records.len(),
                multi.motion_revision(),
            );
            let max_distance = multi
                .max_distance
                .filter(|_| {
                    !has_deformation(&mesh)
                        && !mesh.indices().is_empty()
                        && mesh.topology() == nara_asset::model::MeshTopology::TriangleList
                        && multi.validate().is_ok()
                })
                .unwrap_or_default();
            let mut resolved = resolved;
            for material in levels
                .iter()
                .flatten()
                .filter_map(|lod| lod.material.as_ref())
            {
                resolved.route.padding = resolved.route.padding.max(material.route.padding);
                resolved.has_custom_shader |= table.materials.get(material.slot).custom.is_some();
            }
            // Camera cutoffs and changing per-level coverage cannot use a frozen cascade.
            if max_distance > 0. || levels.iter().flatten().any(|l| l.material.is_some()) {
                resolved.shadow_mobility = Some(crate::ShadowMobility3d::Dynamic);
            }
            let distance_link = entity.get::<crate::MultiMeshDistanceLink>().map(|l| l.0);
            let fingerprint = Fingerprint {
                logical_bounds,
                authored_levels: multi.lods.len(),
                distance_link,
                max_distance,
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
            if let Some(old) = &previous {
                old.release_lods(table);
            }
            // An explicitly static host must invalidate cached depth when its palette
            // changes, even when the new pose has identical conservative bounds.
            table.static_caster_changed |= matches!(
                fingerprint.host.shadow_mobility,
                Some(
                    crate::ShadowMobility3d::Static
                        | crate::ShadowMobility3d::AnchoredDisplacement { .. }
                )
            ) && !fingerprint.host.no_shadow_caster
                && previous
                    .as_ref()
                    .is_some_and(|cached| cached.palette_revision != palette_revision);
            table.caster_topology_changed |= previous.as_ref().is_none_or(|old| {
                old.count != records.len()
                    || old.fingerprint.levels != fingerprint.levels
                    || old.fingerprint.proxy != fingerprint.proxy
                    || old.fingerprint.max_distance != fingerprint.max_distance
            });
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
                    && cached.fingerprint.max_distance == max_distance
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
            let palette_dirty = prepared_skinned
                .as_ref()
                .filter(|_| compatible.is_some())
                .map(|pose| pose.update_offsets(table, start, records, padding))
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
                    } else if padding > 0.0 || has_lods || logical_bounds.is_some() {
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
                                    max_distance,
                                    distance_link,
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
                    palettes: prepared_skinned.map(|prepared| prepared.cache),
                    sparse_commits: dirty_stats.sparse_commits,
                    full_fallbacks: dirty_stats.full_fallbacks,
                    lod_layout_generation,
                    order_start: start,
                    start: stable.then_some(start),
                    count: table.live - start,
                    dense,
                    proxy_arguments,
                    spatial,
                    seen: true,
                },
            );
        }
        self.hosts.retain(|_, host| {
            if !host.seen {
                host.release_lods(table);
            }
            host.seen
        });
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

type SpatialWork = super::MultiMesh3dUpdateMetrics;

#[cfg(test)]
#[path = "../../../tests/unit/extract/gpu/instances/multi.rs"]
mod tests;
