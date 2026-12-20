use std::sync::Arc;

use nara_animation::{AnimationTargetEntities, PropertyAnimationClip, PropertyAnimationLoader};
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{
    AssetLoadError, AssetLoadSet, Handle,
    image::AnisotropyClamp,
    model::{Material3dAsset, ModelAsset, named_animation_product, register_model_asset_loaders},
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Resource, SystemSet, World,
    bevy_ecs::query::{Or, With, Without},
    bevy_ecs::world::EntityWorldMut,
};
use nara_scene::{SceneUpdateSet, components::MeshColliderMode, spatial::Transform3d};

use crate::{NotShadowCaster, NotShadowReceiver, RenderLayers};

mod assets;
mod prepare;
mod source;
#[cfg(test)]
#[path = "../tests/unit/model_scene/tests.rs"]
mod tests;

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
pub struct ModelMorphWeights(pub Entity);

/// Camera attachment prepared from a cooked model, independent of its render destination.
#[derive(Clone, Copy, Debug, Component, PartialEq)]
pub struct ModelCamera3d {
    pub enabled: bool,
    pub projection: crate::Projection3d,
    pub aspect_ratio: Option<f32>,
}

/// Installs the host's camera component synchronously when spawning a model camera attachment.
#[derive(Resource)]
pub struct ModelCameraInstantiator3d(pub fn(&mut EntityWorldMut<'_>, ModelCamera3d));

use nara_animation::ModelInstance3d;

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
    Skin(#[from] nara_animation::MeshSkinError),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RootRenderProperties {
    pub(super) layers: RenderLayers,
    pub(super) not_shadow_caster: bool,
    pub(super) not_shadow_receiver: bool,
}

impl RootRenderProperties {
    pub(super) fn from_world(world: &World, root: Entity) -> Self {
        let Ok(entity) = world.get_entity(root) else {
            return Self {
                layers: RenderLayers::DEFAULT,
                not_shadow_caster: false,
                not_shadow_receiver: false,
            };
        };
        Self {
            layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
            not_shadow_caster: entity.contains::<NotShadowCaster>(),
            not_shadow_receiver: entity.contains::<NotShadowReceiver>(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PropagatedEntity {
    entity: Entity,
    is_primitive: bool,
    applied_layers: Option<RenderLayers>,
    layers_overridden: bool,
    applied_not_shadow_caster: bool,
    caster_overridden: bool,
    applied_not_shadow_receiver: bool,
    receiver_overridden: bool,
}

impl PropagatedEntity {
    pub(super) const fn primitive(
        entity: Entity,
        applied_layers: Option<RenderLayers>,
        applied_not_shadow_caster: bool,
        applied_not_shadow_receiver: bool,
    ) -> Self {
        Self {
            entity,
            is_primitive: true,
            applied_layers,
            layers_overridden: false,
            applied_not_shadow_caster,
            caster_overridden: false,
            applied_not_shadow_receiver,
            receiver_overridden: false,
        }
    }

    pub(super) const fn attachment(entity: Entity, applied_layers: Option<RenderLayers>) -> Self {
        Self {
            entity,
            is_primitive: false,
            applied_layers,
            layers_overridden: false,
            applied_not_shadow_caster: false,
            caster_overridden: true,
            applied_not_shadow_receiver: false,
            receiver_overridden: true,
        }
    }
}

/// Hierarchy ownership recorded when the renderer publishes an instance.
#[derive(Component)]
struct OwnedModelHierarchy {
    roots: Vec<Entity>,
    owns_root_animation_binding: bool,
    root_properties: RootRenderProperties,
    propagated: Vec<PropagatedEntity>,
}

/// Stable plugin ID for standalone CPU model scene instantiation.
pub const MODEL_SCENE_3D_PLUGIN_ID: PluginId = PluginId::new("nara.model_scene_3d");

/// Standalone plugin that installs [`ModelScene3d`] instantiation without `render-3d`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModelScene3dPlugin;

impl Plugin for ModelScene3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(MODEL_SCENE_3D_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[
                    nara_scene::spatial::SPATIAL_3D_PLUGIN_ID,
                    nara_asset::ASSET_PLUGIN_ID,
                ]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install_model_scenes(app)
    }
}

#[derive(Resource)]
struct ModelScene3dInstalled;

/// Updates cooked model instances after the asset and scene systems publish their inputs.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub struct ModelSceneUpdateSet;

/// Installs model instantiation and the cooked loaders used by model instances.
/// Calling this more than once on the same app is a safe no-op.
pub fn install_model_scenes(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<ModelScene3dInstalled>() {
        return Ok(());
    }
    app.insert_resource(ModelScene3dInstalled)?;
    register_model_asset_loaders(app)?;
    PropertyAnimationLoader::register(app)?;
    app.add_systems(
        CoreStage::TaskUpdate,
        (source::hydrate, refresh, sync_render_properties)
            .chain()
            .in_set(ModelSceneUpdateSet)
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet),
    )?;
    app.add_systems(CoreStage::PostUpdate, sync_render_properties)?;
    Ok(())
}

fn refresh(world: &mut World) {
    let detached: Vec<_> = world
        .query_filtered::<Entity, (
            Or<(
                With<Attempt>,
                With<ModelSceneFailure>,
                With<OwnedModelHierarchy>,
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
    let (instance, animations, root_properties, propagated) = model.spawn(world, root);
    let animation_root = instance.animation_root();
    let ownership = OwnedModelHierarchy {
        roots: instance.roots().to_vec(),
        owns_root_animation_binding: animation_root == root,
        root_properties,
        propagated,
    };
    let binding = AnimationTargetEntities::new(instance.bindings().clone());
    world.entity_mut(animation_root).insert(binding);
    world
        .entity_mut(root)
        .insert((instance, animations, ownership, attempt))
        .remove::<ModelSceneFailure>();
}

fn sync_render_properties(world: &mut World) {
    let mut query = world.query::<(Entity, &OwnedModelHierarchy)>();
    let changed: Vec<_> = query
        .iter(world)
        .filter_map(|(root, ownership)| {
            let current = RootRenderProperties::from_world(world, root);
            (current != ownership.root_properties).then_some((root, current))
        })
        .collect();

    for (root, next) in changed {
        let mut propagated = {
            let Ok(mut entity) = world.get_entity_mut(root) else {
                continue;
            };
            let Some(mut ownership) = entity.get_mut::<OwnedModelHierarchy>() else {
                continue;
            };
            std::mem::take(&mut ownership.propagated)
        };

        let desired_layers = (next.layers != RenderLayers::DEFAULT).then_some(next.layers);
        for entry in &mut propagated {
            let Ok(mut child) = world.get_entity_mut(entry.entity) else {
                continue;
            };
            if !entry.layers_overridden {
                let current_layers = child.get::<RenderLayers>().copied();
                if current_layers != entry.applied_layers {
                    entry.layers_overridden = true;
                } else if desired_layers != entry.applied_layers {
                    match desired_layers {
                        Some(layers) => {
                            child.insert(layers);
                        }
                        None => {
                            child.remove::<RenderLayers>();
                        }
                    }
                    entry.applied_layers = desired_layers;
                }
            }
            if entry.is_primitive && !entry.caster_overridden {
                let current_caster = child.contains::<NotShadowCaster>();
                if current_caster != entry.applied_not_shadow_caster {
                    entry.caster_overridden = true;
                } else if next.not_shadow_caster != entry.applied_not_shadow_caster {
                    if next.not_shadow_caster {
                        child.insert(NotShadowCaster);
                    } else {
                        child.remove::<NotShadowCaster>();
                    }
                    entry.applied_not_shadow_caster = next.not_shadow_caster;
                }
            }
            if entry.is_primitive && !entry.receiver_overridden {
                let current_receiver = child.contains::<NotShadowReceiver>();
                if current_receiver != entry.applied_not_shadow_receiver {
                    entry.receiver_overridden = true;
                } else if next.not_shadow_receiver != entry.applied_not_shadow_receiver {
                    if next.not_shadow_receiver {
                        child.insert(NotShadowReceiver);
                    } else {
                        child.remove::<NotShadowReceiver>();
                    }
                    entry.applied_not_shadow_receiver = next.not_shadow_receiver;
                }
            }
        }

        if let Ok(mut entity) = world.get_entity_mut(root)
            && let Some(mut ownership) = entity.get_mut::<OwnedModelHierarchy>()
        {
            ownership.root_properties = next;
            ownership.propagated = propagated;
        }
    }
}

fn retire(world: &mut World, root: Entity) {
    let mut entity = world.entity_mut(root);
    if let Some(ownership) = entity.take::<OwnedModelHierarchy>() {
        entity.remove::<(ModelInstance3d, ModelAnimations)>();
        if ownership.owns_root_animation_binding {
            entity.remove::<AnimationTargetEntities>();
        }
        for child in ownership.roots {
            world.despawn(child);
        }
    }
}
