use std::sync::Arc;

use nara_animation::{
    AnimationTargetEntities, PoseDatabaseAsset, PropertyAnimationClip, PropertyAnimationLoader,
    SkeletalClipAsset, register_skeletal_asset_loaders,
};
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{
    AssetLoadError, AssetLoadSet, AssetProductRef, Handle,
    image::AnisotropyClamp,
    model::{
        CharacterRigAsset, Material3dAsset, ModelAsset, named_animation_product,
        register_model_asset_loaders,
    },
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Resource, SystemSet, World,
    bevy_ecs::query::{Or, With, Without},
    bevy_ecs::world::EntityWorldMut,
};
use nara_scene::{SceneUpdateSet, components::MeshColliderMode, spatial::Transform};

use nara_render_data::{Camera, CameraProjection, RenderLayers};

use crate::{LodGroup3d, LodSettings3d, NotShadowCaster, NotShadowReceiver};

mod assets;
mod prepare;
mod reimport;
pub use reimport::{
    ModelPrimitiveKey, ModelReimportDiff, ModelSceneReadiness, ProductChange, ReimportConflict,
    TopologyChange,
};
mod source;
#[cfg(test)]
#[path = "../tests/unit/model_scene/tests.rs"]
mod tests;

use assets::{AssetSnapshot, LoadMode, ModelRevisions};
use prepare::{PreparedModel, SpawnedModel};
use source::RejectedModelSource;

/// Work performed in the latest TaskUpdate and Extract preparation stages.
#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Render3dPrepStats {
    pub authored_entities_visited: usize,
    pub authored_unique_products_requested: usize,
    pub lod_groups_visited: usize,
    pub lod_groups_rebuilt: usize,
    pub lod_levels_requested: usize,
    pub model_sources_visited: usize,
    pub model_sources_rebuilt: usize,
}

/// Instantiates the cooked model hierarchy under the entity carrying this component.
/// The renderer plugin requests the linked products through the asset server and waits for their
/// publication before replacing the live instance.
#[derive(Clone, Debug, PartialEq, Component)]
#[require(Transform)]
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
        let plan = plan_update(world, root, &model, &self, &assets)?;
        publish(
            world,
            root,
            model,
            plan,
            Attempt {
                request: self.clone(),
                assets: Arc::new(assets),
                failed: false,
            },
        )?;
        world.entity_mut(root).insert(self);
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
    /// Per-instance overrides take precedence over the uniform material.
    pub primitive_materials: std::collections::BTreeMap<ModelPrimitiveKey, Handle<Material3dAsset>>,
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
        primitive_materials: std::collections::BTreeMap::new(),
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
    pub projection: CameraProjection,
    pub aspect_ratio: Option<f32>,
}

