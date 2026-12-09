//! Resolves stable heightfield products into resident terrain and foliage components.
use crate::{FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource};
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{AssetLoadSet, AssetProductRef, AssetServer, AssetStates, Assets, LoadState};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, With, Without, World};
use nara_scene::SceneUpdateSet;
use std::{marker::PhantomData, sync::Arc};

#[derive(Component)]
struct Hydrated<S: Component, T: Component> {
    source: S,
    generation: u64,
    runtime: PhantomData<T>,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        CoreStage::TaskUpdate,
        hydrate.after(AssetLoadSet::Publish).after(SceneUpdateSet),
    )?;
    Ok(())
}

fn hydrate(world: &mut World) {
    hydrate_source(
        world,
        |source: &Terrain3dSource| source.validate().ok().and(source.heightfield),
        Terrain3d::from_source,
    );
    hydrate_source(
        world,
        |source: &FoliageField3dSource| source.heightfield,
        FoliageField3d::from_source,
    );
}

fn hydrate_source<S: Component + Clone + PartialEq, T: Component>(
    world: &mut World,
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
        .query::<(Entity, &S)>()
        .iter(world)
        .map(|(entity, source)| (entity, source.clone()))
        .collect();
    for (entity, source) in sources {
        let asset = reference(&source).and_then(|reference| resident_heightfield(world, reference));
        let Some(asset) = asset else {
            if world.get::<Hydrated<S, T>>(entity).is_some() {
                world.entity_mut(entity).remove::<(T, Hydrated<S, T>)>();
            }
            continue;
        };
        let generation = asset.generation();
        if world.get::<T>(entity).is_some()
            && world
                .get::<Hydrated<S, T>>(entity)
                .is_some_and(|current| current.generation == generation && current.source == source)
        {
            continue;
        }
        let value = construct(Arc::new(asset), &source);
        world.entity_mut(entity).insert((
            value,
            Hydrated::<S, T> {
                source,
                generation,
                runtime: PhantomData,
            },
        ));
    }
}

fn resident_heightfield(
    world: &mut World,
    reference: AssetProductRef,
) -> Option<Heightfield3dAsset> {
    let server = world.get_resource::<AssetServer>()?;
    if let Some(handle) = server.get_product_handle::<Heightfield3dAsset>(reference) {
        if let Some(asset) = world
            .get_resource::<Assets<Heightfield3dAsset>>()?
            .get(handle)
        {
            return Some(asset.clone());
        }
        if world
            .get_resource::<AssetStates>()
            .and_then(|states| states.state(handle.id()))
            .is_some_and(|state| !matches!(state.load_state(), LoadState::Removed))
        {
            return None;
        }
    }
    world
        .get_resource_mut::<AssetServer>()?
        .load_product::<Heightfield3dAsset>(reference)
        .ok()?;
    None
}
