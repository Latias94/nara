use std::collections::BTreeSet;

use nara_app::{App, PluginError};
use nara_asset::{Asset, AssetResolver, AssetServer, AssetSlot, TextureRef, image::ImageAsset};
use nara_ecs::{
    Changed, Component, Entity, Local, Query, RemovedComponents, World,
    bevy_ecs::query::{Or, With},
    bevy_ecs::system::SystemState,
};
use nara_scene::{
    components::{
        Camera3dSource, EnvironmentMapSource, ModelScene3dSource, Projection3dSource,
        ReflectionProbe3dSource, SceneAssetLinks, SkyboxSource,
    },
    register_scene_dependency_kinds,
};

use crate::{
    Camera3d, DetailLayer3d, EnvironmentMap, Fog3d, LightCookie3d, Mesh3d, MsaaSamples,
    MultiMesh3d, ProceduralSky, Projection3d, ReflectionProbe3d, Skybox, StandardMaterial,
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

pub(crate) fn hydrate(world: &mut World) {
    hydrate_cameras(world);
    sync_source(world, |_, _| (), |source, (), _| Fog3d::from_source(source));
    sync_source(
        world,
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
    let mut environments: Vec<AssetSlot<ImageAsset>> = world
        .query::<&EnvironmentMapSource>()
        .iter(world)
        .map(|source| AssetSlot::Product(source.image))
        .collect();
    environments.extend(
        world
            .query::<&ReflectionProbe3dSource>()
            .iter(world)
            .map(|source| AssetSlot::Product(source.image)),
    );
    environments.extend(
        world
            .query::<&LightCookie3d>()
            .iter(world)
            .filter_map(|cookie| cookie.texture.clone()),
    );
    environments.extend(
        world
            .query::<&EnvironmentMap>()
            .iter(world)
            .filter_map(|map| map.image_slot().cloned()),
    );
    environments.extend(
        world
            .query::<&ReflectionProbe3d>()
            .iter(world)
            .filter_map(|probe| probe.environment.as_ref()?.image_slot().cloned()),
    );
    environments.extend(
        world
            .query::<&Skybox>()
            .iter(world)
            .filter_map(|sky| image_slot(sky.image.as_ref()?)),
    );
    request_slots(world, environments);
}

type Dirty = Or<(
    Changed<Mesh3d>,
    Changed<StandardMaterial>,
    Changed<DetailLayer3d>,
    Changed<MultiMesh3d>,
    Changed<crate::Material3d>,
)>;
type Removed<T> = RemovedComponents<'static, 'static, T>;
type AuthoredChanges = SystemState<(
    Query<'static, 'static, Entity, Dirty>,
    Removed<Mesh3d>,
    Removed<StandardMaterial>,
    Removed<DetailLayer3d>,
    Removed<MultiMesh3d>,
    Removed<crate::Material3d>,
)>;

pub(super) fn request_mesh_products(
    world: &mut World,
    changes: &mut AuthoredChanges,
    mut prep: Local<crate::prep::Prep>,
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
            )
        });
        let images = row
            .get::<crate::Material3d>()
            .into_iter()
            .flat_map(crate::Material3d::textures)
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
        if let Some(slot) = material {
            prep.material(world, entity, &slot);
        }
        if let Some((slots, material)) = batch {
            for slot in slots {
                prep.mesh(world, entity, &slot);
            }
            if let Some(slot) = material {
                prep.material(world, entity, &slot);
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

pub(crate) fn image_slot(texture: &TextureRef) -> Option<AssetSlot<ImageAsset>> {
    match texture {
        TextureRef::Image(slot) => Some(slot.clone()),
        TextureRef::RenderTarget(_) => None,
    }
}

fn request_slots<T: Asset>(world: &mut World, slots: Vec<AssetSlot<T>>) {
    let mut seen = BTreeSet::new();
    for slot in slots {
        if let Some(product) = world
            .get_resource::<AssetServer>()
            .and_then(|server| AssetResolver::product_reference(&slot, server))
            && seen.insert(product)
        {
            let _ = AssetResolver::request(world, &slot);
        }
    }
}

fn hydrate_cameras(world: &mut World) {
    sync_source(
        world,
        |world, entity| world.get::<Projection3dSource>(entity).copied(),
        |source: &Camera3dSource, projection, live: Option<&Camera3d>| {
            source.validate().ok()?;
            let projection = projection.unwrap_or_default();
            projection.validate().ok()?;
            let projection = match projection.orthographic_height {
                Some(viewport_height) => Projection3d::Orthographic {
                    viewport_height,
                    near: projection.near,
                    far: projection.far.unwrap_or(1_000.0),
                },
                None => Projection3d::Perspective {
                    fov_y: projection.fov_y,
                    near: projection.near,
                    far: projection.far,
                },
            };
            Some(Camera3d {
                enabled: source.enabled,
                order: source.order,
                clear_color: source.clear_color,
                aspect_ratio: source.aspect_ratio,
                msaa: if source.msaa_4x {
                    MsaaSamples::X4
                } else {
                    MsaaSamples::Off
                },
                projection,
                ..live.copied().unwrap_or_default()
            })
        },
    );
}

fn sync_source<S, T, R>(
    world: &mut World,
    revision: impl Fn(&World, Entity) -> R,
    bind: impl Fn(&S, R, Option<&T>) -> Option<T>,
) where
    S: Component + Clone + PartialEq,
    T: Component + PartialEq,
    R: Copy + PartialEq + Send + Sync + 'static,
{
    // This exclusive system also runs outside a schedule. Track removals independently
    // of the lifetime of the removal event buffer.
    let mut query = world.query_filtered::<
        (Entity, Option<&S>, Option<&Hydrated<S, R>>),
        Or<(With<S>, With<Hydrated<S, R>>)>,
    >();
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
#[path = "../tests/unit/authored.rs"]
mod tests;