/// Installs the host's camera component synchronously when spawning a model camera attachment.
#[derive(Resource)]
pub struct ModelCameraInstantiator3d(pub fn(&mut EntityWorldMut<'_>, ModelCamera3d));

use nara_animation::ModelInstance3d;

/// Cooked `NCHR` character rig handle linked by a [`ModelScene3d`] root entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Component)]
pub struct ModelCharacterRig3d(pub Handle<CharacterRigAsset>);

impl ModelCharacterRig3d {
    /// Returns the handle to this model's cooked character rig asset.
    #[must_use]
    pub const fn handle(self) -> Handle<CharacterRigAsset> {
        self.0
    }
}

/// One resolved typed animation or pose-database handle linked by a [`ModelAsset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelTypedClipHandle {
    PropertyAnimation(Handle<PropertyAnimationClip>),
    SkeletalClip(Handle<SkeletalClipAsset>),
    PoseDatabase(Handle<PoseDatabaseAsset>),
}

type PoseDatabaseHotClipsEntry = (
    AssetProductRef,
    Handle<PoseDatabaseAsset>,
    Arc<[Handle<SkeletalClipAsset>]>,
);

/// Cooked typed skeletal clips (`PCLIP`), pose databases (`PDB0`), and typed property animations
/// linked by a [`ModelScene3d`] root entity in their authored order.
#[derive(Debug, Clone, PartialEq, Eq, Component)]
pub struct ModelSkeletalClips3d {
    entries: Arc<[(AssetProductRef, ModelTypedClipHandle)]>,
    pose_database_hot_clips: Arc<[PoseDatabaseHotClipsEntry]>,
}

impl ModelSkeletalClips3d {
    /// Looks up a uniquely named cooked `PCLIP` skeletal clip matching Baozi's
    /// `skeletal_clip:name:<name>` product naming convention.
    ///
    /// Returns `None` if no clip matches or if two or more clips across any source IDs share the
    /// same authored name (use [`Self::product`] for unambiguous lookup).
    #[must_use]
    pub fn named_skeletal(&self, name: &str) -> Option<Handle<SkeletalClipAsset>> {
        if name.is_empty() {
            return None;
        }
        let key = format!("skeletal_clip:name:{name}");
        let mut matched = None;
        for &(reference, handle) in self.entries.iter() {
            if let ModelTypedClipHandle::SkeletalClip(clip) = handle
                && AssetProductRef::named(reference.source_id(), &key) == Some(reference)
            {
                if matched.is_some() {
                    return None;
                }
                matched = Some(clip);
            }
        }
        matched
    }

    /// Looks up any resolved typed handle by its exact product reference.
    #[must_use]
    pub fn product(&self, reference: AssetProductRef) -> Option<ModelTypedClipHandle> {
        self.entries
            .iter()
            .find_map(|&(entry, handle)| (entry == reference).then_some(handle))
    }

    /// All resolved typed entries in authored order.
    #[must_use]
    pub fn entries(&self) -> &[(AssetProductRef, ModelTypedClipHandle)] {
        &self.entries
    }

    /// Iterates over all cooked `PCLIP` [`SkeletalClipAsset`] handles in authored order.
    pub fn skeletal_clips(&self) -> impl Iterator<Item = Handle<SkeletalClipAsset>> + '_ {
        self.entries.iter().filter_map(|&(_, handle)| match handle {
            ModelTypedClipHandle::SkeletalClip(clip) => Some(clip),
            _ => None,
        })
    }

    /// Iterates over all cooked `PDB0` [`PoseDatabaseAsset`] handles in authored order.
    pub fn pose_databases(&self) -> impl Iterator<Item = Handle<PoseDatabaseAsset>> + '_ {
        self.entries.iter().filter_map(|&(_, handle)| match handle {
            ModelTypedClipHandle::PoseDatabase(db) => Some(db),
            _ => None,
        })
    }

    /// Returns the ordered hot fallback `PCLIP` handles (`0..db.clip_count()`) resolved for
    /// `database`.
    #[must_use]
    pub fn pose_database_hot_clips(
        &self,
        database: Handle<PoseDatabaseAsset>,
    ) -> Option<&[Handle<SkeletalClipAsset>]> {
        self.pose_database_hot_clips
            .iter()
            .find_map(|(_, handle, clips)| (*handle == database).then_some(clips.as_ref()))
    }

    /// Returns the ordered hot fallback `PCLIP` handles (`0..db.clip_count()`) resolved for the
    /// pose database product `reference`.
    #[must_use]
    pub fn pose_database_hot_clips_by_product(
        &self,
        reference: AssetProductRef,
    ) -> Option<&[Handle<SkeletalClipAsset>]> {
        self.pose_database_hot_clips
            .iter()
            .find_map(|(entry, _, clips)| (*entry == reference).then_some(clips.as_ref()))
    }

    /// Iterates over all typed [`PropertyAnimationClip`] handles in authored order.
    pub fn property_clips(&self) -> impl Iterator<Item = Handle<PropertyAnimationClip>> + '_ {
        self.entries.iter().filter_map(|&(_, handle)| match handle {
            ModelTypedClipHandle::PropertyAnimation(clip) => Some(clip),
            _ => None,
        })
    }

    /// Returns the number of typed clip entries linked to this model.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no typed clip entries are linked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Cooked property animation handles for this model in their authored order.
