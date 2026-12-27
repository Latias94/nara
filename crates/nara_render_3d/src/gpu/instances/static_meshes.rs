use super::*;
use nara_asset::{AssetProductRef, AssetVersion};
use nara_ecs::{Component, QueryState, With, bevy_ecs::change_detection::ContiguousRef};
use nara_render_data_3d::{DetailLayer3d, Lightmap3d, Lightmap3dSource};
use nara_scene::spatial::{ChildOf, WorldOriginOffset3d};

const RIGID_EXTRACT_PAR_THRESHOLD: usize = 256;
const RIGID_EXTRACT_CHUNK_SIZE: usize = 128;

#[derive(Clone, Copy)]
struct RigidJob {
    transform: Affine3A,
    local_bounds: Aabb3d,
}

#[derive(Clone, Copy)]
struct PrecomputedRigid {
    data: Option<DrawData>,
    world_bounds: Option<Aabb3d>,
    center: Vec3,
}

impl Default for PrecomputedRigid {
    fn default() -> Self {
        Self {
            data: None,
            world_bounds: None,
            center: Vec3::ZERO,
        }
    }
}

fn precompute_rigid_chunk(jobs: &[RigidJob], out: &mut [PrecomputedRigid]) {
    for (job, slot) in jobs.iter().zip(out.iter_mut()) {
        let data = DrawData::from_transform(job.transform, Vec3::ZERO);
        let world_bounds = data
            .is_some()
            .then(|| job.local_bounds.transformed(job.transform))
            .flatten();
        let center = world_bounds.map_or_else(|| job.transform.translation.into(), Aabb3d::center);
        *slot = PrecomputedRigid {
            data,
            world_bounds,
            center,
        };
    }
}

