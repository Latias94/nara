use std::collections::{BTreeMap, BTreeSet};

use manager::{ReloadMode, ReloadScene};
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{
    AssetLoadError, AssetLoadSet, AssetProductRef, AssetReloaded, AssetServer, AssetStates, Assets,
    LoadState, ProjectReloadBatch, ProjectReloadCommit, ProjectReloadConsumer,
    ProjectReloadValidation,
    sync::{ReloadConsumerProof, ReloadSyncCoordinator, ReloadSyncReason, record_consumer_outcome},
};
use nara_core::AssetId;
use nara_ecs::{IntoScheduleConfigs, Message, Messages, On, Res, ResMut, Resource, World};

use super::{
    PreparedScene, SCENE_PLUGIN_ID, SceneAsset, SceneError, SceneInstanceId, SceneManager,
    SceneUpdateSet, manager,
};

type PrepareCandidate = fn(&World, AssetId, SceneAsset) -> Result<SceneAsset, String>;
type ValidateCandidate = fn(&PreparedScene<'_>) -> Result<(), String>;
type ValidateDependencies = fn(&World, &PreparedScene<'_>) -> Result<(), String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotReloadInstancePolicy {
    /// Capture game state and restore it on the replacement.
    PreserveSnapshot,
    /// Keep the live entity graph and publish updated products through existing handles.
    RefreshProductsOnly,
    RebuildInstance,
    /// Publish the candidate for future loads and leave this instance running.
    DeferUntilNextLoad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotReloadInstanceDecision {
    Apply {
        instance: SceneInstanceId,
        policy: HotReloadInstancePolicy,
    },
    Deferred {
        instance: SceneInstanceId,
        pending_revision: u64,
    },
    Rejected {
        instance: SceneInstanceId,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneHotReloadImpactPlan {
    pub scene_id: AssetId,
    pub candidate_revision: u64,
    /// In ascending order of the original instance IDs.
    pub decisions: Vec<HotReloadInstanceDecision>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HotReloadRejection(pub String);

/// Owns the game snapshot until its replacement is ready. Receives the new instance ID.
pub type HotReloadRestore = Box<dyn FnOnce(&mut World, SceneInstanceId)>;

pub trait HotReloadStatePreserver: Send + Sync + 'static {
    /// A veto affects only this instance. Planning can run more than once for a candidate.
    fn validate(
        &self,
        _world: &World,
        _instance: SceneInstanceId,
        _candidate: &SceneAsset,
        _candidate_revision: u64,
    ) -> Result<(), HotReloadRejection> {
        Ok(())
    }

    /// Capture before any sibling is retired. All fallible checks belong in `validate`.
    fn capture(&self, world: &World, instance: SceneInstanceId) -> HotReloadRestore;
}

/// Per-instance overrides follow successful replacements. Unregistered additive instances
/// retain their authored scene snapshot, and the main scene reloads on content changes.
#[derive(Default, Resource)]
pub struct SceneHotReloadCoordinator {
    policies: BTreeMap<SceneInstanceId, HotReloadInstancePolicy>,
    preservers: BTreeMap<SceneInstanceId, Box<dyn HotReloadStatePreserver>>,
    deferred: BTreeMap<SceneInstanceId, u64>,
    plans: BTreeMap<AssetId, SceneHotReloadImpactPlan>,
}

impl SceneHotReloadCoordinator {
    pub fn set_policy(&mut self, instance: SceneInstanceId, policy: HotReloadInstancePolicy) {
        self.policies.insert(instance, policy);
    }

    /// Enable snapshot preservation. A subsequent policy change retains the validation hook.
    pub fn set_preserver(
        &mut self,
        instance: SceneInstanceId,
        preserver: impl HotReloadStatePreserver,
    ) {
        self.set_policy(instance, HotReloadInstancePolicy::PreserveSnapshot);
        self.preservers.insert(instance, Box::new(preserver));
    }

    pub fn clear_policy(&mut self, instance: SceneInstanceId) {
        self.policies.remove(&instance);
        self.preservers.remove(&instance);
        self.deferred.remove(&instance);
    }

    pub fn pending_revision(&self, instance: SceneInstanceId) -> Option<u64> {
        self.deferred.get(&instance).copied()
    }

    pub fn last_plan(&self, scene_id: AssetId) -> Option<&SceneHotReloadImpactPlan> {
        self.plans.get(&scene_id)
    }

    fn policy(
        &self,
        manager: &SceneManager,
        instance: SceneInstanceId,
    ) -> Option<HotReloadInstancePolicy> {
        self.policies.get(&instance).copied().or_else(|| {
            manager
                .reload_target()
                .filter(|(main, _)| *main == instance)
                .map(|_| HotReloadInstancePolicy::RebuildInstance)
        })
    }

    /// Preview the same decisions used by the watcher and direct asset publications.
    pub fn plan_hot_reload_impact(
        &self,
        world: &World,
        scene_id: AssetId,
        candidate_revision: u64,
        candidate: &SceneAsset,
    ) -> SceneHotReloadImpactPlan {
        self.plan_candidate(world, scene_id, candidate_revision, candidate, None)
            .0
    }

    fn plan_candidate(
        &self,
        world: &World,
        scene_id: AssetId,
        candidate_revision: u64,
        asset: &SceneAsset,
        consumers: Option<&BTreeSet<SceneInstanceId>>,
    ) -> (SceneHotReloadImpactPlan, Result<SceneAsset, SceneError>) {
        use HotReloadInstanceDecision::*;
        use HotReloadInstancePolicy::*;
        let manager = world.resource::<SceneManager>();
        let mut prepared = None;
        let decisions = manager
            .ready_instances()
            .filter(|&(instance, scene)| {
                scene == scene_id
                    && consumers.is_none_or(|ids| ids.contains(&instance))
                    && manager
                        .reload_scene(instance)
                        .is_some_and(|live| live.asset.root(scene_id) == asset.root(scene_id))
            })
            .filter_map(|(instance, _)| {
                let policy = self.policy(manager, instance)?;
                if manager.region(instance).is_some()
                    && matches!(policy, RebuildInstance | PreserveSnapshot)
                {
                    return Some(Rejected {
                        instance,
                        reason: "Region scenes require partition activation to rebuild".into(),
                    });
                }
                if policy == DeferUntilNextLoad {
                    return Some(Deferred {
                        instance,
                        pending_revision: candidate_revision,
                    });
                }
                let preserver = self.preservers.get(&instance);
                let candidate = if policy == RefreshProductsOnly && preserver.is_none() {
                    asset
                } else {
                    let result =
                        prepared.get_or_insert_with(|| prepare_candidate(world, scene_id, asset));
                    match result.as_ref() {
                        Ok(candidate) => candidate,
                        Err(error) => {
                            return Some(Rejected {
                                instance,
                                reason: error.to_string(),
                            });
                        }
                    }
                };
                let validation = match preserver {
                    Some(hook) => hook.validate(world, instance, candidate, candidate_revision),
                    None if policy == PreserveSnapshot => {
                        Err(HotReloadRejection("missing state preserver".into()))
                    }
                    None => Ok(()),
                };
                Some(match validation {
                    Ok(()) => Apply { instance, policy },
                    Err(HotReloadRejection(reason)) => Rejected { instance, reason },
                })
            })
            .collect();
        let plan = SceneHotReloadImpactPlan {
            scene_id,
            candidate_revision,
            decisions,
        };
        (plan, prepared.unwrap_or_else(|| Ok(asset.clone())))
    }

    fn replaced(&mut self, previous: SceneInstanceId, instance: SceneInstanceId) {
        if let Some(policy) = self.policies.remove(&previous) {
            self.policies.insert(instance, policy);
        }
        if let Some(hook) = self.preservers.remove(&previous) {
            self.preservers.insert(instance, hook);
        }
        self.deferred.remove(&previous);
    }
}

/// Replaces the running main scene when its project asset is reloaded. Install alongside the
/// project's asset watcher. Register overrides through [`SceneHotReloadCoordinator`].
#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct SceneHotReloadPlugin {
    prepare: Option<PrepareCandidate>,
    validate: Option<ValidateCandidate>,
    validate_dependencies: Option<ValidateDependencies>,
}

impl SceneHotReloadPlugin {
    /// Prepares the scene to publish, for example by applying edits from a Play snapshot.
    #[must_use]
    pub const fn with_candidate(mut self, prepare: PrepareCandidate) -> Self {
        self.prepare = Some(prepare);
        self
    }

    /// Checks application invariants before the validated scene replaces the current instance.
    #[must_use]
    pub const fn with_validator(mut self, validate: ValidateCandidate) -> Self {
        self.validate = Some(validate);
        self
    }

    /// Checks application-specific dependency contracts on candidate assets during reload.
    #[must_use]
    pub const fn with_dependency_validator(mut self, validate: ValidateDependencies) -> Self {
        self.validate_dependencies = Some(validate);
        self
    }
}

/// The outcome of applying a scene revision. A failed reload keeps the previous instance.
#[derive(Debug, Clone, PartialEq, Eq, Message)]
pub enum SceneHotReloadEvent {
    Applied {
        scene: AssetId,
        previous: SceneInstanceId,
        instance: SceneInstanceId,
    },
    Failed {
        scene: AssetId,
        instance: SceneInstanceId,
        message: String,
    },
}

#[derive(Default, Resource)]
struct ReloadState {
    pending: BTreeMap<AssetProductRef, PendingReload>,
    committed: BTreeMap<AssetProductRef, AssetReloaded>,
    load_failure: Option<(SceneInstanceId, String)>,
}

struct PendingReload {
    consumers: BTreeSet<SceneInstanceId>,
    event: AssetReloaded,
}

impl Plugin for SceneHotReloadPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.scene-hot-reload"),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(RollbackCompatibility::Incompatible {
            reason: "External asset edits can replace live scenes between ticks",
        })
        .requires_plugins(&[SCENE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.insert_resource(*self)?
            .insert_resource(
                ProjectReloadValidation::new(reload_consumers, validate_reload)
                    .with_product_filter(reads_product),
            )?
            .init_resource::<ReloadState>()?
            .init_resource::<SceneHotReloadCoordinator>()?
            .add_message::<SceneHotReloadEvent>()?
            .add_observer(queue_reload)?
            .add_systems(
                CoreStage::TaskUpdate,
                (apply_reload, prune_registrations)
                    .chain()
                    .in_set(SceneUpdateSet)
                    .after(AssetLoadSet::Publish)
                    .after(manager::update_scenes),
            )?;
        Ok(())
    }
}

fn prune_registrations(
    manager: Res<SceneManager>,
    mut state: ResMut<ReloadState>,
    mut coordinator: ResMut<SceneHotReloadCoordinator>,
) {
    if state.committed.is_empty()
        && coordinator.plans.is_empty()
        && coordinator.policies.is_empty()
        && coordinator.preservers.is_empty()
        && coordinator.deferred.is_empty()
    {
        return;
    }
    coordinator
        .policies
        .retain(|&id, _| manager.state(id).is_some());
    coordinator
        .preservers
        .retain(|&id, _| manager.state(id).is_some());
    coordinator
        .deferred
        .retain(|&id, _| manager.state(id).is_some());
    {
        let live: BTreeSet<_> = manager.ready_instances().map(|(_, scene)| scene).collect();
        coordinator.plans.retain(|scene, _| live.contains(scene));
        state
            .committed
            .retain(|root, _| live.contains(&root.source_id()));
    }
}

fn reload_consumers(world: &World) -> Vec<ProjectReloadConsumer> {
    let manager = world.resource::<SceneManager>();
    let coordinator = world.resource::<SceneHotReloadCoordinator>();
    let switching = manager.reload_waits_for_switch(world);
    manager
        .ready_instances()
        .filter_map(|(instance, scene)| {
            let root = manager.reload_scene(instance)?.asset.root(scene);
            let watches_root = coordinator.policy(manager, instance).is_some();
            let sources = manager
                .asset_lease(instance)?
                .products()
                .iter()
                .filter(|reference| watches_root || **reference != root)
                .map(|reference| reference.source_id())
                .collect();
            Some(ProjectReloadConsumer {
                id: instance.raw(),
                sources,
                defer: watches_root && manager.main_instance() == Some(instance) && switching,
            })
        })
        .collect()
}

fn reads_product(world: &World, id: u64, product: AssetProductRef) -> bool {
    let instance = SceneInstanceId::from_raw(id);
    let manager = world.resource::<SceneManager>();
    let Some(reload) = manager.reload_scene(instance) else {
        return false;
    };
    manager
        .asset_lease(instance)
        .is_some_and(|lease| lease.products().contains(&product))
        && (product != reload.asset.root(reload.scene_id)
            || world
                .resource::<SceneHotReloadCoordinator>()
                .policy(manager, instance)
                .is_some())
}

fn validate_reload(
    world: &mut World,
    batch: &mut ProjectReloadBatch,
) -> Result<Option<ProjectReloadCommit>, AssetLoadError> {
    let manager = world.resource::<SceneManager>();
    let coordinator = world.resource::<SceneHotReloadCoordinator>();
    let mut roots = BTreeMap::new();
    let mut dependencies = Vec::new();
    let mut changed_dependencies = Vec::new();
    for (instance, scene) in manager.ready_instances() {
        let Some(reload) = manager.reload_scene(instance) else {
            continue;
        };
        let root = reload.asset.root(scene);
        let watches_root = coordinator.policy(manager, instance).is_some();
        // Capture dependency decisions before a root replacement retires its original lease.
        let before = changed_dependencies.len();
        if let Some(lease) = manager.asset_lease(instance) {
            changed_dependencies.extend(
                lease
                    .products()
                    .iter()
                    .copied()
                    .filter(|&product| product != root && batch.contains(product))
                    .map(|product| (instance, product)),
            );
        }
        if watches_root && let Some(event) = batch.event(root) {
            roots.entry(root).or_insert((instance, event));
            continue;
        }
        if changed_dependencies.len() != before || (watches_root && batch.contains(root)) {
            let mut reload = reload.clone();
            let mode = if coordinator.policies.contains_key(&instance) {
                // The published root may have advanced past a retained instance's snapshot.
                reload.include_published_root = false;
                ReloadMode::ValidateProducts
            } else if manager.main_instance() == Some(instance) && watches_root {
                ReloadMode::IfChanged
            } else {
                ReloadMode::ValidateProducts
            };
            dependencies.push((instance, reload, mode));
        }
    }
    if roots.is_empty() && dependencies.is_empty() {
        return Ok(None);
    }
    for (instance, reload, mode) in dependencies {
        let scene = reload.scene_id;
        check_candidate(world, batch, instance, reload, mode)
            .map_err(|error| reload_rejection(world, batch, scene, instance, error))?;
    }
    let mut impacts = Vec::new();
    for (root, (instance, event)) in roots {
        let scene = root.source_id();
        let impact = prepare_impact(world, batch, event, None)
            .map_err(|error| reload_rejection(world, batch, scene, instance, error))?;
        impacts.push((instance, impact));
    }
    Ok(Some(Box::new(move |world, batch| {
        for (instance, impact) in impacts {
            let scene = impact.plan.scene_id;
            impact
                .commit(world, batch)
                .map_err(|error| reload_rejection(world, batch, scene, instance, error))?;
        }
        batch.commit(world)?;
        for (instance, product) in changed_dependencies {
            report_outcome(world, instance, product, None, None);
        }
        Ok(())
    })))
}

struct Replacement {
    decision_index: usize,
    previous: SceneInstanceId,
    mode: ReloadMode,
    activation: manager::ReloadActivation,
    restore: Option<HotReloadRestore>,
}

struct PreparedImpact {
    event: AssetReloaded,
    plan: SceneHotReloadImpactPlan,
    replacements: Vec<Replacement>,
}

fn prepare_impact(
    world: &mut World,
    batch: &mut ProjectReloadBatch,
    event: AssetReloaded,
    consumers: Option<&BTreeSet<SceneInstanceId>>,
) -> Result<PreparedImpact, SceneError> {
    use HotReloadInstanceDecision::*;
    use HotReloadInstancePolicy::*;
    let scene_id = event.reference.source_id();
    let (mut plan, asset, include_published_root) = batch.inspect(world, |world| {
        let source = loaded_candidate(world, event)?;
        let (plan, prepared) = world
            .resource::<SceneHotReloadCoordinator>()
            .plan_candidate(world, scene_id, event.version.raw(), &source, consumers);
        let mut asset = prepared?;
        asset.product = Some(event.reference);
        let include_root = std::ptr::eq(source.bytes(), asset.bytes());
        Ok::<_, SceneError>((plan, asset, include_root))
    })?;
    let mut replacements = Vec::new();
    for (decision_index, decision) in plan.decisions.iter_mut().enumerate() {
        let (instance, policy) = match *decision {
            Apply { instance, policy } => (instance, policy),
            Deferred { instance, .. } | Rejected { instance, .. } => {
                // Shared products must still satisfy the running snapshot's dependencies.
                let reads_edit = world
                    .resource::<SceneManager>()
                    .asset_lease(instance)
                    .is_some_and(|lease| {
                        lease.products().iter().any(|&reference| {
                            reference != event.reference && batch.contains(reference)
                        })
                    });
                if !reads_edit {
                    continue;
                }
                (instance, RefreshProductsOnly)
            }
        };
        let mut reload = world
            .resource::<SceneManager>()
            .reload_scene(instance)
            .ok_or(SceneError::ActivationCancelled { scene_id })?
            .clone();
        if policy == RefreshProductsOnly {
            // Validate the links in the live entity graph, even when the new root changed them.
            reload.include_published_root = false;
            check_candidate(world, batch, instance, reload, ReloadMode::ValidateProducts)?;
            continue;
        }
        let mode = if world
            .resource::<SceneHotReloadCoordinator>()
            .policies
            .contains_key(&instance)
        {
            ReloadMode::Rebuild
        } else {
            ReloadMode::IfChanged
        };
        reload.include_published_root = include_published_root;
        reload.asset = asset.clone();
        let activation = match check_candidate(world, batch, instance, reload, mode) {
            Ok(Some(activation)) => activation,
            Ok(None) => continue,
            Err(error @ (SceneError::MissingParent { .. } | SceneError::RetiringParent { .. }))
                if mode == ReloadMode::Rebuild =>
            {
                *decision = Rejected {
                    instance,
                    reason: error.to_string(),
                };
                continue;
            }
            Err(error) => return Err(error),
        };
        let restore = (policy == PreserveSnapshot).then(|| {
            world.resource::<SceneHotReloadCoordinator>().preservers[&instance]
                .capture(world, instance)
        });
        replacements.push(Replacement {
            decision_index,
            previous: instance,
            mode,
            activation,
            restore,
        });
    }
    Ok(PreparedImpact {
        event,
        plan,
        replacements,
    })
}

impl PreparedImpact {
    fn commit(
        mut self,
        world: &mut World,
        batch: &mut ProjectReloadBatch,
    ) -> Result<(), SceneError> {
        let scene = self.plan.scene_id;
        // The first successful activation publishes the shared batch at its commit boundary.
        // A staged root can still be rejected. After publication (including direct events)
        // activation failures belong to the affected instance alone.
        for Replacement {
            decision_index,
            previous,
            mode,
            activation,
            restore,
        } in self.replacements
        {
            let instance = match activation.commit(world, batch) {
                Ok(instance) => instance,
                Err(error) => {
                    let fatal =
                        mode == ReloadMode::IfChanged || matches!(error, SceneError::Asset(_));
                    if fatal && batch.contains(self.event.reference) {
                        return Err(error);
                    }
                    self.plan.decisions[decision_index] = HotReloadInstanceDecision::Rejected {
                        instance: previous,
                        reason: error.to_string(),
                    };
                    continue;
                }
            };
            world
                .resource_mut::<SceneHotReloadCoordinator>()
                .replaced(previous, instance);
            if let Some(restore) = restore {
                restore(world, instance);
            }
            report_applied(world, scene, previous, instance);
        }
        // Also publish product-only and deferred candidates for future explicit loads.
        batch.commit(world)?;
        for decision in &self.plan.decisions {
            match decision {
                HotReloadInstanceDecision::Deferred {
                    instance,
                    pending_revision,
                } => {
                    report_outcome(
                        world,
                        *instance,
                        self.event.reference,
                        Some(ReloadSyncReason::Deferred),
                        None,
                    );
                    world
                        .resource_mut::<SceneHotReloadCoordinator>()
                        .deferred
                        .insert(*instance, *pending_revision);
                }
                HotReloadInstanceDecision::Rejected { instance, reason } => {
                    report_failure(world, scene, *instance, reason.clone());
                }
                HotReloadInstanceDecision::Apply { instance, .. } => {
                    // `ReloadSyncCoordinator` tracks pre-reload consumer IDs registered by
                    // `reload_consumers()` before activation, and `SceneHotReloadImpactPlan`
                    // retains original instance IDs. `coordinator.replaced` already cleared
                    // `deferred` for replaced instances; this also clears `RefreshProductsOnly`.
                    report_outcome(world, *instance, self.event.reference, None, None);
                    world
                        .resource_mut::<SceneHotReloadCoordinator>()
                        .deferred
                        .remove(instance);
                }
            }
        }
        world
            .resource_mut::<SceneHotReloadCoordinator>()
            .plans
            .insert(scene, self.plan);
        world
            .resource_mut::<ReloadState>()
            .committed
            .insert(self.event.reference, self.event);
        Ok(())
    }
}

fn reload_rejection(
    world: &mut World,
    batch: &ProjectReloadBatch,
    scene: AssetId,
    instance: SceneInstanceId,
    error: SceneError,
) -> AssetLoadError {
    if let SceneError::Asset(error @ AssetLoadError::ProjectInputsChanged { .. }) = error {
        return error;
    }
    let message = error.to_string();
    if !batch.contains(scene_root(world, instance, scene)) {
        report_failure(world, scene, instance, message.clone());
    }
    match error {
        SceneError::Asset(error) => error,
        _ => AssetLoadError::ReloadRejected { message },
    }
}

fn loaded_candidate(world: &World, event: AssetReloaded) -> Result<SceneAsset, SceneError> {
    world
        .resource::<AssetServer>()
        .get_product_handle::<SceneAsset>(event.reference)
        .and_then(|handle| world.resource::<Assets<SceneAsset>>().get(handle))
        .cloned()
        .ok_or(SceneError::DependencyNotResident {
            scene_id: event.reference.source_id(),
            reference: event.reference,
        })
}

fn prepare_candidate(
    world: &World,
    scene_id: AssetId,
    asset: &SceneAsset,
) -> Result<SceneAsset, SceneError> {
    let prepare = world
        .get_resource::<SceneHotReloadPlugin>()
        .and_then(|plugin| plugin.prepare);
    match prepare {
        Some(prepare) => prepare(world, scene_id, asset.clone())
            .map_err(|message| SceneError::ValidationFailed { scene_id, message }),
        None => Ok(asset.clone()),
    }
}

fn check_candidate(
    world: &mut World,
    batch: &mut ProjectReloadBatch,
    previous: SceneInstanceId,
    reload: ReloadScene,
    mode: ReloadMode,
) -> Result<Option<manager::ReloadActivation>, SceneError> {
    let plugin = *world.resource::<SceneHotReloadPlugin>();
    manager::prepare_reload_scene(world, batch, previous, reload, mode, |world, prepared| {
        if let Some(validate) = plugin.validate_dependencies {
            validate(world, prepared)?;
        }
        if mode != ReloadMode::ValidateProducts
            && let Some(validate) = plugin.validate
        {
            validate(prepared)?;
        }
        Ok(())
    })
}

fn queue_reload(
    event: On<AssetReloaded>,
    manager: Res<SceneManager>,
    server: Res<AssetServer>,
    states: Res<AssetStates>,
    coordinator: Res<SceneHotReloadCoordinator>,
    mut state: ResMut<ReloadState>,
) {
    let scene = event.reference.source_id();
    if state.committed.get(&event.reference).copied() == Some(*event)
        || state
            .pending
            .get(&event.reference)
            .is_some_and(|pending| pending.event == *event)
        || server
            .get_product_handle::<SceneAsset>(event.reference)
            .is_none_or(|handle| handle.id() != event.handle)
        || states.version(event.handle) != Some(event.version)
    {
        return;
    }
    let consumers: BTreeSet<_> = manager
        .ready_instances()
        .filter(|&(instance, asset)| {
            asset == scene
                && manager
                    .reload_scene(instance)
                    .is_some_and(|live| live.asset.root(scene) == event.reference)
                && coordinator.policy(&manager, instance).is_some()
        })
        .map(|(instance, _)| instance)
        .collect();
    if !consumers.is_empty() {
        state.pending.insert(
            event.reference,
            PendingReload {
                consumers,
                event: *event,
            },
        );
    }
}

fn apply_reload(world: &mut World) {
    report_load_failure(world);
    if world.resource::<ReloadState>().pending.is_empty() {
        return;
    }
    let pending = std::mem::take(&mut world.resource_mut::<ReloadState>().pending);
    for (root, mut reload) in pending {
        let scene = root.source_id();
        let event = reload.event;
        let manager = world.resource::<SceneManager>();
        let coordinator = world.resource::<SceneHotReloadCoordinator>();
        reload.consumers.retain(|&id| {
            manager
                .reload_scene(id)
                .is_some_and(|live| live.asset.root(live.scene_id) == root)
                && coordinator.policy(manager, id).is_some()
        });
        if reload.consumers.is_empty()
            || world.resource::<AssetStates>().version(event.handle) != Some(event.version)
        {
            continue;
        }
        if manager.reload_waits_for_switch(world)
            && manager
                .main_instance()
                .is_some_and(|id| reload.consumers.contains(&id))
        {
            world
                .resource_mut::<ReloadState>()
                .pending
                .insert(root, reload);
            continue;
        }
        let mut batch = ProjectReloadBatch::default();
        let result = prepare_impact(world, &mut batch, event, Some(&reload.consumers))
            .and_then(|impact| impact.commit(world, &mut batch));
        if let Err(error) = result {
            for instance in reload.consumers {
                report_failure(world, scene, instance, error.to_string());
            }
        }
    }
}

fn report_outcome(
    world: &mut World,
    instance: SceneInstanceId,
    product: AssetProductRef,
    reason: Option<ReloadSyncReason>,
    detail: Option<String>,
) {
    let Some(sync) = world.get_resource::<ReloadSyncCoordinator>() else {
        return;
    };
    let generation = sync.input_generation();
    record_consumer_outcome(
        world,
        ReloadConsumerProof {
            consumer_id: instance.raw(),
            kind: "scene".into(),
            accepted: reason.is_none(),
            reason,
            detail,
            product_ref: Some(product.to_string()),
            input_generation: Some(generation),
        },
    );
}

fn report_applied(
    world: &mut World,
    scene: AssetId,
    previous: SceneInstanceId,
    instance: SceneInstanceId,
) {
    world
        .resource_mut::<Messages<SceneHotReloadEvent>>()
        .write(SceneHotReloadEvent::Applied {
            scene,
            previous,
            instance,
        });
}

fn scene_root(world: &World, instance: SceneInstanceId, scene: AssetId) -> AssetProductRef {
    world
        .resource::<SceneManager>()
        .reload_scene(instance)
        .map_or_else(
            || AssetProductRef::primary(scene),
            |live| live.asset.root(scene),
        )
}

fn report_load_failure(world: &mut World) {
    let failure = world
        .resource::<SceneManager>()
        .reload_target()
        .and_then(|(instance, scene)| {
            let handle = world
                .resource::<AssetServer>()
                .get_product_handle::<SceneAsset>(scene_root(world, instance, scene))?;
            let state = world.resource::<AssetStates>().state(handle.id())?;
            match state.load_state() {
                LoadState::Failed { message } => Some((scene, instance, message)),
                _ => None,
            }
        });
    let reload = world.resource::<ReloadState>();
    match failure {
        Some((scene, instance, message))
            if !reload
                .load_failure
                .as_ref()
                .is_some_and(|(last, cause)| *last == instance && cause == message) =>
        {
            let message = message.clone();
            world.resource_mut::<ReloadState>().load_failure = Some((instance, message.clone()));
            report_failure(world, scene, instance, message);
        }
        None if reload.load_failure.is_some() => {
            world.resource_mut::<ReloadState>().load_failure = None
        }
        _ => {}
    }
}

fn report_failure(world: &mut World, scene: AssetId, instance: SceneInstanceId, message: String) {
    world
        .resource_mut::<SceneHotReloadCoordinator>()
        .deferred
        .remove(&instance);
    world
        .resource_mut::<Messages<SceneHotReloadEvent>>()
        .write(SceneHotReloadEvent::Failed {
            scene,
            instance,
            message: message.clone(),
        });
    report_outcome(
        world,
        instance,
        scene_root(world, instance, scene),
        Some(ReloadSyncReason::ConsumerRejected),
        Some(message.clone()),
    );
}
