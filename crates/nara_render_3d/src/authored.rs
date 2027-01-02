use std::collections::BTreeSet;

use nara_app::{App, PluginError};
use nara_asset::{
    Asset, AssetProductRef, AssetResolver, AssetServer, AssetSlot, image::ImageAsset,
};
use nara_ecs::{
    Changed, Component, Entity, Local, Query, RemovedComponents, World,
    bevy_ecs::query::{Or, QueryState, With},
    bevy_ecs::system::SystemState,
};
use nara_render_data_3d::render_assets3d::image_slot;
use nara_scene::{
    components::{
        EnvironmentMapSource, Fog3dSource, ModelScene3dSource, ReflectionProbe3dSource,
        SceneAssetLinks, SkyboxSource,
    },
    register_scene_dependency_kinds,
};

use crate::{
    DetailLayer3d, EnvironmentMap, Fog3d, LightCookie3d, Mesh3d, MultiMesh3d, ProceduralSky,
    ReflectionProbe3d, Skybox, StandardMaterial,
};

pub(super) fn register_dependency_kinds(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_kinds(app, SkyboxSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, EnvironmentMapSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ReflectionProbe3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Mesh3d::visit_asset_links)?;
    register_scene_dependency_kinds(app, StandardMaterial::visit_asset_links)?;
    register_scene_dependency_kinds(app, ModelScene3dSource::visit_asset_links)
}

#[derive(Component)]
struct Hydrated<S: Component, R: Send + Sync + 'static> {
    source: S,
    revision: R,
    owns_component: bool,
}

type SyncSourceQuery<S, R> = QueryState<
    (Entity, Option<&'static S>, Option<&'static Hydrated<S, R>>),
    Or<(With<S>, With<Hydrated<S, R>>)>,
>;

struct HydrateQueries {
    world_id: nara_ecs::bevy_ecs::world::WorldId,
    fog: SyncSourceQuery<Fog3dSource, ()>,
    skybox_source: SyncSourceQuery<SkyboxSource, ()>,
    env_source: QueryState<&'static EnvironmentMapSource>,
    probe_source: QueryState<&'static ReflectionProbe3dSource>,
    cookie: QueryState<&'static LightCookie3d>,
    env: QueryState<&'static EnvironmentMap>,
    probe: QueryState<&'static ReflectionProbe3d>,
    skybox: QueryState<&'static Skybox>,
}

impl HydrateQueries {
    fn new(world: &mut World) -> Self {
        Self {
            world_id: world.id(),
            fog: world.query_filtered(),
            skybox_source: world.query_filtered(),
            env_source: world.query(),
            probe_source: world.query(),
            cookie: world.query(),
            env: world.query(),
            probe: world.query(),
            skybox: world.query(),
        }
    }
}

#[derive(Default)]
pub(crate) struct HydrateState {
    queries: Option<HydrateQueries>,
    environments: Vec<AssetSlot<ImageAsset>>,
    seen: BTreeSet<AssetProductRef>,
}

pub(crate) fn hydrate(world: &mut World, mut state: Local<HydrateState>) {
    let state = &mut *state;
    let queries = match &mut state.queries {
        Some(queries) if queries.world_id == world.id() => queries,
        slot => slot.insert(HydrateQueries::new(world)),
    };
    sync_source(
        world,
        &mut queries.fog,
        |_, _| (),
        |source, (), _| Fog3d::from_source(source),
    );
    sync_source(
        world,
        &mut queries.skybox_source,
        |_, _| (),
        |source: &SkyboxSource, (), _| {
            Some(Skybox {
                color: source.color,
                image: source.image.map(Into::into),
                procedural: source.gradient.then_some(ProceduralSky {
                    zenith: source.zenith,
                    horizon: source.horizon,
                    ground: source.ground,
                }),
            })
        },
    );
    state.environments.clear();
    state.environments.extend(
        queries
            .env_source
            .iter(world)
            .map(|source| AssetSlot::Product(source.image)),
    );
    state.environments.extend(
        queries
            .probe_source
            .iter(world)
            .map(|source| AssetSlot::Product(source.image)),
    );
    state.environments.extend(
        queries
            .cookie
            .iter(world)
            .filter_map(|cookie| cookie.texture.clone()),
    );
    state.environments.extend(
        queries
            .env
            .iter(world)
            .filter_map(|map| map.image_slot().cloned()),
    );
    state.environments.extend(
        queries
            .probe
            .iter(world)
            .filter_map(|probe| probe.environment.as_ref()?.image_slot().cloned()),
    );
    state.environments.extend(
        queries
            .skybox
            .iter(world)
            .filter_map(|sky| image_slot(sky.image.as_ref()?)),
    );
    request_slots(world, &mut state.environments, &mut state.seen);
}