#[derive(Debug, Clone, Component)]
pub struct ModelAnimations(Arc<[(AssetProductRef, Handle<PropertyAnimationClip>)]>);

impl ModelAnimations {
    /// Looks up a unique name as written in the source format. Duplicate and unnamed clips
    /// remain available through `clips()` in source order.
    #[must_use]
    pub fn named(&self, name: &str) -> Option<Handle<PropertyAnimationClip>> {
        if name.is_empty() {
            return None;
        }
        let mut matches = self.0.iter().filter_map(|(reference, handle)| {
            (named_animation_product(reference.source_id(), name) == Some(*reference))
                .then_some(*handle)
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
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
    #[error("unresolved primitive override {0:?}")]
    UnknownPrimitive(ModelPrimitiveKey),
    #[error("model reimport would invalidate a binding: {0:?}")]
    ReimportConflict(ReimportConflict),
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
    #[error("character rig {product} does not match model: {source}")]
    CharacterRig {
        product: AssetProductRef,
        #[source]
        source: nara_asset::model::CharacterRigError,
    },
    #[error("pose database {product} failed validation: {message}")]
    PoseDatabase {
        product: AssetProductRef,
        message: String,
    },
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
    assets: Arc<AssetSnapshot>,
    failed: bool,
}

#[derive(Clone, Debug)]
pub(super) struct RootRenderProperties {
    lod: Option<LodGroup3d>,
    settings: Option<LodSettings3d>,
    pub(super) layers: RenderLayers,
    pub(super) not_shadow_caster: bool,
    pub(super) not_shadow_receiver: bool,
}

impl PartialEq for RootRenderProperties {
    fn eq(&self, other: &Self) -> bool {
        self.lod == other.lod
            && same_lod_settings(self.settings, other.settings)
            && self.layers == other.layers
            && self.not_shadow_caster == other.not_shadow_caster
            && self.not_shadow_receiver == other.not_shadow_receiver
    }
}
impl RootRenderProperties {
    pub(super) fn from_world(world: &World, root: Entity) -> Self {
        let Ok(entity) = world.get_entity(root) else {
            return Self {
                lod: None,
                settings: None,
                layers: RenderLayers::DEFAULT,
                not_shadow_caster: false,
                not_shadow_receiver: false,
            };
        };
        Self {
            lod: entity.get::<LodGroup3d>().cloned(),
            settings: entity.get::<LodSettings3d>().copied(),
            layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
            not_shadow_caster: entity.contains::<NotShadowCaster>(),
            not_shadow_receiver: entity.contains::<NotShadowReceiver>(),
        }
    }
}

type Tick = nara_ecs::bevy_ecs::change_detection::Tick;

#[derive(Debug)]
pub(super) struct PropagatedEntity {
    applied_lod: Option<Tick>,
    saved_lod: Option<LodGroup3d>,
    entity: Entity,
    is_primitive: bool,
    applied_layers: Option<RenderLayers>,
    layers_overridden: bool,
    camera_layers: Option<RenderLayers>,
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
        applied_lod: Option<Tick>,
        saved_lod: Option<LodGroup3d>,
    ) -> Self {
        Self {
            applied_lod,
            saved_lod,
            entity,
            is_primitive: true,
            applied_layers,
            layers_overridden: false,
            camera_layers: None,
            applied_not_shadow_caster,
            caster_overridden: false,
            applied_not_shadow_receiver,
            receiver_overridden: false,
        }
    }

    pub(super) const fn attachment(entity: Entity, applied_layers: Option<RenderLayers>) -> Self {
        Self {
            entity,
            applied_lod: None,
            saved_lod: None,
            is_primitive: false,
            applied_layers,
            layers_overridden: false,
            camera_layers: Some(match applied_layers {
                Some(mask) => mask,
                None => RenderLayers::DEFAULT,
            }),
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
    source: Arc<ModelAsset>,
    request: ModelScene3d,
    assets: Arc<AssetSnapshot>,
    nodes: Vec<Entity>,
    roots: Vec<Entity>,
    owns_root_animation_binding: bool,
    owned_pose_buffer: Option<(Entity, Arc<nara_animation::CompiledSkinLayout>)>,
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
                    nara_scene::spatial::SPATIAL_PLUGIN_ID,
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
    app.insert_resource(nara_scene::ModelSceneColliderAuthority)?;
    app.init_resource::<Render3dPrepStats>()?;
    register_model_asset_loaders(app)?;
    PropertyAnimationLoader::register(app)?;
    register_skeletal_asset_loaders(app)?;
    app.add_systems(
        CoreStage::TaskUpdate,
        (source::hydrate, refresh, sync_render_properties)
            .chain()
            .in_set(ModelSceneUpdateSet)
            .in_set(nara_scene::spatial::SpatialTaskSet::Models)
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet),
    )?;
    app.add_systems(
        CoreStage::PostUpdate,
        sync_render_properties
            .in_set(nara_scene::spatial::SpatialConsumerSet::SyncRenderProperties),
    )?;
    Ok(())
}

#[derive(Component)]
struct WaitingForProducts;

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
            .remove::<(Attempt, ModelSceneFailure, WaitingForProducts)>();
    }
    let revisions = ModelRevisions::capture(world);
    let reconcile = world.get_resource::<ModelRevisions>() != Some(&revisions);
    fn collect<F: nara_ecs::bevy_ecs::query::QueryFilter>(
        world: &mut World,
    ) -> Vec<(Entity, ModelScene3d)> {
        world.query_filtered::<(Entity, &ModelScene3d, Option<&Attempt>), (Without<RejectedModelSource>, F)>()
            .iter(world).filter(|&(entity, request, attempt)| attempt.is_none_or(|attempt| {
                attempt.request != *request || !attempt.assets.is_current(world)
                    || (attempt.failed && reimport::socket_released(world, entity))
            })).map(|(entity, request, _)| (entity, request.clone())).collect()
    }
    let candidates = if reconcile {
        world.insert_resource(revisions);
        collect::<()>(world)
    } else {
        collect::<
            Or<(
                nara_ecs::Changed<ModelScene3d>,
                Without<Attempt>,
                With<WaitingForProducts>,
                With<ModelSceneFailure>,
            )>,
        >(world)
    };
    for (entity, request) in candidates {
        if world.get_entity(entity).is_err() {
            continue;
        }
        let mut assets = AssetSnapshot::new(world);
        let prepared = assets
            .resolve(world, &request, LoadMode::Deferred)
            .and_then(|ready| {
                ready
                    .then(|| {
                        let model = PreparedModel::prepare(world, &request)?;
                        let plan = plan_update(world, entity, &model, &request, &assets)?;
                        Ok((model, plan))
                    })
                    .transpose()
            });
        let attempt = Attempt {
            request,
            assets: Arc::new(assets),
            failed: prepared.is_err(),
        };
        match prepared {
            Ok(Some((model, plan))) => {
                if let Err(error) = publish(world, entity, model, plan, attempt) {
                    world
                        .entity_mut(entity)
                        .insert(ModelSceneFailure(error))
                        .remove::<WaitingForProducts>();
                }
            }
            Ok(None) => {
                world
                    .entity_mut(entity)
                    .insert((attempt, WaitingForProducts))
                    .remove::<ModelSceneFailure>();
            }
            Err(error) => {
                world
                    .entity_mut(entity)
                    .insert((attempt, ModelSceneFailure(error)))
                    .remove::<WaitingForProducts>();
            }
        }
    }
}

#[derive(Default)]
struct UpdatePlan {
    diff: ModelReimportDiff,
    patch: bool,
    sockets: Vec<(Entity, EntityUuid)>,
}

fn plan_update(
    world: &World,
    root: Entity,
    model: &PreparedModel,
    request: &ModelScene3d,
    assets: &AssetSnapshot,
) -> Result<UpdatePlan, ModelSceneError> {
    let Some(live) = world.get::<OwnedModelHierarchy>(root) else {
        return Ok(UpdatePlan::default());
    };
    let diff = live.diff(world, model, assets);
    let same = live.request.model == request.model;
    if same
        && let Some(conflict) = diff.conflicts.iter().find(|c| {
            matches!(c, ReimportConflict::PrimitiveOrder { .. })
                || !diff.topology_changes.is_empty()
        })
    {
        return Err(ModelSceneError::ReimportConflict(conflict.clone()));
    }
    let a = &live.request.overrides;
    let b = &request.overrides;
    let patch = same
        && diff.topology_changes.is_empty()
        && a.enable_cameras == b.enable_cameras
        && a.enable_shadows == b.enable_shadows
        && a.collider == b.collider
        && a.animation_root == b.animation_root
        && world
            .get::<ModelInstance3d>(root)
            .is_some_and(|i| i.nodes() == live.nodes);
    let sockets = if patch {
        Vec::new()
    } else {
        live.sockets(world, &model.source)?
    };
    Ok(UpdatePlan {
        diff,
        patch,
        sockets,
    })
}

fn sync_owned_pose_buffer(
    world: &mut World,
    animation_root: Option<Entity>,
    nodes: &[Entity],
    prev_owned: Option<(Entity, Arc<nara_animation::CompiledSkinLayout>)>,
    next_layout: Option<Arc<nara_animation::CompiledSkinLayout>>,
) -> Option<(Entity, Arc<nara_animation::CompiledSkinLayout>)> {
    let prev_owned = prev_owned.filter(|(entity, prev_layout)| {
        world
            .get::<nara_animation::SkinPoseBuffer3d>(*entity)
            .is_some_and(|buf| Arc::ptr_eq(buf.layout_arc(), prev_layout))
    });
    match next_layout {
        Some(layout) => {
            let target = animation_root?;
            if let Some((prev_entity, prev_layout)) = prev_owned {
                if prev_entity == target {
                    // Topology is unchanged during patch; keep the live pose buffer intact.
                    return Some((prev_entity, prev_layout));
                }
                world
                    .entity_mut(prev_entity)
                    .remove::<nara_animation::SkinPoseBuffer3d>();
            }
            if world
                .get::<nara_animation::SkinPoseBuffer3d>(target)
                .is_none()
            {
                let buffer = nara_animation::SkinPoseBuffer3d::from_layout(Arc::clone(&layout))
                    .with_scene_entities(nodes);
                world.entity_mut(target).insert(buffer);
                Some((target, layout))
            } else {
                None
            }
        }
        None => {
            if let Some((prev_entity, _)) = prev_owned {
                world
                    .entity_mut(prev_entity)
                    .remove::<nara_animation::SkinPoseBuffer3d>();
            }
            None
        }
    }
}

fn publish(
    world: &mut World,
    root: Entity,
    model: PreparedModel,
    plan: UpdatePlan,
    attempt: Attempt,
) -> Result<(), ModelSceneError> {
    let source = Arc::clone(&model.source);
    let request = attempt.request.clone();
    let assets = Arc::clone(&attempt.assets);
    if plan.patch {
        let next_pose_layout = model.patch(world, root);
        let animation_root = world
            .get::<ModelInstance3d>(root)
            .map(ModelInstance3d::animation_root);
        let (nodes, prev_owned) = {
            let live = world
                .get::<OwnedModelHierarchy>(root)
                .ok_or(ModelSceneError::MissingRoot(root))?;
            (live.nodes.clone(), live.owned_pose_buffer.clone())
        };
        let next_owned =
            sync_owned_pose_buffer(world, animation_root, &nodes, prev_owned, next_pose_layout);
        let mut live = world
            .get_mut::<OwnedModelHierarchy>(root)
            .ok_or(ModelSceneError::MissingRoot(root))?;
        live.source = source;
        live.request = request;
        live.assets = assets;
        live.owned_pose_buffer = next_owned;
        world
            .entity_mut(root)
            .insert((attempt, plan.diff))
            .remove::<(ModelSceneFailure, WaitingForProducts)>();
        return Ok(());
    }
    let spawned = model.spawn(world, root)?;
    let mut socket_targets = Vec::with_capacity(plan.sockets.len());
    for &(child, id) in &plan.sockets {
        let Some(target) = spawned.instance.node(id) else {
            for &node in spawned.instance.nodes() {
                if node != root && world.get_entity(node).is_ok() {
                    world.despawn(node);
                }
            }
            return Err(ModelSceneError::ReimportConflict(
                ReimportConflict::MissingSocket(id),
            ));
        };
        socket_targets.push((child, target));
    }
    for &(child, _) in &socket_targets {
        world
            .entity_mut(child)
            .remove::<nara_scene::spatial::ChildOf>();
    }
    retire(world, root);
    let SpawnedModel {
        instance,
        animations,
        character_rig,
        skeletal_clips,
        scene_pose_layout,
        root_properties,
        propagated,
    } = spawned;
    for (child, target) in socket_targets {
        world
            .entity_mut(child)
            .insert(nara_scene::spatial::ChildOf(target));
    }
    let animation_root = instance.animation_root();
    let owned_pose_buffer = if let Some(layout) = scene_pose_layout
        && world
            .get::<nara_animation::SkinPoseBuffer3d>(animation_root)
            .is_none()
    {
        let buffer = nara_animation::SkinPoseBuffer3d::from_layout(Arc::clone(&layout))
            .with_scene_entities(instance.nodes());
        world.entity_mut(animation_root).insert(buffer);
        Some((animation_root, layout))
    } else {
        None
    };
    let ownership = OwnedModelHierarchy {
        source,
        request,
        assets,
        nodes: instance.nodes().to_vec(),
        roots: instance.roots().to_vec(),
        owns_root_animation_binding: animation_root == root,
        owned_pose_buffer,
        root_properties,
        propagated,
    };
    let binding = AnimationTargetEntities::new(instance.bindings().clone());
    world.entity_mut(animation_root).insert(binding);
    let mut root_entity = world.entity_mut(root);
    root_entity
        .insert((instance, animations, ownership, attempt, plan.diff))
        .remove::<(ModelSceneFailure, WaitingForProducts)>();
    if let Some(character_rig) = character_rig {
        root_entity.insert(character_rig);
    } else {
        root_entity.remove::<ModelCharacterRig3d>();
    }
    if let Some(skeletal_clips) = skeletal_clips {
        root_entity.insert(skeletal_clips);
    } else {
        root_entity.remove::<ModelSkeletalClips3d>();
    }
    Ok(())
}

type Removed<T> = nara_ecs::RemovedComponents<'static, 'static, T>;
type PropertyChanges = nara_ecs::bevy_ecs::system::SystemState<(
    nara_ecs::Query<
        'static,
        'static,
        Entity,
        (
            With<OwnedModelHierarchy>,
            Or<(
                nara_ecs::Changed<RenderLayers>,
                nara_ecs::Changed<NotShadowCaster>,
                nara_ecs::Changed<NotShadowReceiver>,
                nara_ecs::Changed<LodGroup3d>,
                nara_ecs::Changed<LodSettings3d>,
            )>,
        ),
    >,
    Removed<RenderLayers>,
    Removed<NotShadowCaster>,
    Removed<NotShadowReceiver>,
    Removed<LodGroup3d>,
    Removed<LodSettings3d>,
)>;

fn same_lod_settings(a: Option<LodSettings3d>, b: Option<LodSettings3d>) -> bool {
    a == b
        || a.zip(b).is_some_and(|(a, b)| {
            a.shadow_lod == b.shadow_lod
                && a.transition_width.is_nan()
                && b.transition_width.is_nan()
        })
}

fn sync_render_properties(world: &mut World, changes: &mut PropertyChanges) {
    use nara_ecs::DetectChanges;
    let Ok((changed, mut layers, mut caster, mut receiver, mut lod, mut settings)) =
        changes.get(world)
    else {
        return;
    };
    let roots: Vec<_> = changed
        .iter()
        .chain(layers.read())
        .chain(caster.read())
        .chain(receiver.read())
        .chain(lod.read())
        .chain(settings.read())
        .collect();
    for root in roots {
        let Some(ownership) = world.get::<OwnedModelHierarchy>(root) else {
            continue;
        };
        let next = RootRenderProperties::from_world(world, root);
        if ownership.root_properties == next {
            continue;
        }
        let Some(mut ownership) = world.get_mut::<OwnedModelHierarchy>(root) else {
            continue;
        };
        let mut propagated = std::mem::take(&mut ownership.propagated);
        let previous = std::mem::replace(&mut ownership.root_properties, next.clone());
        let desired_layers = (next.layers != RenderLayers::DEFAULT).then_some(next.layers);
        for entry in &mut propagated {
            let Ok(mut child) = world.get_entity_mut(entry.entity) else {
                continue;
            };
            if entry.is_primitive
                && previous.lod != next.lod
                && child
                    .get_ref::<LodGroup3d>()
                    .map(|group| group.last_changed())
                    == entry.applied_lod
            {
                // Keep the automatic bands only while a root override masks them.
                if previous.lod.is_none() {
                    entry.saved_lod = child.get::<LodGroup3d>().cloned();
                }
                if let Some(group) = next.lod.clone().or_else(|| entry.saved_lod.take()) {
                    child.insert(group);
                } else {
                    child.remove::<LodGroup3d>();
                }
                entry.applied_lod = child
                    .get_ref::<LodGroup3d>()
                    .map(|group| group.last_changed());
            }
            if entry.is_primitive
                && !same_lod_settings(previous.settings, next.settings)
                && same_lod_settings(child.get::<LodSettings3d>().copied(), previous.settings)
            {
                if let Some(settings) = next.settings {
                    child.insert(settings);
                } else {
                    child.remove::<LodSettings3d>();
                }
            }
            if let Some(last) = entry.camera_layers
                && child.contains::<ModelCamera3d>()
                && let Some(mut camera) = child.get_mut::<Camera>()
            {
                if camera.render_layers != last {
                    // The physical mask has independent ownership from the drawable component.
                    entry.camera_layers = None;
                } else if next.layers != last {
                    camera.render_layers = next.layers;
                    entry.camera_layers = Some(next.layers);
                }
            }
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
            ownership.propagated = propagated;
        }
    }
}

fn retire(world: &mut World, root: Entity) {
    let ownership = {
        let mut entity = world.entity_mut(root);
        let Some(ownership) = entity.take::<OwnedModelHierarchy>() else {
            return;
        };
        entity.remove::<(
            ModelInstance3d,
            ModelAnimations,
            ModelCharacterRig3d,
            ModelSkeletalClips3d,
            ModelReimportDiff,
        )>();
        if ownership.owns_root_animation_binding {
            entity.remove::<AnimationTargetEntities>();
        }
        ownership
    };
    if let Some((pose_entity, layout)) = ownership.owned_pose_buffer
        && world
            .get::<nara_animation::SkinPoseBuffer3d>(pose_entity)
            .is_some_and(|buf| Arc::ptr_eq(buf.layout_arc(), &layout))
    {
        world
            .entity_mut(pose_entity)
            .remove::<nara_animation::SkinPoseBuffer3d>();
    }
    for child in ownership.roots {
        world.despawn(child);
    }
}
