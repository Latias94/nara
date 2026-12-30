use nara_asset::{
    AssetError, AssetHandleId, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates,
    AssetVersion, Assets, Handle, LoadState, RuntimeAssetSource, is_runtime_asset_resident,
};
use nara_core::AssetId;
use nara_ecs::World;

use super::{
    ActivationKind, CookedScene, PendingScene, PreparedScene, SceneAsset, SceneDependencies,
    SceneError, SceneInstanceId, SceneInstantiateOptions, SceneLoadProgress, SceneLoadState,
    SceneManager, ScenePreloadId, SceneRegistry, SceneValidator, dependencies::load_state,
    instantiate_pending,
};

impl SceneLoadProgress {
    fn from_load_state(state: SceneLoadState) -> Self {
        match state {
            SceneLoadState::LoadingScene => Self::LoadingScene,
            SceneLoadState::LoadingDependencies { loaded, total } => {
                Self::LoadingDependencies { loaded, total }
            }
            SceneLoadState::Preparing { .. }
            | SceneLoadState::PendingPublish
            | SceneLoadState::Ready => Self::Ready,
            SceneLoadState::Retiring { .. } | SceneLoadState::Unloaded => Self::Stale,
            SceneLoadState::Failed(message) => Self::Failed(message),
        }
    }
}

pub(super) struct PreloadStamp {
    source_generation: u64,
    scene_slot: Option<(Handle<SceneAsset>, AssetSlotRevision)>,
}

impl PreloadStamp {
    pub(super) fn validate(&self, world: &World, scene_id: AssetId) -> Result<(), SceneError> {
        if world.resource::<AssetServer>().runtime_source_generation() != self.source_generation
            || self.scene_slot.as_ref().is_some_and(|(handle, revision)| {
                world
                    .get_resource::<Assets<SceneAsset>>()
                    .is_none_or(|assets| assets.slot_revision(*handle) != *revision)
            })
        {
            return Err(SceneError::PreloadStale { scene_id });
        }
        Ok(())
    }
}

pub(crate) struct SceneRetryStamp {
    source_generation: u64,
    versions: Vec<(AssetHandleId, Option<AssetVersion>)>,
}

impl SceneRetryStamp {
    pub(crate) fn changed(&self, server: &AssetServer, states: &AssetStates) -> bool {
        self.source_generation != server.runtime_source_generation()
            || self
                .versions
                .iter()
                .any(|&(handle, version)| states.version(handle) != version)
    }
}

pub(super) struct Preload {
    scene_id: AssetId,
    progress: SceneLoadProgress,
    request: Option<PendingScene>,
    failure: Option<SceneRetryStamp>,
}

impl Preload {
    pub(super) fn advance(&mut self, world: &mut World, source_generation: u64) {
        let Some(request) = &mut self.request else {
            return;
        };
        request.preload.get_or_insert(PreloadStamp {
            source_generation,
            scene_slot: None,
        });
        let result = if self.progress == SceneLoadProgress::Ready {
            request
                .ready_preload(world, self.scene_id)
                .map(|_| SceneLoadState::Ready)
        } else {
            request
                .advance(world, self.scene_id)
                .map(|progress| match progress {
                    Progress::Loading(state) => state,
                    Progress::Ready(_) => SceneLoadState::Ready,
                })
        };
        self.progress = match result {
            Ok(state) => SceneLoadProgress::from_load_state(state),
            Err(error) => {
                let progress = match error {
                    SceneError::PreloadStale { .. } | SceneError::DependencyChanged { .. } => {
                        SceneLoadProgress::Stale
                    }
                    error => {
                        self.failure = Some(request.retry_stamp(world));
                        SceneLoadProgress::Failed(error.to_string())
                    }
                };
                self.request = None;
                progress
            }
        };
    }
}

