use nara_asset::AssetServer;
use nara_ecs::{
    Component, Entity, EntityWorldMut, World,
    bevy_ecs::query::{Or, With},
};
use nara_scene::components::ModelScene3dSource;

use super::{
    Attempt, ModelScene3d, ModelSceneError, ModelSceneFailure, ModelSceneOverrides,
    assets::{mount_generation, request_product},
};

#[derive(Component)]
struct HydratedModel;

#[derive(Component)]
pub(super) struct RejectedModelSource {
    source: ModelScene3dSource,
    mount: Option<u64>,
}

pub(super) fn hydrate(world: &mut World) {
    let mount = mount_generation(world);
    let mut query = world.query_filtered::<(
        Entity,
        Option<&ModelScene3dSource>,
        Option<&RejectedModelSource>,
        Option<&ModelSceneFailure>,
    ), Or<(
        With<ModelScene3dSource>,
        With<HydratedModel>,
        With<RejectedModelSource>,
    )>>();
    let sources: Vec<_> = query
        .iter(world)
        .filter_map(|(entity, source, rejected, failure)| {
            if let (Some(source), Some(rejected), Some(_)) = (source, rejected, failure)
                && rejected.source == *source
                && rejected.mount == mount
            {
                return None;
            }
            Some((entity, source.cloned()))
        })
        .collect();
    for (entity, source) in sources {
        let Some(source) = source else {
            let mut entity = world.entity_mut(entity);
            clear_rejection(&mut entity);
            if entity.contains::<HydratedModel>() {
                entity.remove::<(HydratedModel, ModelScene3d)>();
            }
            continue;
        };
        let resolved = resolve(world, &source);
        let mut entity = world.entity_mut(entity);
        match resolved {
            Ok(request) => {
                clear_rejection(&mut entity);
                if entity.get::<ModelScene3d>() != Some(&request) {
                    if !entity.contains::<ModelScene3d>() {
                        entity.insert(HydratedModel);
                    }
                    entity.insert(request);
                }
            }
            Err(error) => {
                entity.insert((
                    RejectedModelSource { source, mount },
                    ModelSceneFailure(error),
                ));
            }
        }
    }
}

fn clear_rejection(entity: &mut EntityWorldMut<'_>) {
    if entity.contains::<RejectedModelSource>() {
        entity.remove::<(RejectedModelSource, ModelSceneFailure)>();
        if entity
            .get::<Attempt>()
            .is_some_and(|attempt| attempt.failed)
        {
            entity.remove::<Attempt>();
        }
    }
}

fn resolve(
    world: &mut World,
    source: &ModelScene3dSource,
) -> Result<ModelScene3d, ModelSceneError> {
    let animation_root = source
        .animation_root()
        .map_err(|error| ModelSceneError::InvalidSource(error.to_string()))?;
    let collider = source
        .collider_mode()
        .map_err(|error| ModelSceneError::InvalidSource(error.to_string()))?;
    let model = request_product(world, source.model, AssetServer::load_product);
    let material = source
        .material
        .map(|reference| request_product(world, reference, AssetServer::load_product))
        .transpose();
    Ok(ModelScene3d {
        model: model?,
        overrides: ModelSceneOverrides {
            material: material?,
            enable_cameras: source.enable_cameras,
            enable_shadows: source.enable_shadows,
            collider,
            animation_root,
            ..Default::default()
        },
    })
}
