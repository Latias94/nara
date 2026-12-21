use super::*;
use nara_asset::{AssetProductRef, AssetVersion};
use nara_ecs::{Component, QueryState, With, bevy_ecs::change_detection::ContiguousRef};
use nara_render_data::{Lightmap3d, Lightmap3dSource, StandardMaterial3d};
use nara_scene::spatial::{ChildOf, WorldOriginOffset3d};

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

#[derive(Default)]
pub(super) struct StaticMeshes {
    query: Option<QueryState<MeshQuery>>,
    tables: HashMap<u32, CachedTable>,
    outline: Column<Outline3d>,
    meshes: Store,
    materials: Store,
    origin: Option<WorldOriginOffset3d>,
    presentation: bool,
    lightmaps: bool,
    material: Column<StandardMaterial>,
    surface: Column<StandardMaterial3d>,
    overrides: Column<nara_render_data::MaterialParameterOverrides>,
    detail: Column<DetailLayer3d>,
    detail_images: Option<AssetSlotRevision>,
    shader: Column<Material3d>,
    instance: Column<MaterialInstanceData3d>,
    layers: Column<RenderLayers>,
    teleport: Column<nara_app::SpatialDiscontinuity>,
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
            ..
        } = self;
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
            | self.materials.changed::<Material3dAsset>(world, inspect);
        let revision = store_revision::<nara_asset::image::ImageAsset>(world);
        let refresh_detail = inspect || self.detail_images != revision;
        self.detail_images = revision;
        let origin = world.get_resource::<WorldOriginOffset3d>().copied();
        let presentation = world.get_resource::<CameraPresentationPoses3d>();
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
                && collect_changes(&mut self.material, world, since, now, cache)
                && collect_changes(&mut self.surface, world, since, now, cache)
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
                    old.authored_generation() != shader.map(Material3d::material_gen)
                        || MaterialRoute::new(&inputs, table.last_good.get(&entity).copied()) != draw.route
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
                let mut cursor = 0;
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
                    if i < entities.len() && visibility[i].get() {
                        cached.dynamic |=
                            table.extract_mesh(world, entities[i], &meshes[i], &transforms[i])?;
                    }
                    cursor = i + 1;
                }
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
                for (i, &entity) in entities.iter().enumerate() {
                    if visibility[i].get() {
                        cached.dynamic |=
                            table.extract_mesh(world, entity, &meshes[i], &transforms[i])?;
                    }
                    cached.offsets.push(table.live);
                }
            }
        }
        cache.retain(|_, cached| cached.seen);
        Ok(())
    }
}

impl InstanceTable {
    fn extract_mesh(
        &mut self,
        world: &World,
        id: Entity,
        mesh: &Mesh3d,
        transform: &GlobalTransform,
    ) -> Result<bool, &'static str> {
        #[cfg(any(test, feature = "test-support"))]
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
                        .get_resource::<CameraPresentationPoses3d>()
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
