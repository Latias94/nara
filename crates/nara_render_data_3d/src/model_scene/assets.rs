use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    sync::{Arc, Weak},
};

use nara_animation::{PoseDatabaseAsset, PropertyAnimationClip, SkeletalClipAsset};
use nara_asset::{
    Asset, AssetError, AssetHandleId, AssetLoadError, AssetProductRef, AssetResolver, AssetServer,
    AssetSlot, AssetSlotRevision, AssetState, AssetStates, AssetVersion, Assets, Handle, LoadState,
    NpakEntryKind,
    image::ImageAsset,
    load_asset_product_sync,
    model::{CharacterRigAsset, Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset},
};
use nara_ecs::{Resource, World};

use super::{ModelScene3d, ModelSceneError};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadMode {
    Deferred,
    Immediate,
}

/// Events include failed loads. Store revisions also cover direct edits and eviction.
#[derive(Resource, PartialEq)]
pub(super) struct ModelRevisions {
    mount: Option<u64>,
    events: Option<u64>,
    stores: [Option<AssetSlotRevision>; 9],
}

impl ModelRevisions {
    pub(super) fn capture(world: &World) -> Self {
        fn revision<T: Asset>(world: &World) -> Option<AssetSlotRevision> {
            world
                .get_resource::<Assets<T>>()
                .map(Assets::store_revision)
        }
        Self {
            mount: mount_generation(world),
            events: world
                .get_resource::<nara_asset::AssetEvents>()
                .map(nara_asset::AssetEvents::sequence),
            stores: [
                revision::<ModelAsset>(world),
                revision::<MeshAsset>(world),
                revision::<Material3dAsset>(world),
                revision::<ImageAsset>(world),
                revision::<PropertyAnimationClip>(world),
                revision::<SkeletonAsset>(world),
                revision::<CharacterRigAsset>(world),
                revision::<SkeletalClipAsset>(world),
                revision::<PoseDatabaseAsset>(world),
            ],
        }
    }
}

pub(super) struct AssetSnapshot {
    mount: Option<u64>,
    assets: HashMap<ModelAssetHandle, AssetAvailability>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ModelAssetHandle {
    Model(Handle<ModelAsset>),
    Mesh(Handle<MeshAsset>),
    Skeleton(Handle<SkeletonAsset>),
    Animation(Handle<PropertyAnimationClip>),
    Material(Handle<Material3dAsset>),
    Image(Handle<ImageAsset>),
    CharacterRig(Handle<CharacterRigAsset>),
    SkeletalClip(Handle<SkeletalClipAsset>),
    PoseDatabase(Handle<PoseDatabaseAsset>),
}

impl ModelAssetHandle {
    fn id(self) -> AssetHandleId {
        match self {
            Self::Model(handle) => handle.id(),
            Self::Mesh(handle) => handle.id(),
            Self::Skeleton(handle) => handle.id(),
            Self::Animation(handle) => handle.id(),
            Self::Material(handle) => handle.id(),
            Self::Image(handle) => handle.id(),
            Self::CharacterRig(handle) => handle.id(),
            Self::SkeletalClip(handle) => handle.id(),
            Self::PoseDatabase(handle) => handle.id(),
        }
    }

    fn revision(self, world: &World) -> Option<AssetSlotRevision> {
        match self {
            Self::Model(handle) => resident_revision(world, handle),
            Self::Mesh(handle) => resident_revision(world, handle),
            Self::Skeleton(handle) => resident_revision(world, handle),
            Self::Animation(handle) => resident_revision(world, handle),
            Self::Material(handle) => resident_revision(world, handle),
            Self::Image(handle) => resident_revision(world, handle),
            Self::CharacterRig(handle) => resident_revision(world, handle),
            Self::SkeletalClip(handle) => resident_revision(world, handle),
            Self::PoseDatabase(handle) => resident_revision(world, handle),
        }
    }
}

#[derive(PartialEq)]
enum AssetAvailability {
    Resident(AssetSlotRevision),
    Unavailable(Option<(AssetVersion, LoadState)>),
}

impl AssetSnapshot {
    pub(super) fn new(world: &World) -> Self {
        Self {
            mount: mount_generation(world),
            assets: HashMap::new(),
        }
    }

    pub(super) fn changes(&self, incoming: &Self, diff: &mut super::ModelReimportDiff) {
        for &handle in self.assets.keys().chain(incoming.assets.keys()) {
            if self.assets.get(&handle) == incoming.assets.get(&handle) {
                continue;
            }
            let changes = match handle {
                ModelAssetHandle::Image(_) => &mut diff.texture_changes,
                ModelAssetHandle::Material(_) => &mut diff.material_changes,
                ModelAssetHandle::Animation(_)
                | ModelAssetHandle::SkeletalClip(_)
                | ModelAssetHandle::PoseDatabase(_) => &mut diff.animation_clip_changes,
                ModelAssetHandle::CharacterRig(_) => &mut diff.character_rig_changes,
                _ => continue,
            };
            changes.insert(super::ProductChange::Resident(handle.id()));
        }
    }

