use std::{collections::BTreeMap, sync::Arc};

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetLoadError, AssetLoadSet, Handle,
    image::AnisotropyClamp,
    model::{Material3dAsset, ModelAsset, named_animation_product},
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, World,
    bevy_ecs::query::{Or, With, Without},
};
use nara_scene::{
    SceneUpdateSet,
    animation::{AnimationTargetEntities, PropertyAnimationClip, PropertyAnimationLoader},
    components::MeshColliderMode,
    spatial::Transform3d,
};

mod assets;
mod prepare;
mod source;
#[cfg(test)]
#[path = "../tests/unit/model_scene/tests.rs"]
mod tests;

pub(crate) use assets::share;
use assets::{AssetSnapshot, LoadMode};
use prepare::PreparedModel;
use source::RejectedModelSource;

/// Instantiates the cooked model hierarchy under the entity carrying this component.
/// The renderer plugin requests the linked products through the asset server and waits for their
/// publication before replacing the live instance.
#[derive(Clone, Debug, PartialEq, Component)]
#[require(Transform3d)]
pub struct ModelScene3d {
    pub model: Handle<ModelAsset>,
    pub overrides: ModelSceneOverrides,
}

impl ModelScene3d {
    #[must_use]
    pub const fn new(model: Handle<ModelAsset>) -> Self {
        Self {
            model,
            overrides: ModelSceneOverrides::NONE,
        }
    }

    /// Instantiates a resident model immediately, blocking while needed linked products load.
    /// Validation completes before changing the entity or removing its previous instance.
    pub fn instantiate(self, world: &mut World, root: Entity) -> Result<(), ModelSceneError> {
        if world.get_entity(root).is_err() {
            return Err(ModelSceneError::MissingRoot(root));
        }
        let mut assets = AssetSnapshot::new(world);
        assets.resolve(world, &self, LoadMode::Immediate)?;
        let model = PreparedModel::prepare(world, &self)?;
        world.entity_mut(root).insert(self.clone());
        publish(
            world,
            root,
            model,
            Attempt {
                request: self,
                assets,
                failed: false,
            },
        );
        Ok(())
    }

    /// Loads an authored model and its linked products before returning its live hierarchy.
    pub fn instantiate_authored(world: &mut World, root: Entity) -> Result<(), ModelSceneError> {
        source::instantiate(world, root)
    }
}

/// Instance settings applied while resolving the model's linked products.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelSceneOverrides {
    /// Uniform material override for every primitive in the model.
    pub material: Option<Handle<Material3dAsset>>,
    /// Applies to the base-color sampler of each selected material.
    pub albedo_anisotropy: Option<AnisotropyClamp>,
    /// Imported cameras are available as components and can be activated explicitly.
    pub enable_cameras: bool,
    /// Enables shadow projections on eligible lights imported with the model.
    pub enable_shadows: bool,
    /// Generates static collision from each primitive's rest-pose geometry.
    /// Install the 3D physics plugin to publish these colliders.
    pub collider: Option<MeshColliderMode>,
    /// The authored node that should own `AnimationTargetEntities`. The model root is the default.
    pub animation_root: Option<EntityUuid>,
}

impl ModelSceneOverrides {
    const NONE: Self = Self {
        material: None,
        albedo_anisotropy: None,
        enable_cameras: false,
        enable_shadows: false,
        collider: None,
        animation_root: None,
    };
}

impl Default for ModelSceneOverrides {
    fn default() -> Self {
        Self::NONE
    }
}

/// Stable identity of a node within its mounted source model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub struct ModelNode3d(pub EntityUuid);

/// Links each draw of a model node to the node's shared animation weights.
#[derive(Clone, Copy, Component)]
pub(crate) struct ModelMorphWeights(pub(crate) Entity);

/// The live instances of the authored nodes, in source order.
#[derive(Debug, Component)]
pub struct ModelInstance3d {
    roots: Vec<Entity>,
    nodes: Vec<Entity>,
    primitives: Vec<Entity>,
    by_id: BTreeMap<EntityUuid, Entity>,
    animation_root: Entity,
}

impl ModelInstance3d {
    #[must_use]
    pub fn nodes(&self) -> &[Entity] {
        &self.nodes
    }

    pub(crate) fn skin_entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.nodes.iter().chain(&self.primitives).copied()
    }

    #[must_use]
    pub fn node(&self, id: EntityUuid) -> Option<Entity> {
        self.by_id.get(&id).copied()
    }

    #[must_use]
    pub const fn animation_root(&self) -> Entity {
        self.animation_root
    }
}

/// Cooked property animation handles for this model in their authored order.
#[derive(Debug, Clone, Component)]
pub struct ModelAnimations(Arc<[(nara_asset::AssetProductRef, Handle<PropertyAnimationClip>)]>);

impl ModelAnimations {
    /// Looks up a unique name as written in the source format. Duplicate and unnamed clips
    /// remain available through `clips()` in source order.
    #[must_use]
    pub fn named(&self, name: &str) -> Option<Handle<PropertyAnimationClip>> {
        self.0.iter().find_map(|(reference, handle)| {
            (named_animation_product(reference.source_id(), name) == Some(*reference))
                .then_some(*handle)
        })
    }