fn precompute_rigid_jobs(jobs: &[RigidJob], out: &mut Vec<PrecomputedRigid>, allow_parallel: bool) {
    out.clear();
    out.resize(jobs.len(), PrecomputedRigid::default());
    #[cfg(not(target_arch = "wasm32"))]
    if allow_parallel && jobs.len() >= RIGID_EXTRACT_PAR_THRESHOLD {
        nara_app::tasks::compute_pool().scope(|scope| {
            for (job_chunk, out_chunk) in jobs
                .chunks(RIGID_EXTRACT_CHUNK_SIZE)
                .zip(out.chunks_mut(RIGID_EXTRACT_CHUNK_SIZE))
            {
                scope.spawn(async move {
                    precompute_rigid_chunk(job_chunk, out_chunk);
                });
            }
        });
        return;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = allow_parallel;
    for (job_chunk, out_chunk) in jobs
        .chunks(RIGID_EXTRACT_CHUNK_SIZE)
        .zip(out.chunks_mut(RIGID_EXTRACT_CHUNK_SIZE))
    {
        precompute_rigid_chunk(job_chunk, out_chunk);
    }
}

type MeshQuery = (
    Entity,
    Ref<'static, Mesh3d>,
    Ref<'static, GlobalTransform>,
    Ref<'static, InheritedVisibility>,
);
type Column<T> = Option<QueryState<(Entity, Ref<'static, T>), With<Mesh3d>>>;

// Include the extraction tick itself. A caller with direct World access can mutate
// components between two extractions without advancing the clock.
fn changed(tick: Tick, since: Tick, now: Tick) -> bool {
    tick == since || tick.is_newer_than(since, now)
}

// Split optional columns into independent queries so an unregistered component does
// not prevent query initialization in a standalone world.
fn collect_changes<T: Component>(
    column: &mut Column<T>,
    world: &World,
    since: Tick,
    now: Tick,
    tables_cache: &mut HashMap<u32, CachedTable>,
) -> bool {
    if column.is_none() {
        *column = QueryState::try_new(world);
    }
    let Some(query) = column else { return true };
    let Ok(tables) = query.contiguous_iter(world) else {
        return false;
    };
    for (entities, values) in tables {
        let (_, ticks) = ContiguousRef::split(values);
        let id = world.entity(entities[0]).location().table_id.as_u32();
        if let Some(cached) = tables_cache.get_mut(&id) {
            cached.collect(ticks.changed(), since, now);
        }
    }
    true
}

#[derive(Default)]
struct CachedTable {
    entities: Vec<Entity>,
    dynamic: bool,
    seen: bool,
    dirty: Vec<usize>,
    // Prefix sum of emitted draws. Hidden, missing and singular rows occupy no slot.
    offsets: Vec<usize>,
}

impl CachedTable {
    fn collect(&mut self, ticks: &[Tick], since: Tick, now: Tick) {
        for (row, &tick) in ticks.iter().enumerate() {
            if changed(tick, since, now) {
                self.dirty.push(row);
            }
        }
    }
}

// The store revision fixes iteration order. Only resident handles can change a draw
// through a catalogue remap or a publication becoming unusable without a store edit.
#[derive(Default)]
struct Store {
    revision: Option<AssetSlotRevision>,
    bindings: Vec<(Option<AssetProductRef>, Option<AssetVersion>)>,
}

impl Store {
    fn changed<T: Asset>(&mut self, world: &World, inspect: bool) -> bool {
        let revision = store_revision::<T>(world);
        let edited = self.revision != revision;
        if !edited && !inspect {
            return false;
        }
        let server = world.get_resource::<AssetServer>();
        let states = world.get_resource::<AssetStates>();
        let assets = world.get_resource::<Assets<T>>();
        let entries = || {
            assets.into_iter().flat_map(Assets::iter).map(|(h, _)| {
                let product = server
                    .filter(|s| s.get_handle::<T>(h.id()).is_some())
                    .and_then(|s| s.product(h.id()));
                let state = states.and_then(|s| s.state(h.id()));
                (
                    product,
                    state.map_or(Some(AssetVersion::ZERO), |s| s.usable_version()),
                )
            })
        };
        if !edited && self.bindings.iter().copied().eq(entries()) {
            return false;
        }
        self.revision = revision;
        self.bindings.clear();
        self.bindings.extend(entries());
        true
    }
}

struct PreparedRigidRow {
    mesh: Arc<MeshAsset>,
    transform: Affine3A,
    job_index: usize,
}

#[derive(Default)]
pub(super) struct StaticMeshes {
    query: Option<QueryState<MeshQuery>>,
    tables: HashMap<u32, CachedTable>,
    outline: Column<Outline3d>,
    meshes: Store,
    materials: Store,
    shaders: Store,
    origin: Option<WorldOriginOffset3d>,
    presentation: bool,
    lightmaps: bool,
    material: Column<StandardMaterial>,
    overrides: Column<nara_render_data::MaterialParameterOverrides>,
    detail: Column<DetailLayer3d>,
    detail_images: Option<AssetSlotRevision>,
    shader: Column<ShaderMaterial3d>,
    instance: Column<MaterialInstanceData3d>,
    layers: Column<RenderLayers>,
    teleport: Column<nara_app::SpatialDiscontinuity>,
    rigid_jobs: Vec<RigidJob>,
    rigid_results: Vec<PrecomputedRigid>,
    prepared_rows: Vec<Option<PreparedRigidRow>>,
    #[cfg(test)]
    force_sequential: bool,
}

impl StaticMeshes {
    fn collect_values<T: Component>(
        column: &mut Column<T>,
        cache: &mut HashMap<u32, CachedTable>,
        world: &World,
        mut differs: impl FnMut(Entity, &T, usize) -> bool,
        since: Tick,
        now: Tick,
    ) -> bool {
        if column.is_none() {
            *column = QueryState::try_new(world);
        }
        let Some(query) = column else { return true };
        let Ok(tables) = query.contiguous_iter(world) else {
            return false;
        };
        for (entities, values) in tables {
            let id = world.entity(entities[0]).location().table_id.as_u32();
            let Some(rows) = cache.get_mut(&id) else {
                continue;
            };
            if rows.dynamic || rows.entities != entities {
                continue;
            }
            let (values, ticks) = ContiguousRef::split(values);
            rows.collect(ticks.changed(), since, now);
            for (row, (&entity, authored)) in entities.iter().zip(values).enumerate() {
                if rows.offsets[row] == rows.offsets[row + 1] {
                    continue;
                }
                if differs(entity, authored, rows.offsets[row]) {
                    rows.dirty.push(row);
                }
            }
        }
        true
    }

    pub(super) fn extract(
        &mut self,
        world: &World,
        since: Option<Tick>,
        inspect: bool,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        if self.query.is_none() {
            self.query = QueryState::try_new(world);
        }
        let StaticMeshes {
            query,
            shader,
            tables: cache,
            rigid_jobs,
            rigid_results,
            prepared_rows,
            ..
        } = self;
        #[cfg(test)]
        let allow_parallel = !self.force_sequential;
        #[cfg(not(test))]
        let allow_parallel = true;
        let Some(query) = query else {
            return Ok(());
        };
        let Ok(tables) = query.contiguous_iter(world) else {
            // A sparse disabling filter requires archetype iteration.
            cache.clear();
            for (id, mesh, transform, visibility) in query.iter(world) {
                if visibility.get() {
                    table.extract_mesh(world, id, &mesh, &transform)?;
                }
            }
            return Ok(());
        };
        let now = world.read_change_tick();
        let edited = self.meshes.changed::<MeshAsset>(world, inspect)
            | self.materials.changed::<Material3dAsset>(world, inspect)
            | self.shaders.changed::<crate::Shader3dAsset>(world, inspect);
        let revision = store_revision::<nara_asset::image::ImageAsset>(world);
        let refresh_detail = inspect || self.detail_images != revision;
        self.detail_images = revision;
        let origin = world.get_resource::<WorldOriginOffset3d>().copied();
        let presentation = world.get_resource::<CameraPresentationPoses>();
        let directed = presentation.is_some_and(|poses| !poses.is_empty());
        let lightmaps = has_lightmaps(world);
        for cached in cache.values_mut() {
            cached.seen = false;
            cached.dirty.clear();
        }
        let since = since.filter(|&since| {
            !edited
                && self.lightmaps == lightmaps
                && self.origin == origin
                && if table.descriptor_shaders.cache.is_empty() && !table.descriptor_shaders.retry {
                    collect_changes(&mut self.material, world, since, now, cache)
                } else {
                    // A live descriptor can advance to a different scene-color route without
                    // an ECS write when its replacement is promoted after recording.
                    Self::collect_values(&mut self.material, cache, world, |entity, _, order| {
                        table.descriptor_changed(world, entity, order)
                    }, since, now)
                }
                && collect_changes(&mut self.overrides, world, since, now, cache)
                && collect_changes(&mut self.detail, world, since, now, cache)
                && Self::collect_values(&mut self.instance, cache, world, |_, value, order| {
                    value.0.to_array().map(f32::to_bits) != table.appearances[table.order[order]].custom
                }, since, now)
                // Resolve live slots and last-good routing before any table edits.
                && Self::collect_values(shader, cache, world, |entity, authored, order| {
                    let draw = &table.draws[table.order[order]];
                    let old = table.materials.get(draw.material);
                    let shader = table.live_materials.resolve(world, Some(authored));
                    let inputs = MaterialInputs::new(old.source.as_ref(), shader);
                    old.authored_generation() != shader.map(ShaderMaterial3d::material_gen)
                        || MaterialRoute::new(&inputs, table.last_good.get(&(entity, MaterialVariantKey::Ecs)).map(ShaderMaterial3d::options)) != draw.route
                }, since, now)
                && collect_changes(&mut self.outline, world, since, now, cache)
                && collect_changes(&mut self.layers, world, since, now, cache)
                && collect_changes(&mut self.teleport, world, since, now, cache)
        });
        self.origin = origin;
        let refresh_presentation = directed || self.presentation;
        self.presentation = directed;
        self.lightmaps = lightmaps;
        let global = world
            .component_id::<GlobalTransform>()
            .expect("registered mesh query");
        for (entities, meshes, transforms, visibility) in tables {
            let first = world.entity(entities[0]);
            let id = first.location().table_id;
            let cached = cache.entry(id.as_u32()).or_default();
            cached.seen = true;
            let (meshes, mesh_ticks) = ContiguousRef::split(meshes);
            let (visibility, visibility_ticks) = ContiguousRef::split(visibility);
            let (transforms, transform_ticks) = ContiguousRef::split(transforms);
            let start = table.live;
            // Dense markers change membership. Compare the ordered entity IDs even
            // when a removal and an insertion happen to cancel in the row count.
            if let Some(since) = since.filter(|_| {
                !cached.dynamic
                    // A newly resolved map can change the surface slot and stock PBR tier.
                    && !(refresh_detail && first.contains::<DetailLayer3d>())
                    && cached.offsets.first() == Some(&start)
                    && cached.entities == entities
            }) {
                if world.storages().tables[id]
                    .get_summary_tick(global)
                    .is_none_or(|t| changed(t.get(), since, now))
                {
                    cached.collect(transform_ticks.changed(), since, now);
                }
                cached.collect(mesh_ticks.changed(), since, now);
                cached.collect(visibility_ticks.changed(), since, now);
                if refresh_presentation {
                    for (row, (&entity, global)) in entities.iter().zip(transforms).enumerate() {
                        let pose = presentation
                            .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global));
                        if cached.offsets[row] == cached.offsets[row + 1]
                            || table.draws[table.order[cached.offsets[row]]].transform != pose
                        {
                            cached.dirty.push(row);
                        }
                    }
                }
                if cached.dirty.is_empty() {
                    table.live = cached.offsets[entities.len()];
                    continue;
                }
                cached.dirty.sort_unstable();
                cached.dirty.dedup();
                let precompute = cached.dirty.len() >= RIGID_EXTRACT_PAR_THRESHOLD;
                if precompute {
                    rigid_jobs.clear();
                    prepared_rows.clear();
                    prepared_rows.reserve(cached.dirty.len());
                    for &row in &cached.dirty {
                        let prepared = if visibility[row].get() {
                            let entity_id = entities[row];
                            let entity = world.entity(entity_id);
                            if !entity.contains::<LodGroup3d>()
                                && let Some(mesh) =
                                    table.mesh_snapshots.resolve(world, &meshes[row].0)
                                && !has_deformation(&mesh)
                            {
                                let transform = presentation.map_or_else(
                                    || transforms[row].affine(),
                                    |poses| poses.resolve(entity_id, &transforms[row]),
                                );
                                let job_index = rigid_jobs.len();
                                rigid_jobs.push(RigidJob {
                                    transform,
                                    local_bounds: mesh.bounds(),
                                });
                                Some(PreparedRigidRow {
                                    mesh,
                                    transform,
                                    job_index,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        prepared_rows.push(prepared);
                    }
                    precompute_rigid_jobs(rigid_jobs, rigid_results, allow_parallel);
                }
                let mut cursor = 0;
                let mut dirty_idx = 0;
                let commit_result: Result<(), &'static str> = (|| {
                    for i in cached.dirty.iter().copied().chain([entities.len()]) {
                        // Repair only shifted order entries after a row starts/stops emitting.
                        if table.live == cached.offsets[cursor] {
                            table.live = cached.offsets[i];
                        } else {
                            for (row, &entity) in entities.iter().enumerate().take(i).skip(cursor) {
                                let order = table.live;
                                if cached.offsets[row] != cached.offsets[row + 1] {
                                    let slot =
                                        table.slots[&InstanceKey(entity, Variant::Authored, None)];
                                    table.draws[slot].order = table.live;
                                    table.mark_live(slot);
                                }
                                cached.offsets[row] = order;
                            }
                        }
                        cached.offsets[i] = table.live;
                        if i < entities.len() {
                            if visibility[i].get() {
                                if precompute && let Some(row) = prepared_rows[dirty_idx].take() {
                                    table.commit_precomputed_rigid_draw(
                                        world,
                                        entities[i],
                                        &row.mesh,
                                        row.transform,
                                        rigid_results[row.job_index],
                                    )?;
                                } else {
                                    cached.dynamic |= table.extract_mesh(
                                        world,
                                        entities[i],
                                        &meshes[i],
                                        &transforms[i],
                                    )?;
                                }
                            }
                            dirty_idx += 1;
                        }
                        cursor = i + 1;
                    }
                    Ok(())
                })();
                prepared_rows.clear();
                commit_result?;
            } else {
                cached.entities.clear();
                cached.entities.extend_from_slice(entities);
                // These inputs may depend on other entities or per-frame palettes.
                cached.dynamic = first.contains::<SkinnedMesh>()
                    || first.contains::<MeshSkin3d>()
                    || first.contains::<MorphWeights3d>()
                    || first.contains::<ModelMorphWeights>()
                    || first.contains::<Lightmap3d>()
                    || first.contains::<Lightmap3dSource>()
                    || (lightmaps && first.contains::<ChildOf>());
                cached.offsets.clear();
                cached.offsets.push(start);
                let precompute = entities.len() >= RIGID_EXTRACT_PAR_THRESHOLD;
                if precompute {
                    rigid_jobs.clear();
                    prepared_rows.clear();
                    prepared_rows.reserve(entities.len());
                    for (i, &entity_id) in entities.iter().enumerate() {
                        let prepared = if visibility[i].get() {
                            let entity = world.entity(entity_id);
                            if !entity.contains::<LodGroup3d>()
                                && let Some(mesh) =
                                    table.mesh_snapshots.resolve(world, &meshes[i].0)
                                && !has_deformation(&mesh)
                            {
                                let transform = presentation.map_or_else(
                                    || transforms[i].affine(),
                                    |poses| poses.resolve(entity_id, &transforms[i]),
                                );
                                let job_index = rigid_jobs.len();
                                rigid_jobs.push(RigidJob {
                                    transform,
                                    local_bounds: mesh.bounds(),
                                });
                                Some(PreparedRigidRow {
                                    mesh,
                                    transform,
                                    job_index,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        prepared_rows.push(prepared);
                    }
                    precompute_rigid_jobs(rigid_jobs, rigid_results, allow_parallel);
                }
                let commit_result: Result<(), &'static str> = (|| {
                    for (i, &entity) in entities.iter().enumerate() {
                        if visibility[i].get() {
                            if precompute && let Some(row) = prepared_rows[i].take() {
                                table.commit_precomputed_rigid_draw(
                                    world,
                                    entity,
                                    &row.mesh,
                                    row.transform,
                                    rigid_results[row.job_index],
                                )?;
                            } else {
                                cached.dynamic |= table.extract_mesh(
                                    world,
                                    entity,
                                    &meshes[i],
                                    &transforms[i],
                                )?;
                            }
                        }
                        cached.offsets.push(table.live);
                    }
                    Ok(())
                })();
                prepared_rows.clear();
                commit_result?;
            }
        }
        cache.retain(|_, cached| cached.seen);
        Ok(())
    }
}

impl InstanceTable {
    fn descriptor_changed(&mut self, world: &World, entity: Entity, order: usize) -> bool {
        let draw = &self.draws[self.order[order]];
        let old = self.materials.get(draw.material);
        let Some(base) = old
            .source
            .as_ref()
            .filter(|base| base.descriptor().custom_shader.is_some())
        else {
            return false;
        };
        let row = world.entity(entity);
        if row.contains::<ShaderMaterial3d>() {
            return false;
        }
        let shader = self.descriptor_shaders.resolve(
            world,
            row,
            Some(base),
            draw.material_id,
            &mut self.live_materials,
            &self.last_good,
        );
        let inputs = MaterialInputs::new(Some(base), shader);
        old.authored_generation() != shader.map(ShaderMaterial3d::material_gen)
            || MaterialRoute::new(
                &inputs,
                self.last_good
                    .get(&draw.material_id)
                    .map(ShaderMaterial3d::options),
            ) != draw.route
    }

    fn commit_precomputed_rigid_draw(
        &mut self,
        world: &World,
        id: Entity,
        mesh: &Arc<MeshAsset>,
        transform: Affine3A,
        precomputed: PrecomputedRigid,
    ) -> Result<(), &'static str> {
        const CAPACITY: &str = "3D draw buffer";
        #[cfg(test)]
        {
            self.mesh_calls += 1;
            self.extracted += 1;
        }
        let entity = world.entity(id);
        let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
        let request = DrawRequest::AUTHORED;
        let (host, base) = self.resolve_host(
            world,
            entity,
            None,
            (Variant::Authored, false),
            request.shadow,
            true,
        );
        let Host {
            route,
            unresolved_lightmap,
            teleport_generation,
            no_shadow_caster,
            shadow_mobility,
            no_shadow_receiver,
            no_decal_receiver,
            ..
        } = host;
        let lightmap = host.lightmap.clone();
        let appearance = DrawAppearance::new(
            entity
                .get::<MaterialInstanceData3d>()
                .map_or(Vec4::ZERO, |data| data.0),
            Vec4::ONE,
        );
        let key = InstanceKey(id, request.variant, None);
        let slot = self.slots.get(&key).copied();
        let previous = slot.map(|slot| &self.draws[slot]);
        let transform_changed = previous.is_none_or(|draw| draw.transform != transform)
            || slot.is_some_and(|slot| self.data[slot].translation_low() != Vec3::ZERO);
        let mesh_changed = previous.is_none_or(|draw| !Arc::ptr_eq(&draw.mesh.0, mesh));
        let geometry_changed = transform_changed || mesh_changed;
        let material_changed =
            previous.is_none_or(|draw| host.material != self.materials.get(draw.material).key);
        let mobility_changed = previous.is_none_or(|draw| draw.shadow_mobility != shadow_mobility);
        let was_static = previous.is_some_and(|old| self.is_static_shadow_caster(old));
        let becomes_static =
            self.is_static_candidate(&host, mesh, base.as_ref(), false, false, false);
        let draw_caster_edited = previous.is_none_or(|old| {
            old.no_shadow_caster != no_shadow_caster
                || mobility_changed
                || (!no_shadow_caster
                    && (transform_changed
                        || mesh_changed
                        || material_changed
                        || old.layers != layers
                        || old.route != route
                        || old.teleport_generation != teleport_generation))
        });
        self.caster_changed |= draw_caster_edited;
        self.static_caster_changed |= (was_static != becomes_static)
            || ((was_static || becomes_static) && draw_caster_edited);
        if self.live == self.order.len() {
            self.order.try_reserve(1).map_err(|_| CAPACITY)?;
        }
        let previous_data = slot.map(|slot| self.data[slot]);
        let data = if transform_changed {
            precomputed.data
        } else {
            previous_data
        };
        let Some(mut data) = data else { return Ok(()) };
        if host.material.detail.is_none()
            && let Some(layer) = entity.get::<DetailLayer3d>()
        {
            self.materials.report_detail(layer, host.detail_tier);
        }
        let order = self.live;
        if let Some(slot) = slot
            && self.draws[slot].route == route
            && !geometry_changed
            && !material_changed
        {
            let draw = &mut self.draws[slot];
            draw.teleport_generation = teleport_generation;
            draw.order = order;
            draw.lod_group = false;
            draw.dithered = false;
            draw.layers = layers;
            draw.no_shadow_caster = no_shadow_caster;
            draw.shadow_mobility = shadow_mobility;
            draw.no_decal_receiver = no_decal_receiver;
            draw.lightmap = lightmap;
            draw.unresolved_lightmap = unresolved_lightmap;
            draw.multi = None;
            let data = &mut self.data[slot];
            let fade = 0.0f32.to_bits();
            let flags = (data.flags & !(NO_SHADOW_RECEIVER | NO_DECAL_RECEIVER))
                | (u32::from(no_decal_receiver) * NO_DECAL_RECEIVER)
                | (u32::from(no_shadow_receiver) * NO_SHADOW_RECEIVER);
            if (data.flags, data.morph[3]) != (flags, fade) {
                (data.flags, data.morph[3]) = (flags, fade);
                self.dirty.insert(slot);
            }
            self.update_appearance(slot, appearance);
            self.mark_live(slot);
            return Ok(());
        }

        if let Some(previous) = previous_data {
            data.surface_index = previous.surface_index;
            data.lightmap_uv_rect = previous.lightmap_uv_rect;
            data.lightmap_meta = previous.lightmap_meta;
            data.shadowmask_lights = previous.shadowmask_lights;
            data.outline_color = previous.outline_color;
        }
        let mesh = MeshKey(Arc::clone(mesh));
        data.skin_offset = 0;
        data.skin_count = 0;
        data.morph = [0; 4];
        data.flags &= REFLECTED_TRANSFORM;
        let center = precomputed.center;
        let bounds = precomputed
            .world_bounds
            .and_then(|bounds| pad_vertex_bounds(bounds, route.padding));
        let (material, double_sided) = if material_changed {
            if let Some(slot) = slot {
                self.materials.release(self.draws[slot].material);
            }
            self.material_edits.try_reserve(1).map_err(|_| CAPACITY)?;
            self.material_edits.push((order, base));
            (0, false)
        } else {
            let material = self.draws[slot.expect("retained material")].material;
            (material, self.materials.get(material).double_sided)
        };
        data.morph[3] = 0.0f32.to_bits();
        let reflected =
            (data.flags & REFLECTED_TRANSFORM != 0) ^ (data.flags & REFLECTED_SKIN != 0);
        data.flags = (data.flags & !(NO_SHADOW_RECEIVER | NO_DECAL_RECEIVER | USES_SCENE_COLOR))
            | (u32::from(no_decal_receiver) * NO_DECAL_RECEIVER)
            | (u32::from(no_shadow_receiver) * NO_SHADOW_RECEIVER)
            | (u32::from(route.scene_color) * USES_SCENE_COLOR);
        let draw = Draw {
            material_id: host.material_id,
            entity: id,
            teleport_generation,
            variant: request.variant,
            lod_group: false,
            dithered: false,
            order,
            mesh,
            material,
            bounds,
            center,
            reflected,
            double_sided,
            route,
            layers,
            no_shadow_caster,
            shadow_mobility,
            no_decal_receiver,
            transform,
            lightmap,
            unresolved_lightmap,
            multi: None,
            uncertain_winding: false,
        };
        let slot = if let Some(slot) = slot {
            self.draws[slot] = draw;
            self.update_appearance(slot, appearance);
            if bytemuck::bytes_of(&self.data[slot]) != bytemuck::bytes_of(&data) {
                self.data[slot] = data;
                self.dirty.insert(slot);
            }
            slot
        } else {
            self.draws.try_reserve(1).map_err(|_| CAPACITY)?;
            self.appearances.try_reserve(1).map_err(|_| CAPACITY)?;
            self.data.try_reserve(1).map_err(|_| CAPACITY)?;
            self.slots.try_reserve(1).map_err(|_| CAPACITY)?;
            let slot = self.draws.len();
            self.slots.insert(key, slot);
            self.draws.push(draw);
            self.data.push(data);
            self.appearances.push(appearance);
            self.dirty_appearances.push(slot);
            self.dirty.insert(slot);
            slot
        };
        self.mark_live(slot);
        Ok(())
    }

    fn extract_mesh(
        &mut self,
        world: &World,
        id: Entity,
        mesh: &Mesh3d,
        transform: &GlobalTransform,
    ) -> Result<bool, &'static str> {
        #[cfg(test)]
        {
            self.mesh_calls += 1;
        }
        let entity = world.entity(id);
        if !entity.contains::<LodGroup3d>()
            && let Some(mesh) = self.mesh_snapshots.resolve(world, &mesh.0)
        {
            self.extract_draw(
                world,
                DrawSource {
                    entity,
                    mesh: &mesh,
                    transform: world
                        .get_resource::<CameraPresentationPoses>()
                        .map_or_else(|| transform.affine(), |poses| poses.resolve(id, transform)),
                    layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
                    request: DrawRequest::AUTHORED,
                    lod_group: false,
                    override_material: None,
                    multi: None,
                },
            )?;
            return Ok(has_deformation(&mesh));
        }
        Ok(false)
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use nara_asset::model::{MeshAsset, MeshAttributes};
    use nara_core::Quat;
    use nara_ecs::Schedule;
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    fn unit_mesh() -> Arc<MeshAsset> {
        Arc::new(
            MeshAsset::new(
                vec![
                    Vec3::new(-0.5, -0.5, 0.0),
                    Vec3::new(0.5, -0.5, 0.0),
                    Vec3::new(0.0, 0.5, 0.0),
                ],
                vec![0, 1, 2],
                MeshAttributes::default(),
            )
            .unwrap(),
        )
    }

    fn propagate(world: &mut World) {
        register_spatial(world);
        let mut sched = Schedule::default();
        sched.add_systems(propagate_spatial);
        sched.run(world);
    }

    fn assert_tables_byte_identical(a: &InstanceTable, b: &InstanceTable) {
        assert_eq!(a.order, b.order);
        assert_eq!(a.draws.len(), b.draws.len());
        assert_eq!(a.dirty, b.dirty);
        assert_eq!(a.dirty_appearances, b.dirty_appearances);
        assert_eq!(a.mesh_calls, b.mesh_calls);
        assert_eq!(a.extracted, b.extracted);
        assert_eq!(
            bytemuck::cast_slice::<DrawData, u8>(&a.data),
            bytemuck::cast_slice::<DrawData, u8>(&b.data)
        );
        assert_eq!(
            bytemuck::cast_slice::<DrawAppearance, u8>(&a.appearances),
            bytemuck::cast_slice::<DrawAppearance, u8>(&b.appearances)
        );
        for (lhs, rhs) in a.draws.iter().zip(&b.draws) {
            assert_eq!(lhs.entity, rhs.entity);
            assert_eq!(lhs.order, rhs.order);
            assert_eq!(lhs.material, rhs.material);
            assert_eq!(lhs.reflected, rhs.reflected);
            assert_eq!(lhs.double_sided, rhs.double_sided);
            assert_eq!(lhs.no_shadow_caster, rhs.no_shadow_caster);
            assert_eq!(
                lhs.center.to_array().map(f32::to_bits),
                rhs.center.to_array().map(f32::to_bits)
            );
            assert_eq!(
                lhs.bounds.map(|b| (
                    b.min().to_array().map(f32::to_bits),
                    b.max().to_array().map(f32::to_bits)
                )),
                rhs.bounds.map(|b| (
                    b.min().to_array().map(f32::to_bits),
                    b.max().to_array().map(f32::to_bits)
                ))
            );
        }
    }

    #[test]
    fn extract_static_meshes_parallel_is_byte_identical_to_sequential_across_lifecycle() {
        let mut world = World::new();
        let mesh = unit_mesh();
        let entities: Vec<_> = (0..2_048usize)
            .map(|i| {
                let scale = if i % 97 == 0 {
                    Vec3::ZERO
                } else if i % 13 == 0 {
                    Vec3::new(-1.0, 1.5, 1.0)
                } else {
                    Vec3::splat(1.0 + (i % 5) as f32 * 0.25)
                };
                let t =
                    Transform::from_xyz((i % 64) as f32 * 2.0, (i / 64) as f32, -((i % 31) as f32))
                        .with_rotation(Quat::from_rotation_y((i as f32) * 0.03))
                        .with_scale(scale);
                let entity = world.spawn((Mesh3d::from_mesh(Arc::clone(&mesh)), t)).id();
                if i % 29 == 0 {
                    world.entity_mut(entity).insert(InheritedVisibility::HIDDEN);
                }
                entity
            })
            .collect();
        propagate(&mut world);
        // Re-apply explicit hidden flags on every 29th entity after propagation.
        for (i, &e) in entities.iter().enumerate() {
            if i % 29 == 0 {
                world.entity_mut(e).insert(InheritedVisibility::HIDDEN);
            }
        }

        let mut seq = InstanceTable::default();
        seq.meshes.force_sequential = true;
        let mut par = InstanceTable::default();

        // Pass 1: Cold table build (> RIGID_EXTRACT_PAR_THRESHOLD).
        seq.begin_extraction();
        par.begin_extraction();
        let t0 = std::time::Instant::now();
        assert!(seq.sync(&world, &LodViews::default()));
        let seq_cold = t0.elapsed();
        let t1 = std::time::Instant::now();
        assert!(par.sync(&world, &LodViews::default()));
        let par_cold = t1.elapsed();
        assert_tables_byte_identical(&seq, &par);
        seq.dirty.clear();
        par.dirty.clear();
        seq.dirty_appearances.clear();
        par.dirty_appearances.clear();

        // Pass 2: Incremental update moving 1,024 meshes, toggling visibility and singular scales.
        for (i, &e) in entities.iter().enumerate().take(1_024) {
            let mut t = world.get_mut::<Transform>(e).unwrap();
            t.translation.x += 5.5;
            if i == 0 {
                t.scale = Vec3::ONE; // recover from singular zero scale
            }
            if i == 5 {
                t.scale = Vec3::ZERO; // become singular
            }
        }
        propagate(&mut world);
        world
            .entity_mut(entities[29])
            .insert(InheritedVisibility::VISIBLE);
        world
            .entity_mut(entities[3])
            .insert(InheritedVisibility::HIDDEN);

        let rev_seq_before = seq.caster_revision;
        let rev_par_before = par.caster_revision;
        seq.begin_extraction();
        par.begin_extraction();
        let t2 = std::time::Instant::now();
        assert!(seq.sync(&world, &LodViews::default()));
        let seq_inc = t2.elapsed();
        let t3 = std::time::Instant::now();
        assert!(par.sync(&world, &LodViews::default()));
        let par_inc = t3.elapsed();
        assert_tables_byte_identical(&seq, &par);
        eprintln!(
            "static_meshes_parity(2048): cold seq={seq_cold:?} par={par_cold:?}; dirty_1024 seq={seq_inc:?} par={par_inc:?}"
        );
        assert_ne!(seq.caster_revision, rev_seq_before);
        assert_ne!(par.caster_revision, rev_par_before);
        seq.dirty.clear();
        par.dirty.clear();
        seq.dirty_appearances.clear();
        par.dirty_appearances.clear();

        // Pass 3: Despawn a slice of entities so table membership changes and compaction triggers.
        for &e in &entities[100..200] {
            world.despawn(e);
        }
        seq.begin_extraction();
        par.begin_extraction();
        assert!(seq.sync(&world, &LodViews::default()));
        assert!(par.sync(&world, &LodViews::default()));
        assert_tables_byte_identical(&seq, &par);
    }

    #[test]
    fn parallel_static_mesh_threshold_updates_static_caster_revision() {
        let mut world = World::new();
        let mesh = unit_mesh();
        let entities: Vec<_> = (0..300usize)
            .map(|i| {
                world
                    .spawn((
                        Mesh3d::from_mesh(Arc::clone(&mesh)),
                        Transform::from_xyz((i % 20) as f32 * 2.0, 0.0, -((i / 20) as f32) * 2.0),
                    ))
                    .id()
            })
            .collect();
        propagate(&mut world);

        let mut table = InstanceTable::default();
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        let rev0 = table.static_caster_revision;
        assert!(rev0 > 0);

        // Unchanged second pass must NOT bump static_caster_revision.
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        assert_eq!(table.static_caster_revision, rev0);

        // Moving one static caster in the >=256 parallel precompute table MUST bump static_caster_revision.
        world
            .get_mut::<Transform>(entities[150])
            .unwrap()
            .translation
            .x += 1.25;
        propagate(&mut world);
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        let rev1 = table.static_caster_revision;
        assert!(
            rev1 > rev0,
            "moving a static caster above RIGID_EXTRACT_PAR_THRESHOLD must bump static_caster_revision"
        );

        // Switching mobility from Static -> Dynamic MUST bump static_caster_revision.
        world
            .entity_mut(entities[150])
            .insert(crate::ShadowMobility3d::Dynamic);
        table.begin_extraction();
        assert!(table.sync(&world, &LodViews::default()));
        let rev2 = table.static_caster_revision;
        assert!(
            rev2 > rev1,
            "changing shadow mobility above RIGID_EXTRACT_PAR_THRESHOLD must bump static_caster_revision"
        );
    }
}
