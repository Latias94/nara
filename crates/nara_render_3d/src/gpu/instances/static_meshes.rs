use super::*;
use nara_asset::{AssetServer, AssetStates, Assets, image::ImageAsset};
use nara_ecs::{
    Component, DetectChanges, QueryState, With,
    bevy_ecs::change_detection::{ContiguousRef, MAX_CHANGE_AGE},
};
use nara_scene::spatial::{ChildOf, WorldOriginOffset3d};

type MeshQuery = (
    Entity,
    Ref<'static, Mesh3d>,
    &'static GlobalTransform3d,
    Ref<'static, InheritedVisibility>,
);
type Column<T> = Option<QueryState<(Entity, Ref<'static, T>), With<Mesh3d>>>;

// Include the extraction tick itself. A caller with direct World access can mutate
// components between two extractions without advancing the clock.
fn changed(ticks: &[Tick], since: Tick, now: Tick) -> bool {
    ticks
        .iter()
        .any(|&tick| tick == since || tick.is_newer_than(since, now))
}

// Split optional columns into independent queries so an unregistered component does
// not prevent query initialization in a standalone world.
fn collect_changes<T: Component>(
    column: &mut Column<T>,
    world: &World,
    since: Tick,
    now: Tick,
    dirty: &mut HashSet<u32>,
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
        if changed(ticks.changed(), since, now) {
            dirty.insert(world.entity(entities[0]).location().table_id.as_u32());
        }
    }
    true
}

#[derive(Default)]
struct CachedTable {
    entities: Vec<Entity>,
    order: Range<usize>,
    dynamic: bool,
    seen: bool,
}

#[derive(Default)]
pub(super) struct StaticMeshes {
    query: Option<QueryState<MeshQuery>>,
    tables: HashMap<u32, CachedTable>,
    dirty: HashSet<u32>,
    assets: [Option<Tick>; 5],
    origin: Option<WorldOriginOffset3d>,
    lightmaps: bool,
    material: Column<StandardMaterial>,
    layers: Column<RenderLayers>,
    teleport: Column<nara_app::SpatialDiscontinuity>,
}

impl StaticMeshes {
    pub(super) fn extract(
        &mut self,
        world: &World,
        since: Option<Tick>,
        table: &mut InstanceTable,
    ) -> Result<(), &'static str> {
        if self.query.is_none() {
            self.query = QueryState::try_new(world);
        }
        let Some(query) = &mut self.query else {
            return Ok(());
        };
        let Ok(tables) = query.contiguous_iter(world) else {
            // A sparse disabling filter requires archetype iteration.
            self.tables.clear();
            for (id, mesh, transform, visibility) in query.iter(world) {
                if visibility.get() {
                    table.extract_mesh(world, id, &mesh, transform)?;
                }
            }
            return Ok(());
        };
        let now = world.read_change_tick();
        let assets = [
            world
                .get_resource_ref::<AssetServer>()
                .map(|r| r.last_changed()),
            world
                .get_resource_ref::<AssetStates>()
                .map(|r| r.last_changed()),
            world
                .get_resource_ref::<Assets<MeshAsset>>()
                .map(|r| r.last_changed()),
            world
                .get_resource_ref::<Assets<Material3dAsset>>()
                .map(|r| r.last_changed()),
            world
                .get_resource_ref::<Assets<ImageAsset>>()
                .map(|r| r.last_changed()),
        ];
        let origin = world.get_resource::<WorldOriginOffset3d>().copied();
        let lightmaps = has_lightmaps(world);
        self.dirty.clear();
        let since = since.filter(|&since| {
            now.get().wrapping_sub(since.get()) < MAX_CHANGE_AGE
                && self.lightmaps == lightmaps
                && self.assets == assets
                && self.origin == origin
                && !assets.iter().flatten().any(|&t| t == since)
                && collect_changes(&mut self.material, world, since, now, &mut self.dirty)
                && collect_changes(&mut self.layers, world, since, now, &mut self.dirty)
                && collect_changes(&mut self.teleport, world, since, now, &mut self.dirty)
        });
        self.assets = assets;
        self.origin = origin;
        self.lightmaps = lightmaps;
        let global = world
            .component_id::<GlobalTransform3d>()
            .expect("registered mesh query");
        for cached in self.tables.values_mut() {
            cached.seen = false;
        }
        for (entities, meshes, transforms, visibility) in tables {
            let first = world.entity(entities[0]);
            let id = first.location().table_id;
            let cached = self.tables.entry(id.as_u32()).or_default();
            cached.seen = true;
            let (meshes, mesh_ticks) = ContiguousRef::split(meshes);
            let (visibility, visibility_ticks) = ContiguousRef::split(visibility);
            // Dense marker additions/removals move the entity to another table. Compare
            // the exact ordered membership even if the new table has the same length.
            if let Some(since) = since
                && !cached.dynamic
                && !self.dirty.contains(&id.as_u32())
                && cached.order.start == table.live
                && cached.entities == entities
                && world.storages().tables[id]
                    .get_summary_tick(global)
                    .is_some_and(|summary| {
                        let tick = summary.get();
                        tick != since && !tick.is_newer_than(since, now)
                    })
                && !changed(mesh_ticks.changed(), since, now)
                && !changed(visibility_ticks.changed(), since, now)
            {
                table.live = cached.order.end;
                continue;
            }
            cached.entities.clear();
            cached.entities.extend_from_slice(entities);
            let start = table.live;
            // These inputs may depend on other entities, shader admission or per-frame palettes.
            cached.dynamic = first.contains::<Material3d>()
                || first.contains::<MaterialInstanceData3d>()
                || first.contains::<SkinnedMesh>()
                || first.contains::<MeshSkin3d>()
                || first.contains::<MorphWeights3d>()
                || first.contains::<ModelMorphWeights>()
                || first.contains::<crate::Lightmap3d>()
                || first.contains::<crate::Lightmap3dSource>()
                || (lightmaps && first.contains::<ChildOf>());
            for (i, &entity) in entities.iter().enumerate() {
                if visibility[i].get() {
                    cached.dynamic |=
                        table.extract_mesh(world, entity, &meshes[i], &transforms[i])?;
                }
            }
            cached.order = start..table.live;
        }
        self.tables.retain(|_, cached| cached.seen);
        Ok(())
    }
}

impl InstanceTable {
    fn extract_mesh(
        &mut self,
        world: &World,
        id: Entity,
        mesh: &Mesh3d,
        transform: &GlobalTransform3d,
    ) -> Result<bool, &'static str> {
        let entity = world.entity(id);
        if !entity.contains::<LodGroup3d>()
            && let Some(mesh) = self.mesh_snapshots.resolve(world, &mesh.0)
        {
            self.extract_draw(
                world,
                DrawSource {
                    entity,
                    mesh: &mesh,
                    transform: transform.affine(),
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