    pub fn clips(&self) -> impl ExactSizeIterator<Item = Handle<PropertyAnimationClip>> + '_ {
        self.0.iter().map(|(_, handle)| *handle)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelSceneError {
    #[error("model root {0:?} does not exist")]
    MissingRoot(Entity),
    #[error("model root {0:?} has no ModelScene3dSource")]
    MissingSource(Entity),
    #[error("model handle {0:?} has no resident value")]
    MissingModel(nara_asset::AssetHandleId),
    #[error("model asset {id:?} failed to load: {message}")]
    FailedModel {
        id: nara_asset::AssetHandleId,
        message: String,
    },
    #[error("linked 3D asset {id:?} failed to load: {message}")]
    FailedProduct {
        id: nara_asset::AssetHandleId,
        message: String,
    },
    #[error("invalid authored 3D model: {0}")]
    InvalidSource(String),
    #[error("model node {0} cannot be represented by a finite local TRS")]
    LocalTransform(EntityUuid),
    #[error("animation root {0} is not a node of the model")]
    AnimationRoot(EntityUuid),
    #[error("model node {node} supplies {actual} morph weights for a mesh with {expected} targets")]
    MorphWeights {
        node: EntityUuid,
        expected: usize,
        actual: usize,
    },
    #[error("3D product {0:?} is not resident")]
    MissingProduct(nara_asset::AssetHandleId),
    #[error(transparent)]
    Load(#[from] AssetLoadError),
    #[error(transparent)]
    Skin(#[from] crate::MeshSkinError),
    #[error(transparent)]
    Mesh(#[from] nara_asset::model::MeshAssetError),
    #[error(transparent)]
    Material(#[from] nara_asset::model::Material3dAssetError),
}

/// Latest failed instance preparation. A previously instantiated hierarchy remains usable.
#[derive(Debug, Component)]
pub struct ModelSceneFailure(pub ModelSceneError);

#[derive(Component)]
struct Attempt {
    request: ModelScene3d,
    assets: AssetSnapshot,
    failed: bool,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    PropertyAnimationLoader::register(app)?;
    app.add_systems(
        CoreStage::TaskUpdate,
        (crate::authored::hydrate, source::hydrate, refresh)
            .chain()
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet),
    )?;
    Ok(())
}

fn refresh(world: &mut World) {
    let detached: Vec<_> = world
        .query_filtered::<Entity, (
            Or<(
                With<Attempt>,
                With<ModelSceneFailure>,
                With<ModelInstance3d>,
            )>,
            Without<ModelScene3d>,
            Without<RejectedModelSource>,
        )>()
        .iter(world)
        .collect();
    for entity in detached {
        if world.get_entity(entity).is_err() {
            continue;
        }
        retire(world, entity);
        world
            .entity_mut(entity)
            .remove::<(Attempt, ModelSceneFailure)>();
    }
    let candidates: Vec<_> = world
        .query_filtered::<(Entity, &ModelScene3d, Option<&Attempt>), Without<RejectedModelSource>>()
        .iter(world)
        .filter(|(_, request, attempt)| {
            attempt.is_none_or(|attempt| {
                attempt.request != **request || !attempt.assets.is_current(world)
            })
        })
        .map(|(entity, request, _)| (entity, request.clone()))
        .collect();
    for (entity, request) in candidates {
        if world.get_entity(entity).is_err() {
            continue;
        }
        let mut assets = AssetSnapshot::new(world);
        let prepared = assets
            .resolve(world, &request, LoadMode::Deferred)
            .and_then(|ready| {
                ready
                    .then(|| PreparedModel::prepare(world, &request))
                    .transpose()
            });
        let attempt = Attempt {
            request,
            assets,
            failed: prepared.is_err(),
        };
        match prepared {
            Ok(Some(model)) => publish(world, entity, model, attempt),
            Ok(None) => {
                world
                    .entity_mut(entity)
                    .insert(attempt)
                    .remove::<ModelSceneFailure>();
            }
            Err(error) => {
                world
                    .entity_mut(entity)
                    .insert((attempt, ModelSceneFailure(error)));
            }
        }
    }
}

fn publish(world: &mut World, root: Entity, model: PreparedModel, attempt: Attempt) {
    retire(world, root);
    let (instance, animations) = model.spawn(world, root);
    let binding = AnimationTargetEntities::new(instance.by_id.clone());
    world.entity_mut(instance.animation_root).insert(binding);
    world
        .entity_mut(root)
        .insert((instance, animations, attempt))
        .remove::<ModelSceneFailure>();
}

fn retire(world: &mut World, root: Entity) {
    let mut entity = world.entity_mut(root);
    if let Some(instance) = entity.take::<ModelInstance3d>() {
        entity.remove::<ModelAnimations>();
        if instance.animation_root == root {
            entity.remove::<AnimationTargetEntities>();
        }
        for child in instance.roots {
            world.despawn(child);
        }
    }
}
