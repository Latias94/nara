//! Resolves heightfield products for terrain and foliage.
use crate::{
    FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource,
    terrain::layer_texture_refs,
};
use nara_app::{App, CoreStage, FixedUpdateSet, PluginError};
use nara_asset::{
    Asset, AssetLoadSet, AssetProductRef, AssetResolver, AssetServer, AssetStates, AssetVersion,
    Assets, LoadState, NpakEntryKind, RuntimeAssetSource, image::ImageAsset,
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, DetectChanges, Entity, IntoScheduleConfigs, Query, Ref, Res, ResMut, Resource, With,
    Without, World, bevy_ecs::change_detection::Tick,
};
use nara_scene::{
    SceneUpdateSet, register_optional_scene_dependencies, register_scene_dependency_validator,
};
use std::{collections::HashMap, marker::PhantomData, sync::Arc};

#[derive(Component)]
struct Hydrated<S: Component, T: Component> {
    generation: u64,
    source_revision: Tick,
    components: PhantomData<(S, T)>,
}

#[derive(Default)]
struct HeightfieldEntry {
    used_by_terrain: bool,
    used_by_foliage: bool,
    asset: Option<Arc<Heightfield3dAsset>>,
    requested: Option<ProductRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProductRequest {
    mount: u64,
    version: AssetVersion,
    resuming: bool,
}

#[derive(Default, Resource)]
struct Heightfields(HashMap<AssetProductRef, HeightfieldEntry>);

impl Heightfields {
    fn prune_unused(&mut self) {
        self.0
            .retain(|_, entry| std::mem::take(&mut entry.used_by_terrain) || entry.used_by_foliage);
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_validator(app, |world, entity, source: &Terrain3dSource| {
        validate_link::<Heightfield3dAsset>(
            world,
            entity,
            "nara.Terrain3dSource.heightfield",
            source.heightfield,
            NpakEntryKind::Heightfield,
        )
    })?;
    register_scene_dependency_validator(app, |world, entity, source: &FoliageField3dSource| {
        validate_link::<Heightfield3dAsset>(
            world,
            entity,
            "nara.FoliageField3dSource.heightfield",
            source.heightfield,
            NpakEntryKind::Heightfield,
        )
    })?;
    register_optional_scene_dependencies::<Terrain3dSource, ImageAsset>(
        app,
        NpakEntryKind::Image,
        |source, visit| {
            source
                .settings
                .layers
                .iter()
                .flat_map(layer_texture_refs)
                .flatten()
                .for_each(visit)
        },
    )?;
    app.init_resource::<Heightfields>()?
        .add_systems(
            CoreStage::TaskUpdate,
            (hydrate, request_cloud_weather_maps)
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            hydrate_resident_terrains.in_set(FixedUpdateSet::Prepare),
        )?;
    Ok(())
}

fn request_cloud_weather_maps(
    maps: Query<&nara_render_data::CloudWeatherMap3d>,
    server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
) {
    let Some(mut server) = server else { return };
    for slot in maps.iter().filter_map(|map| map.image.as_ref()) {
        let _ = AssetResolver::request_from(
            slot,
            &mut server,
            states.as_deref(),
            images.as_deref(),
            false,
        );
    }
}

pub(crate) fn validate_link<T: Asset>(
    world: &World,
    entity: EntityUuid,
    field: &str,
    reference: Option<AssetProductRef>,
    kind: NpakEntryKind,
) -> Result<(), String> {
    if let Some(reference) = reference {
        world
            .resource::<AssetServer>()
            .validate_linked_product::<T>(reference, kind)
            .map_err(|error| format!("entity {entity} field {field}: {error}"))?;
    }
    Ok(())
}

pub(crate) fn hydrate(world: &mut World) {
    world.resource_scope(|world, mut heightfields: nara_ecs::Mut<Heightfields>| {
        for entry in heightfields.0.values_mut() {
            entry.used_by_foliage = false;
        }
        hydrate_terrains(world, &mut heightfields, true);
        hydrate_source(
            world,
            &mut heightfields,
            true,
            |entry| entry.used_by_foliage = true,
            |source: &FoliageField3dSource| source.heightfield,
            |asset, source, previous: Option<&FoliageField3d>| {
                let mut field = FoliageField3d::from_source(asset, source);
                field.terrain = previous.and_then(|field| field.terrain);
                field
            },
        );
        heightfields.prune_unused();
    });
}

fn hydrate_resident_terrains(world: &mut World) {
    world.resource_scope(|world, mut heightfields: nara_ecs::Mut<Heightfields>| {
        hydrate_terrains(world, &mut heightfields, false);
        heightfields.prune_unused();
    });
}

fn hydrate_terrains(world: &mut World, heightfields: &mut Heightfields, request_missing: bool) {
    hydrate_source(
        world,
        heightfields,
        request_missing,
        |entry| entry.used_by_terrain = true,
        |source: &Terrain3dSource| source.validate().ok().and(source.heightfield),
        |asset, source, _| Terrain3d::from_source(asset, source),
    );
}

fn hydrate_source<S: Component, T: Component>(
    world: &mut World,
    heightfields: &mut Heightfields,
    request_missing: bool,
    mark_used: fn(&mut HeightfieldEntry),
    reference: impl Fn(&S) -> Option<AssetProductRef>,
    construct: impl Fn(Arc<Heightfield3dAsset>, &S, Option<&T>) -> T,
) {
    let removed: Vec<_> = world
        .query_filtered::<Entity, (With<Hydrated<S, T>>, Without<S>)>()
        .iter(world)
        .collect();
    for entity in removed {
        world.entity_mut(entity).remove::<(T, Hydrated<S, T>)>();
    }
    let sources: Vec<_> = world
        .query::<(Entity, Ref<S>)>()
        .iter(world)
        .map(|(entity, source)| (entity, reference(&source), source.last_changed()))
        .collect();
    for (entity, reference, source_revision) in sources {
        let asset = reference.and_then(|reference| {
            let entry = heightfields.0.entry(reference).or_default();
            mark_used(entry);
            let asset = entry.resident(world, reference);
            if asset.is_none() && request_missing {
                request_product::<Heightfield3dAsset>(world, reference, &mut entry.requested);
            }
            asset
        });
        let Some(asset) = asset else {
            if world.get::<Hydrated<S, T>>(entity).is_some() {
                world.entity_mut(entity).remove::<(T, Hydrated<S, T>)>();
            }
            continue;
        };
        let generation = asset.generation();
        if world.get::<T>(entity).is_some()
            && world.get::<Hydrated<S, T>>(entity).is_some_and(|current| {
                current.generation == generation && current.source_revision == source_revision
            })
        {
            continue;
        }
        if let Some(source) = world.get::<S>(entity) {
            let value = construct(asset, source, world.get::<T>(entity));
            world.entity_mut(entity).insert((
                value,
                Hydrated::<S, T> {
                    generation,
                    source_revision,
                    components: PhantomData,
                },
            ));
        }
    }
}

impl HeightfieldEntry {
    fn resident(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
    ) -> Option<Arc<Heightfield3dAsset>> {
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<Heightfield3dAsset>(reference);
        let assets = world.resource::<Assets<Heightfield3dAsset>>();
        if let Some(asset) = handle.and_then(|handle| assets.get(handle)) {
            if self
                .asset
                .as_ref()
                .is_none_or(|cached| cached.generation() != asset.generation())
            {
                self.asset = Some(Arc::new(asset.clone()));
            }
            self.requested = None;
            return self.asset.clone();
        }

        self.asset = None;
        None
    }
}

pub(crate) fn request_product<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
    requested: &mut Option<ProductRequest>,
) {
    let server = world.resource::<AssetServer>();
    let mount = server.runtime_source_generation();
    let handle = server.get_product_handle::<T>(reference);
    let states = world.resource::<AssetStates>();
    let version = if let Some(handle) = handle {
        let Some(version) = states.missing_asset_load_version(handle.id()) else {
            return;
        };
        version
    } else {
        AssetVersion::ZERO
    };
    let resuming = if let Some(LoadState::NotResident { reference }) = handle
        .and_then(|handle| states.state(handle.id()))
        .map(|state| state.load_state())
    {
        // A prefetched segment can become readable without a new mount or asset version.
        if !world
            .get_resource::<RuntimeAssetSource>()
            .is_some_and(|source| source.is_resident(*reference, None))
        {
            *requested = None;
            return;
        }
        true
    } else {
        false
    };
    let request = ProductRequest {
        mount,
        version,
        resuming,
    };
    if requested.replace(request) != Some(request) {
        let _ = world
            .resource_mut::<AssetServer>()
            .load_product::<T>(reference);
    }
}