impl SceneManager {
    /// Queues asset preparation against the mount in use when the scene update starts the request.
    /// An explicit activation is required to create an instance.
    #[must_use]
    pub fn preload_scene(&mut self, scene_id: AssetId) -> ScenePreloadId {
        self.preload_with_options(scene_id, SceneInstantiateOptions::default())
    }

    pub(super) fn preload_with_options(
        &mut self,
        scene_id: AssetId,
        options: SceneInstantiateOptions,
    ) -> ScenePreloadId {
        let Some(id) = self.next_id() else {
            let failed = ScenePreloadId(0);
            self.preloads.insert(
                failed,
                Preload {
                    scene_id,
                    progress: SceneLoadProgress::Failed("scene instance IDs exhausted".into()),
                    request: None,
                    failure: None,
                },
            );
            return failed;
        };
        let preload = ScenePreloadId(id);
        self.preloads.insert(
            preload,
            Preload {
                scene_id,
                progress: SceneLoadProgress::LoadingScene,
                request: Some(PendingScene {
                    options,
                    ..PendingScene::default()
                }),
                failure: None,
            },
        );
        preload
    }

    /// Reports the last observed progress. Failed and stale requests can be removed with
    /// [`Self::cancel_preload`].
    #[must_use]
    pub fn preload_progress(&self, preload: ScenePreloadId) -> Option<&SceneLoadProgress> {
        self.preloads.get(&preload).map(|entry| &entry.progress)
    }

    /// Removes the preload request. Asset loads already submitted to `AssetServer` may be shared
    /// by other callers and can still publish.
    pub fn cancel_preload(&mut self, preload: ScenePreloadId) -> bool {
        self.preloads.remove(&preload).is_some()
    }

    pub(crate) fn take_failed_preload_inputs(
        &mut self,
        preload: ScenePreloadId,
    ) -> Option<SceneRetryStamp> {
        self.preloads.remove(&preload)?.failure
    }

    /// Consumes a ready preload and queues an additive instance for the next scene update.
    /// The scene update rechecks the preload and runs activation validation. Track the instance
    /// with [`Self::state`] and unload it with [`Self::despawn_scene`].
    pub fn add_preloaded_scene(
        &mut self,
        preload: ScenePreloadId,
    ) -> Result<SceneInstanceId, SceneError> {
        self.queue_preloaded(preload, false, None)
    }

    pub(crate) fn add_partition_scene(
        &mut self,
        preload: ScenePreloadId,
        region: nara_scene_data::RegionId,
    ) -> Result<SceneInstanceId, SceneError> {
        let (scene_id, request) = self.take_preloaded(preload)?;
        if scene_id != region.scene {
            return Err(SceneError::ActivationCancelled { scene_id });
        }
        self.queue_region(region, request)
    }

    fn queue_region(
        &mut self,
        region: nara_scene_data::RegionId,
        mut request: PendingScene,
    ) -> Result<SceneInstanceId, SceneError> {
        if let Some(&existing) = self.region_instances.get(&region) {
            return Ok(existing);
        }
        let instance = self.reserve_region_instance(region.scene, Some(region))?;
        request.authored_world_space = true;
        request.region = Some(region);
        request.generation = instance.raw();
        self.pending.insert(instance, request);
        Ok(instance)
    }

    /// Queues an additive region-backed scene instance with an immutable 3D
    /// [`nara_scene_data::RegionId`] and monotonic instance generation, participating in
    /// off-world budgeted preparation, pre-`Ready` ledger restoration, lifecycle events, and
    /// [`crate::SceneActivationGate`].
    pub fn load_region_scene(&mut self, region: nara_scene_data::RegionId) -> SceneInstanceId {
        self.queue_region(region, PendingScene::default())
            .unwrap_or(SceneInstanceId(0))
    }

    /// Consumes a ready preload and queues a replacement for the main scene. Like
    /// [`Self::switch_scene`], this preserves the current main scene until validation succeeds.
    /// Reports activation failures through the returned instance's [`Self::state`].
    pub fn switch_to_preloaded_scene(
        &mut self,
        preload: ScenePreloadId,
    ) -> Result<SceneInstanceId, SceneError> {
        self.queue_preloaded(preload, true, None)
    }

