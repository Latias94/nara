//! Resolves heightfield products and requests images referenced by terrain layers.
use crate::{
    FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource,
    terrain::layer_texture_refs,
};
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    Asset, AssetLoadSet, AssetProductRef, AssetServer, AssetStates, AssetVersion, Assets,
    LoadState, NpakEntryKind, RuntimeAssetSource, image::ImageAsset,
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Local, Ref, With, Without, World,
    bevy_ecs::change_detection::DetectChanges,
};
use nara_render_data::resolve_image_product;
use nara_scene::{SceneUpdateSet, register_scene_dependency_validator};
use std::{
    collections::{HashMap, HashSet},
    marker::PhantomData,
    sync::Arc,
};

#[derive(Component)]
struct Hydrated<S: Component, T: Component> {
    generation: u64,
    components: PhantomData<(S, T)>,
}

#[derive(Default)]
struct HeightfieldEntry {
    used: bool,
    asset: Option<Arc<Heightfield3dAsset>>,
    requested: Option<ProductRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProductRequest {
    mount: u64,
    version: AssetVersion,
    resuming: bool,
}

type Heightfields = HashMap<AssetProductRef, HeightfieldEntry>;

#[derive(Default)]
struct TerrainImageRequests {
    used: HashSet<AssetProductRef>,
    missing: HashMap<AssetProductRef, Option<ProductRequest>>,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_validator(app, |world, entity, source: &Terrain3dSource| {
        validate_link::<Heightfield3dAsset>(
            world,
            entity,
            "nara.Terrain3dSource.heightfield",
            source.heightfield,
            NpakEntryKind::Heightfield,
        )?;
        for (index, layer) in source.layers.iter().enumerate() {
            let fields = [
                "base_color_texture",
                "normal_texture",
                "roughness_ao_texture",
            ];
            for (field, reference) in fields.into_iter().zip(layer_texture_refs(layer)) {
                if let Some(reference) = reference {
                    validate_link::<ImageAsset>(
                        world,
                        entity,
                        &format!("nara.Terrain3dSource.layers[{index}].{field}"),
                        Some(reference),
                        NpakEntryKind::Image,
                    )?;
                }
            }
        }
        Ok(())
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
    app.add_systems(
        CoreStage::TaskUpdate,
        hydrate.after(AssetLoadSet::Publish).after(SceneUpdateSet),
    )?;
    Ok(())
}

fn validate_link<T: Asset>(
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

fn hydrate(
    world: &mut World,
    mut heightfields: Local<Heightfields>,
    mut images: Local<TerrainImageRequests>,
) {
    for entry in heightfields.values_mut() {
        entry.used = false;
    }
    hydrate_source(
        world,
        &mut heightfields,
        |source: &Terrain3dSource| source.validate().ok().and(source.heightfield),
        |asset, source, _| Terrain3d::from_source(asset, source),
    );
    hydrate_source(
        world,
        &mut heightfields,
        |source: &FoliageField3dSource| source.heightfield,
        |asset, source, previous: Option<&FoliageField3d>| {
            let mut field = FoliageField3d::from_source(asset, source);
            field.terrain = previous.and_then(|field| field.terrain);
            field
        },
    );
    heightfields.retain(|_, entry| entry.used);
    images.request_missing(world);
}

fn hydrate_source<S: Component, T: Component>(
    world: &mut World,
    heightfields: &mut Heightfields,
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
            let value = construct(asset, source, world.get::<T>(entity));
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
        request_product::<Heightfield3dAsset>(world, reference, &mut self.requested);
        None
    }
}

impl TerrainImageRequests {
    fn request_missing(&mut self, world: &mut World) {
        if !world
            .resource::<AssetServer>()
            .loader_registry()
            .contains::<ImageAsset>()
        {
            return;
        }
        self.used.clear();
        self.used.extend(
            world
                .query::<&Terrain3d>()
                .iter(world)
                .flat_map(|terrain| terrain.layers.iter())
                .flat_map(layer_texture_refs)
                .flatten(),
        );
        self.missing
            .retain(|reference, _| self.used.contains(reference));
        for &reference in &self.used {
            if resolve_image_product(world, reference).is_some() {
                self.missing.remove(&reference);
            } else {
                request_product::<ImageAsset>(
                    world,
                    reference,
                    self.missing.entry(reference).or_default(),
                );
            }
        }
    }
}

fn request_product<T: Asset>(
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