    pub(super) fn images_ready(&self, world: &World) -> bool {
        self.assets.keys().all(|handle| {
            !matches!(handle, ModelAssetHandle::Image(_)) || handle.revision(world).is_some()
        })
    }

    pub(super) fn is_current(&self, world: &World) -> bool {
        self.mount == mount_generation(world)
            && self.assets.iter().all(|(&handle, observed)| {
                match (observed, handle.revision(world)) {
                    (AssetAvailability::Resident(previous), Some(current)) => *previous == current,
                    (AssetAvailability::Unavailable(previous), None) => {
                        previous.as_ref().map(|(version, state)| (*version, state))
                            == asset_state(world, handle.id())
                                .map(|state| (state.version(), state.load_state()))
                            && !previous.as_ref().is_some_and(|(_, state)| {
                                world
                                    .get_resource::<AssetServer>()
                                    .is_some_and(|server| server.can_resume_deferred_load(state))
                            })
                    }
                    _ => false,
                }
            })
    }

    pub(super) fn resolve(
        &mut self,
        world: &mut World,
        request: &ModelScene3d,
        mode: LoadMode,
    ) -> Result<bool, ModelSceneError> {
        if mode == LoadMode::Deferred {
            AssetResolver::request(world, &AssetSlot::Handle(request.model))
                .map_err(AssetLoadError::from)?;
            for material in request
                .overrides
                .material
                .into_iter()
                .chain(request.overrides.primitive_materials.values().copied())
            {
                AssetResolver::request(world, &AssetSlot::Handle(material))
                    .map_err(AssetLoadError::from)?;
            }
        }
        let model_ready = self.record(world, ModelAssetHandle::Model(request.model));
        if !model_ready {
            let id = request.model.id();
            if let Some(LoadState::Failed { message }) =
                asset_state(world, id).map(AssetState::load_state)
            {
                return Err(ModelSceneError::FailedModel {
                    id,
                    message: message.clone(),
                });
            }
            if mode == LoadMode::Immediate {
                return Err(ModelSceneError::MissingModel(id));
            }
        }

        let mut products = ProductLoads {
            snapshot: self,
            mode,
            waiting: !model_ready,
            requested: HashSet::new(),
        };
        let overrides = &request.overrides;
        for material in overrides
            .material
            .into_iter()
            .chain(overrides.primitive_materials.values().copied())
        {
            if products.ready(world, ModelAssetHandle::Material(material))? {
                products.material_images(world, material)?;
            }
        }
        let dependencies = if let Some(model) = value(world, request.model) {
            if let Some(id) = overrides.animation_root
                && !model.nodes().iter().any(|node| node.id == id)
            {
                return Err(ModelSceneError::AnimationRoot(id));
            }
            let mut unmatched: HashSet<_> = overrides.primitive_materials.keys().copied().collect();
            let mut needed = HashSet::new();
            for node in model.nodes() {
                for (slot, primitive) in node.primitives.iter().enumerate() {
                    if !unmatched.remove(&super::ModelPrimitiveKey {
                        node: node.id,
                        slot,
                    }) && overrides.material.is_none()
                        && let Some(reference) = primitive.material
                    {
                        needed.insert(reference);
                    }
                }
            }
            if let Some(key) = unmatched.into_iter().min() {
                return Err(ModelSceneError::UnknownPrimitive(key));
            }
            model
                .dependencies()
                .filter(|(reference, kind)| {
                    *kind != NpakEntryKind::Material3d || needed.contains(reference)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        // Request all known links in this update, including textures from already resident materials.
        for (reference, kind) in dependencies {
            match kind {
                NpakEntryKind::Mesh => {
                    products.link(world, reference, ModelAssetHandle::Mesh)?;
                }
                NpakEntryKind::Skeleton => {
                    products.link(world, reference, ModelAssetHandle::Skeleton)?;
                }
                NpakEntryKind::PropertyAnimation => {
                    products.link(world, reference, ModelAssetHandle::Animation)?;
                }
                NpakEntryKind::CharacterRig => {
                    products.link(world, reference, ModelAssetHandle::CharacterRig)?;
                }
                NpakEntryKind::SkeletalClip => {
                    products.link(world, reference, ModelAssetHandle::SkeletalClip)?;
                }
                NpakEntryKind::PoseDatabase => {
                    if let Some(db) =
                        products.link(world, reference, ModelAssetHandle::PoseDatabase)?
                    {
                        products.pose_database_hot_clips(world, db)?;
                    }
                }
                NpakEntryKind::Material3d => {
                    if overrides.material.is_none()
                        && let Some(material) =
                            products.link(world, reference, ModelAssetHandle::Material)?
                    {
                        products.material_images(world, material)?;
                    }
                }
                _ => return Err(AssetLoadError::from(AssetError::MissingKindLoader(kind)).into()),
            }
        }
        Ok(!products.waiting)
    }

    fn record(&mut self, world: &World, handle: ModelAssetHandle) -> bool {
        let revision = handle.revision(world);
        let ready = revision.is_some();
        let observed = revision.map_or_else(
            || {
                AssetAvailability::Unavailable(
                    asset_state(world, handle.id())
                        .map(|state| (state.version(), state.load_state().clone())),
                )
            },
            AssetAvailability::Resident,
        );
        self.assets.insert(handle, observed);
        ready
    }
}

struct ProductLoads<'a> {
    snapshot: &'a mut AssetSnapshot,
    mode: LoadMode,
    waiting: bool,
    requested: HashSet<(AssetProductRef, TypeId)>,
}

impl ProductLoads<'_> {
    fn link<T: Asset>(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
        typed: fn(Handle<T>) -> ModelAssetHandle,
    ) -> Result<Option<Handle<T>>, ModelSceneError> {
        if !self.requested.insert((reference, TypeId::of::<T>())) {
            return Ok(None);
        }
        let handle = match self.mode {
            LoadMode::Deferred => {
                AssetResolver::request_linked(world, &AssetSlot::Product(reference))
                    .map_err(AssetLoadError::from)?
                    .ok_or(AssetLoadError::MissingPlugin)?
            }
            LoadMode::Immediate => match linked_handle(world, reference) {
                Ok(handle) if value(world, handle).is_some() => handle,
                _ => load_asset_product_sync(world, reference)?,
            },
        };
        Ok(self.ready(world, typed(handle))?.then_some(handle))
    }

    fn ready(&mut self, world: &World, handle: ModelAssetHandle) -> Result<bool, ModelSceneError> {
        if self.snapshot.record(world, handle) {
            return Ok(true);
        }
        let id = handle.id();
        if let Some(LoadState::Failed { message }) =
            asset_state(world, id).map(AssetState::load_state)
        {
            return Err(ModelSceneError::FailedProduct {
                id,
                message: message.clone(),
            });
        }
        if self.mode == LoadMode::Immediate {
            return Err(ModelSceneError::MissingProduct(id));
        }
        self.waiting = true;
        Ok(false)
    }

    fn material_images(
        &mut self,
        world: &mut World,
        handle: Handle<Material3dAsset>,
    ) -> Result<(), ModelSceneError> {
        let material = value(world, handle).ok_or(ModelSceneError::MissingProduct(handle.id()))?;
        let images: Vec<_> = material.dependencies().map(|(image, _)| image).collect();
        for image in images {
            self.link(world, image, ModelAssetHandle::Image)?;
        }
        Ok(())
    }

    fn pose_database_hot_clips(
        &mut self,
        world: &mut World,
        handle: Handle<PoseDatabaseAsset>,
    ) -> Result<(), ModelSceneError> {
        let db = value(world, handle).ok_or(ModelSceneError::MissingProduct(handle.id()))?;
        let hot_clips: Vec<_> = db.hot_clips().to_vec();
        for hot_clip in hot_clips {
            self.link(world, hot_clip, ModelAssetHandle::SkeletalClip)?;
        }
        Ok(())
    }
}

pub(super) fn mount_generation(world: &World) -> Option<u64> {
    world
        .get_resource::<AssetServer>()
        .map(AssetServer::runtime_source_generation)
}

fn asset_state(world: &World, id: AssetHandleId) -> Option<&AssetState> {
    world.get_resource::<AssetStates>()?.state(id)
}

pub(super) fn value<T: Asset>(world: &World, handle: Handle<T>) -> Option<&T> {
    world.get_resource::<Assets<T>>()?.get(handle)
}

fn resident_revision<T: Asset>(world: &World, handle: Handle<T>) -> Option<AssetSlotRevision> {
    let assets = world.get_resource::<Assets<T>>()?;
    assets
        .contains_id(handle.id())
        .then(|| assets.slot_revision(handle))
}

pub(super) fn linked_handle<T: Asset>(
    world: &World,
    reference: AssetProductRef,
) -> Result<Handle<T>, ModelSceneError> {
    let server = world
        .get_resource::<AssetServer>()
        .ok_or(AssetLoadError::MissingPlugin)?;
    server
        .get_product_handle(reference)
        .ok_or_else(|| AssetLoadError::NotFound { reference }.into())
}

#[derive(Resource)]
struct Snapshots<T: Asset>(HashMap<AssetHandleId, (AssetSlotRevision, Weak<T>)>);

impl<T: Asset> Default for Snapshots<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

pub(crate) fn share<T: Asset + Clone>(
    world: &mut World,
    handle: Handle<T>,
) -> Result<Arc<T>, ModelSceneError> {
    world.init_resource::<Snapshots<T>>();
    world.resource_scope(|world, mut cache: nara_ecs::Mut<Snapshots<T>>| {
        let assets = world
            .get_resource::<Assets<T>>()
            .ok_or(ModelSceneError::MissingProduct(handle.id()))?;
        let value = assets
            .get(handle)
            .ok_or(ModelSceneError::MissingProduct(handle.id()))?;
        let current = assets.slot_revision(handle);
        if let Some((revision, value)) = cache.0.get(&handle.id())
            && *revision == current
            && let Some(value) = value.upgrade()
        {
            return Ok(value);
        }
        cache.0.retain(|_, (_, value)| value.strong_count() != 0);
        let value = Arc::new(value.clone());
        cache
            .0
            .insert(handle.id(), (current, Arc::downgrade(&value)));
        Ok(value)
    })
}