    /// Runs application validation on a preloaded replacement before committing the switch.
    pub fn switch_to_preloaded_scene_validated(
        &mut self,
        preload: ScenePreloadId,
        validate: impl FnOnce(&PreparedScene<'_>) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<SceneInstanceId, SceneError> {
        self.queue_preloaded(preload, true, Some(Box::new(validate)))
    }

    fn queue_preloaded(
        &mut self,
        preload: ScenePreloadId,
        switch: bool,
        validate: Option<SceneValidator>,
    ) -> Result<SceneInstanceId, SceneError> {
        let (scene_id, mut request) = self.take_preloaded(preload)?;
        let instance = self.reserve_instance(scene_id)?;
        request.validate = validate;
        self.pending.insert(instance, request);
        if switch {
            self.begin_switch(instance);
        }
        Ok(instance)
    }

    fn take_preloaded(
        &mut self,
        preload: ScenePreloadId,
    ) -> Result<(AssetId, PendingScene), SceneError> {
        let entry = self
            .preloads
            .get_mut(&preload)
            .ok_or(SceneError::UnknownPreload { preload })?;
        let scene_id = entry.scene_id;
        match &entry.progress {
            SceneLoadProgress::Ready => {}
            SceneLoadProgress::Stale => return Err(SceneError::PreloadStale { scene_id }),
            SceneLoadProgress::Failed(message) => {
                return Err(SceneError::PreloadFailed {
                    scene_id,
                    message: message.clone(),
                });
            }
            SceneLoadProgress::LoadingScene | SceneLoadProgress::LoadingDependencies { .. } => {
                return Err(SceneError::PreloadNotReady { preload });
            }
        }
        let request = entry
            .request
            .take()
            .ok_or(SceneError::PreloadNotReady { preload })?;
        self.preloads.remove(&preload);
        Ok((scene_id, request))
    }

    pub(super) fn preload_total(&self, preload: ScenePreloadId) -> usize {
        self.preloads
            .get(&preload)
            .and_then(|entry| entry.request.as_ref())
            .and_then(|request| request.prepared.as_ref())
            .map_or(1, |(_, dependencies)| dependencies.progress_total())
    }
}

/// Commits a ready replacement at the scene update boundary and returns its predecessor.
pub(super) fn activate_preload(
    world: &mut World,
    preload: ScenePreloadId,
) -> Result<(Option<SceneInstanceId>, SceneInstanceId), SceneError> {
    let (scene_id, mut request) = world
        .resource_mut::<SceneManager>()
        .take_preloaded(preload)?;
    let asset = request.ready_preload(world, scene_id)?.clone();
    let previous = world.resource::<SceneManager>().main_instance();
    let instance = instantiate_pending(
        world,
        None,
        scene_id,
        &asset,
        &mut request,
        ActivationKind::Transition,
    )?;
    Ok((previous, instance))
}

pub(super) enum Progress {
    Loading(SceneLoadState),
    Ready(SceneAsset),
}

impl PendingScene {
    pub(super) fn retry_stamp(&self, world: &World) -> SceneRetryStamp {
        let states = world.resource::<AssetStates>();
        let handles = self.scene.into_iter().map(Handle::id).chain(
            self.prepared
                .iter()
                .flat_map(|(_, dependencies)| dependencies.handles()),
        );
        SceneRetryStamp {
            source_generation: world.resource::<AssetServer>().runtime_source_generation(),
            versions: handles
                .map(|handle| (handle, states.version(handle)))
                .collect(),
        }
    }

    fn check_preload(&self, world: &World, scene_id: AssetId) -> Result<(), SceneError> {
        self.preload
            .as_ref()
            .map_or(Ok(()), |stamp| stamp.validate(world, scene_id))
    }