type Dirty = Or<(
    Changed<Mesh3d>,
    Changed<StandardMaterial>,
    Changed<DetailLayer3d>,
    Changed<MultiMesh3d>,
    Changed<crate::ShaderMaterial3d>,
)>;
type Removed<T> = RemovedComponents<'static, 'static, T>;
type AuthoredChanges = SystemState<(
    Query<'static, 'static, Entity, Dirty>,
    Removed<Mesh3d>,
    Removed<StandardMaterial>,
    Removed<DetailLayer3d>,
    Removed<MultiMesh3d>,
    Removed<crate::ShaderMaterial3d>,
)>;

pub(super) fn request_mesh_products(
    world: &mut World,
    changes: &mut AuthoredChanges,
    mut prep: Local<
        nara_render_data_3d::render_assets3d::RenderAssetRequests3d<crate::Shader3dAsset>,
    >,
) {
    prep.begin(world);
    let (changed, mut meshes, mut materials, mut details, mut batches, mut shaders) =
        changes.get(world).expect("component change readers");
    prep.dirty.extend(changed.iter());
    prep.dirty.extend(meshes.read());
    prep.dirty.extend(materials.read());
    prep.dirty.extend(details.read());
    prep.dirty.extend(batches.read());
    prep.dirty.extend(shaders.read());
    let mut dirty = std::mem::take(&mut prep.dirty);
    let mut visited = 0;
    for entity in dirty.drain() {
        prep.remove(entity);
        let Ok(row) = world.get_entity(entity) else {
            continue;
        };
        visited += 1;
        let mesh = row.get::<Mesh3d>().map(|mesh| mesh.0.clone());
        let material = row
            .get::<StandardMaterial>()
            .map(|material| material.0.clone());
        let batch = row.get::<MultiMesh3d>().map(|batch| {
            (
                std::iter::once(batch.mesh.clone())
                    .chain(batch.lods.iter().map(|lod| lod.mesh.clone()))
                    .chain(batch.shadow_proxy.clone())
                    .collect::<Vec<_>>(),
                batch.material.clone(),
                batch
                    .lods
                    .iter()
                    .filter_map(|lod| lod.material.as_ref())
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        });
        let images = row
            .get::<crate::ShaderMaterial3d>()
            .into_iter()
            .flat_map(crate::ShaderMaterial3d::textures)
            .chain(
                row.get::<DetailLayer3d>()
                    .into_iter()
                    .flat_map(DetailLayer3d::textures)
                    .map(|(_, texture)| texture),
            )
            .filter_map(image_slot)
            .collect::<Vec<_>>();
        if let Some(slot) = mesh {
            prep.mesh(world, entity, &slot);
        }
        let allow_host_shader = world.get::<crate::ShaderMaterial3d>(entity).is_none();
        if let Some(slot) = material {
            request_material(&mut prep, world, entity, &slot, allow_host_shader);
        }
        if let Some((slots, host_material, lod_materials)) = batch {
            for slot in slots {
                prep.mesh(world, entity, &slot);
            }
            if let Some(slot) = host_material {
                request_material(&mut prep, world, entity, &slot, allow_host_shader);
            }
            // Per-LOD materials are not overridden by an ECS ShaderMaterial3d on LOD0.
            for slot in lod_materials {
                request_material(&mut prep, world, entity, &slot, true);
            }
        }
        for slot in images {
            prep.image(world, entity, &slot);
        }
    }
    prep.dirty = dirty;
    let mut stats = world.get_resource_or_init::<crate::Render3dPrepStats>();
    stats.authored_entities_visited = visited;
    stats.authored_unique_products_requested = prep.finish();
}

pub(super) fn request_material(
    prep: &mut nara_render_data_3d::render_assets3d::RenderAssetRequests3d<crate::Shader3dAsset>,
    world: &mut World,
    entity: Entity,
    slot: &AssetSlot<nara_asset::model::Material3dAsset>,
    allow_shader: bool,
) {
    prep.material(world, entity, slot);
    if allow_shader
        && let Some(product) =
            nara_render_data_3d::render_assets3d::material_custom_shader(world, slot)
    {
        prep.shader_product(world, entity, product);
    }
}

fn request_slots<T: Asset>(
    world: &mut World,
    slots: &mut Vec<AssetSlot<T>>,
    seen: &mut BTreeSet<AssetProductRef>,
) {
    seen.clear();
    for slot in slots.drain(..) {
        if let Some(product) = world
            .get_resource::<AssetServer>()
            .and_then(|server| AssetResolver::product_reference(&slot, server))
            && seen.insert(product)
        {
            let _ = AssetResolver::request(world, &slot);
        }
    }
}

fn sync_source<S, T, R>(
    world: &mut World,
    query: &mut SyncSourceQuery<S, R>,
    revision: impl Fn(&World, Entity) -> R,
    bind: impl Fn(&S, R, Option<&T>) -> Option<T>,
) where
    S: Component + Clone + PartialEq,
    T: Component + PartialEq,
    R: Copy + PartialEq + Send + Sync + 'static,
{
    let mut changes = Vec::new();
    for (entity, source, applied) in query.iter(world) {
        let owned = applied.is_some_and(|state| state.owns_component);
        let Some(source) = source else {
            changes.push((entity, None, owned));
            continue;
        };
        let revision = revision(world, entity);
        if applied.is_some_and(|state| state.source == *source && state.revision == revision) {
            continue;
        }
        changes.push((entity, Some((source.clone(), revision)), owned));
    }
    for (entity, change, owned) in changes {
        let mut entity = world.entity_mut(entity);
        let Some((source, revision)) = change else {
            entity.remove::<Hydrated<S, R>>();
            if owned {
                entity.remove::<T>();
            }
            continue;
        };
        let live = entity.get::<T>();
        let value = bind(&source, revision, live);
        let owns_component = value.is_some() && (owned || live.is_none());
        match value {
            Some(value) if live != Some(&value) => {
                entity.insert(value);
            }
            None if owned => {
                entity.remove::<T>();
            }
            _ => {}
        }
        entity.insert(Hydrated {
            source,
            revision,
            owns_component,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Color;
    use nara_ecs::bevy_ecs::schedule::Schedule;

    #[test]
    fn hydrate_reuses_cached_queries_across_updates_and_removals() {
        let mut world = World::new();
        let mut schedule = Schedule::default();
        schedule.add_systems(hydrate);

        let fog_entity = world
            .spawn(Fog3dSource {
                mode: "linear".into(),
                color: Color::rgb(0.2, 0.3, 0.4),
                start: 1.0,
                end: 10.0,
                ..Default::default()
            })
            .id();
        let sky_entity = world
            .spawn(SkyboxSource {
                color: Color::rgb(0.1, 0.2, 0.5),
                ..Default::default()
            })
            .id();

        schedule.run(&mut world);
        assert!(world.get::<Fog3d>(fog_entity).is_some());
        assert_eq!(
            world.get::<Skybox>(sky_entity).unwrap().color,
            Color::rgb(0.1, 0.2, 0.5)
        );

        // Mutate and run again through cached queries.
        world.get_mut::<SkyboxSource>(sky_entity).unwrap().color = Color::WHITE;
        schedule.run(&mut world);
        assert_eq!(world.get::<Skybox>(sky_entity).unwrap().color, Color::WHITE);

        // Removing the source removes the owned hydrated component.
        world.entity_mut(fog_entity).remove::<Fog3dSource>();
        schedule.run(&mut world);
        assert!(world.get::<Fog3d>(fog_entity).is_none());
    }
}
