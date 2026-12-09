//! Resolves stable heightfield products into resident terrain and foliage components.
use crate::{FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource};
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetLoadSet, AssetProductRef, AssetServer, AssetStates, AssetVersion, Assets, LoadState,
    NpakEntryKind, RuntimeAssetSource,
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Local, Ref, With, Without, World,
    bevy_ecs::change_detection::DetectChanges,
};
use nara_scene::{SceneUpdateSet, register_scene_dependency_validator};
use std::{collections::HashMap, marker::PhantomData, sync::Arc};

#[derive(Component)]
struct Hydrated<S: Component, T: Component> {
    generation: u64,
    components: PhantomData<(S, T)>,
}

#[derive(Default)]
struct HeightfieldEntry {
    used: bool,
    asset: Option<Arc<Heightfield3dAsset>>,
    requested: Option<HeightfieldRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HeightfieldRequest {
    mount: u64,
    version: AssetVersion,
    resuming: bool,
}

type Heightfields = HashMap<AssetProductRef, HeightfieldEntry>;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_validator(app, |world, entity, source: &Terrain3dSource| {
        validate_link(
            world,
            entity,
            "nara.Terrain3dSource.heightfield",
            source.heightfield,
        )
    })?;
    register_scene_dependency_validator(app, |world, entity, source: &FoliageField3dSource| {
        validate_link(
            world,
            entity,
            "nara.FoliageField3dSource.heightfield",
            source.heightfield,
        )
    })?;
    app.add_systems(
        CoreStage::TaskUpdate,
        hydrate.after(AssetLoadSet::Publish).after(SceneUpdateSet),
    )?;
    Ok(())
}

fn validate_link(
    world: &World,
    entity: EntityUuid,
    field: &str,
    reference: Option<AssetProductRef>,
) -> Result<(), String> {
    if let Some(reference) = reference {
        world
            .resource::<AssetServer>()
            .validate_linked_product::<Heightfield3dAsset>(reference, NpakEntryKind::Heightfield)
            .map_err(|error| format!("entity {entity} field {field}: {error}"))?;
    }
    Ok(())
}

fn hydrate(world: &mut World, mut heightfields: Local<Heightfields>) {
    for entry in heightfields.values_mut() {
        entry.used = false;
    }
    hydrate_source(
        world,
        &mut heightfields,
        |source: &Terrain3dSource| source.validate().ok().and(source.heightfield),
        Terrain3d::from_source,
    );
    hydrate_source(
        world,
        &mut heightfields,
        |source: &FoliageField3dSource| source.heightfield,
        FoliageField3d::from_source,
    );
    heightfields.retain(|_, entry| entry.used);
}

fn hydrate_source<S: Component, T: Component>(
    world: &mut World,
    heightfields: &mut Heightfields,
    reference: impl Fn(&S) -> Option<AssetProductRef>,
    construct: impl Fn(Arc<Heightfield3dAsset>, &S) -> T,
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
        .map(|(entity, source)| (entity, reference(&source), source.is_changed()))
        .collect();
    for (entity, reference, changed) in sources {
        let asset = reference.and_then(|reference| {
            heightfields
                .entry(reference)
                .or_default()
                .resolve(world, reference)
        });
        let Some(asset) = asset else {
            if world.get::<Hydrated<S, T>>(entity).is_some() {
                world.entity_mut(entity).remove::<(T, Hydrated<S, T>)>();
            }
            continue;
        };
        let generation = asset.generation();
        if !changed
            && world.get::<T>(entity).is_some()
            && world
                .get::<Hydrated<S, T>>(entity)
                .is_some_and(|current| current.generation == generation)
        {
            continue;
        }
        if let Some(source) = world.get::<S>(entity) {
            let value = construct(asset, source);
            world.entity_mut(entity).insert((
                value,
                Hydrated::<S, T> {
                    generation,
                    components: PhantomData,
                },
            ));
        }
    }
}

impl HeightfieldEntry {
    fn resolve(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
    ) -> Option<Arc<Heightfield3dAsset>> {
        if std::mem::replace(&mut self.used, true) {
            return self.asset.clone();
        }
        let server = world.resource::<AssetServer>();
        let mount = server.runtime_source_generation();
        let handle = server.get_product_handle::<Heightfield3dAsset>(reference);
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
        let states = world.resource::<AssetStates>();
        let version = match handle {
            Some(handle) => states.missing_asset_load_version(handle.id())?,
            None => AssetVersion::ZERO,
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
                self.requested = None;
                return None;
            }
            true
        } else {
            false
        };
        let request = HeightfieldRequest {
            mount,
            version,
            resuming,
        };
        if self.requested.replace(request) != Some(request) {
            let _ = world
                .resource_mut::<AssetServer>()
                .load_product::<Heightfield3dAsset>(reference);
        }
        None
    }
}