    pub(super) fn ready_preload(
        &self,
        world: &World,
        scene_id: AssetId,
    ) -> Result<&SceneAsset, SceneError> {
        self.check_preload(world, scene_id)?;
        self.prepared
            .as_ref()
            .filter(|(_, dependencies)| dependencies.validate_ready(world).is_ok())
            .map(|(asset, _)| asset)
            .ok_or(SceneError::PreloadStale { scene_id })
    }

    pub(super) fn advance(
        &mut self,
        world: &mut World,
        scene_id: AssetId,
    ) -> Result<Progress, SceneError> {
        self.check_preload(world, scene_id)?;
        if self.prepared.is_none() {
            let root = AssetProductRef::primary(scene_id);
            self.root_pin
                .get_or_insert_with(|| world.resource::<AssetServer>().acquire_lease(root));
            let scene_requested_now = self.scene.is_none();
            let handle = match self.scene {
                Some(handle) => handle,
                None => *self
                    .scene
                    .insert(world.resource_mut::<AssetServer>().load_id(scene_id)?),
            };
            if !is_runtime_asset_resident(world, handle.id()) {
                if !scene_requested_now {
                    match load_state(world, root, handle.id())? {
                        Some(LoadState::Loaded | LoadState::Removed) => {
                            return Err(SceneError::LoadFailed {
                                reference: root,
                                message: "the target scene is no longer resident".into(),
                            });
                        }
                        Some(LoadState::NotResident { reference })
                            if self.prefetches.advance(world, *reference)? =>
                        {
                            world
                                .resource_mut::<AssetServer>()
                                .load_id::<SceneAsset>(scene_id)?;
                        }
                        _ => {}
                    }
                }
                return Ok(Progress::Loading(SceneLoadState::LoadingScene));
            }
            let asset = resident_scene(world, scene_id, handle)?;
            if let Some(preload) = &mut self.preload {
                preload.scene_slot = Some((
                    handle,
                    world.resource::<Assets<SceneAsset>>().slot_revision(handle),
                ));
            }
            self.preload_source = world.get_resource::<RuntimeAssetSource>().cloned();
            let dependencies = SceneDependencies::new(
                world,
                root,
                asset.asset_dependencies(),
                true,
                self.options.skip_unregistered_dependencies,
                self.root_pin
                    .take()
                    .expect("scene request owns a root lease"),
                crate::runtime::dependency_validation::optional_scene_products(world, &asset)?,
            )?;
            self.prepared = Some((asset, dependencies));
        }
        let (asset, dependencies) = self
            .prepared
            .as_mut()
            .expect("scene snapshot before dependency loading");
        let (loaded, total) = dependencies
            .advance(world, Some(&mut self.prefetches))
            .or_else(|error| {
                if matches!(
                    error,
                    SceneError::Request(
                        AssetError::WrongRuntimeKind { .. }
                            | AssetError::WrongRuntimeProductKind { .. }
                    )
                ) {
                    let scene = CookedScene::parse(asset.bytes())?;
                    world.resource::<SceneRegistry>().prepare_with_policy(
                        &scene,
                        scene_id,
                        world.get_resource::<RuntimeAssetSource>(),
                        self.preload_source.as_ref(),
                        self.options.unknown_components,
                    )?;
                }
                Err(error)
            })?;
        if loaded == total {
            dependencies.validate_ready(world)?;
            self.prefetches = Default::default();
            Ok(Progress::Ready(asset.clone()))
        } else {
            Ok(Progress::Loading(SceneLoadState::LoadingDependencies {
                loaded,
                total,
            }))
        }
    }
}

pub(super) fn resident_scene(
    world: &World,
    id: AssetId,
    handle: Handle<SceneAsset>,
) -> Result<SceneAsset, SceneError> {
    world
        .resource::<Assets<SceneAsset>>()
        .get(handle)
        .cloned()
        .ok_or_else(|| SceneError::LoadFailed {
            reference: AssetProductRef::primary(id),
            message: "the published scene is no longer resident".into(),
        })
}
