use nara_asset::{
    Asset, AssetLoadError, AssetProductRef, AssetResolver, AssetSlot, Handle,
    load_asset_product_sync,
};
use nara_ecs::{
    Changed, Component, Entity, EntityWorldMut, Resource, Without, World,
    bevy_ecs::query::{Or, With},
};
use nara_scene::components::ModelScene3dSource;

use super::{
    Attempt, ModelScene3d, ModelSceneError, ModelSceneFailure, ModelSceneOverrides,
    assets::{LoadMode, mount_generation},
};

#[derive(Component)]
struct HydratedModel;

#[derive(Component, PartialEq)]
struct AppliedModelSource {
    source: ModelScene3dSource,
    mount: Option<u64>,
    request: ModelScene3d,
}

#[derive(Component)]
pub(super) struct RejectedModelSource {
    source: ModelScene3dSource,
    mount: Option<u64>,
}

#[derive(Resource)]
struct SourceMount(Option<u64>);

pub(super) fn hydrate(world: &mut World) {
    let mount = mount_generation(world);
    let remounted = world
        .get_resource::<SourceMount>()
        .is_none_or(|last| last.0 != mount);
    if remounted {
        world.insert_resource(SourceMount(mount));
    }
    // Missing counterparts also cover removals outside the schedule, including explicit retries.
    let mut sources = Vec::new();
    if remounted {
        sources.extend(
            world
                .query_filtered::<Entity, With<ModelScene3dSource>>()
                .iter(world),
        );
    } else {
        sources.extend(
            world
                .query_filtered::<Entity, (
                    With<ModelScene3dSource>,
                    Or<(
                        Changed<ModelScene3dSource>,
                        (Without<ModelScene3d>, Without<RejectedModelSource>),
                        (With<RejectedModelSource>, Without<ModelSceneFailure>),
                        (Without<AppliedModelSource>, Without<RejectedModelSource>),
                    )>,
                )>()
                .iter(world),
        );
    }
    sources.extend(
        world
            .query_filtered::<Entity, (
                Without<ModelScene3dSource>,
                Or<(
                    With<AppliedModelSource>,
                    With<HydratedModel>,
                    With<RejectedModelSource>,
                )>,
            )>()
            .iter(world),
    );
    let visited = sources.len();
    let mut rebuilt = 0;
    for entity in sources {
        let source = world.get::<ModelScene3dSource>(entity);
        if let Some(source) = source {
            if world
                .get::<RejectedModelSource>(entity)
                .is_some_and(|r| r.source == *source && r.mount == mount)
                && world.get::<ModelSceneFailure>(entity).is_some()
            {
                continue;
            }
            if world.get::<RejectedModelSource>(entity).is_none()
                && world.get::<ModelScene3d>(entity).is_some()
                && world
                    .get::<AppliedModelSource>(entity)
                    .is_some_and(|a| a.source == *source && a.mount == mount)
            {
                continue;
            }
        }
        let source = source.cloned();
        let Some(source) = source else {
            if let Ok(mut entity) = world.get_entity_mut(entity) {
                clear_rejection(&mut entity);
                entity.remove::<AppliedModelSource>();
                if entity.contains::<HydratedModel>() {
                    entity.remove::<(HydratedModel, ModelScene3d)>();
                }
            }
            continue;
        };
        rebuilt += 1;
        let resolved = resolve(world, entity, &source, LoadMode::Deferred);
        let Ok(mut entity) = world.get_entity_mut(entity) else {
            continue;
        };
        match resolved {
            Ok(request) => {
                clear_rejection(&mut entity);
                let snapshot = AppliedModelSource {
                    source,
                    mount,
                    request,
                };
                if entity.get::<AppliedModelSource>() == Some(&snapshot)
                    && entity.contains::<ModelScene3d>()
                {
                    continue;
                }
                if entity.get::<ModelScene3d>() != Some(&snapshot.request) {
                    if !entity.contains::<ModelScene3d>() {
                        entity.insert(HydratedModel);
                    }
                    entity.insert(snapshot.request.clone());
                }
                entity.insert(snapshot);
            }
            Err(error) => {
                entity.insert((
                    RejectedModelSource { source, mount },
                    ModelSceneFailure(error),
                ));
            }
        }
    }
    let mut stats = world.get_resource_or_init::<super::Render3dPrepStats>();
    stats.model_sources_visited = visited;
    stats.model_sources_rebuilt = rebuilt;
}

pub(super) fn instantiate(world: &mut World, root: Entity) -> Result<(), ModelSceneError> {
    let entity = world
        .get_entity(root)
        .map_err(|_| ModelSceneError::MissingRoot(root))?;
    let owns_model = !entity.contains::<ModelScene3d>();
    let source = entity
        .get::<ModelScene3dSource>()
        .cloned()
        .ok_or(ModelSceneError::MissingSource(root))?;
    let request = resolve(world, root, &source, LoadMode::Immediate)?;
    request.clone().instantiate(world, root)?;
    let mount = mount_generation(world);
    let mut entity = world
        .get_entity_mut(root)
        .map_err(|_| ModelSceneError::MissingRoot(root))?;
    clear_rejection(&mut entity);
    entity.insert(AppliedModelSource {
        source,
        mount,
        request,
    });
    if owns_model {
        entity.insert(HydratedModel);
    }
    Ok(())
}

fn clear_rejection(entity: &mut EntityWorldMut<'_>) {
    if entity.contains::<RejectedModelSource>() {
        entity.remove::<(RejectedModelSource, ModelSceneFailure)>();
        if entity
            .get::<Attempt>()
            .is_some_and(|attempt| attempt.failure.is_some())
        {
            entity.remove::<Attempt>();
        }
    }
}

fn resolve(
    world: &mut World,
    root: Entity,
    source: &ModelScene3dSource,
    mode: LoadMode,
) -> Result<ModelScene3d, ModelSceneError> {
    let animation_root = source
        .animation_root()
        .map_err(|error| ModelSceneError::InvalidSource(error.to_string()))?;
    let collider = source
        .collider_mode()
        .map_err(|error| ModelSceneError::InvalidSource(error.to_string()))?;
    let model = load_product(world, source.model, mode);
    let material = source
        .material
        .map(|reference| load_product(world, reference, mode))
        .transpose();
    let model = model?;
    // This map belongs to the runtime instance. Rehydrating the same authored model
    // (for example after a uniform material edit) must not erase its panel choices.
    let (primitive_materials, albedo_anisotropy) = world
        .get::<ModelScene3d>(root)
        .filter(|old| old.model == model)
        .map(|old| {
            (
                old.overrides.primitive_materials.clone(),
                old.overrides.albedo_anisotropy,
            )
        })
        .unwrap_or_default();
    Ok(ModelScene3d {
        model,
        overrides: ModelSceneOverrides {
            material: material?,
            primitive_materials,
            albedo_anisotropy,
            enable_cameras: source.enable_cameras,
            enable_shadows: source.enable_shadows,
            collider,
            animation_root,
        },
    })
}

fn load_product<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
    mode: LoadMode,
) -> Result<Handle<T>, ModelSceneError> {
    let handle = match mode {
        LoadMode::Deferred => AssetResolver::request(world, &AssetSlot::Product(reference))
            .map_err(AssetLoadError::from)?
            .ok_or(AssetLoadError::MissingPlugin)?,
        LoadMode::Immediate => load_asset_product_sync(world, reference)?,
    };
    Ok(handle)
}
