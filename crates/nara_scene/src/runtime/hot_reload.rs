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
        use HotReloadInstanceDecision::*;
        use HotReloadInstancePolicy::*;
        let manager = world.resource::<SceneManager>();
        let decisions = manager
            .ready_instances()
            .filter(|&(instance, scene)| {
                scene == scene_id && manager.reload_scene(instance).is_some()
            })
            .filter_map(|(instance, _)| {
                let policy = self.policy(manager, instance)?;
                if policy == DeferUntilNextLoad {
                    return Some(Deferred {
                        instance,
                        pending_revision: candidate_revision,
                    });
                }
                let validation = match self.preservers.get(&instance) {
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
        SceneHotReloadImpactPlan {
            scene_id,
            candidate_revision,
            decisions,
        }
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
    scene_revision: u64,
    pending: BTreeMap<AssetId, PendingReload>,
    committed: BTreeMap<AssetId, AssetReloaded>,
    load_failure: Option<(SceneInstanceId, String)>,
}

struct PendingReload {
    previous: Option<SceneInstanceId>,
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
            .insert_resource(ProjectReloadValidation::new(
                reload_consumers,
                validate_reload,
            ))?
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
    if state.scene_revision == manager.revision() {
        return;
    }
    state.scene_revision = manager.revision();
    coordinator
        .policies
        .retain(|&id, _| manager.state(id).is_some());
    coordinator
        .preservers
        .retain(|&id, _| manager.state(id).is_some());
    coordinator
        .deferred
        .retain(|&id, _| manager.state(id).is_some());
    if !coordinator.plans.is_empty() {
        let live: BTreeSet<_> = manager.ready_instances().map(|(_, scene)| scene).collect();
        coordinator.plans.retain(|scene, _| live.contains(scene));
        state.committed.retain(|scene, _| live.contains(scene));
    }
}

fn reload_consumers(world: &World) -> Vec<ProjectReloadConsumer> {
    let manager = world.resource::<SceneManager>();
    let coordinator = world.resource::<SceneHotReloadCoordinator>();
    let switching = manager.reload_waits_for_switch(world);
    manager
        .ready_instances()
        .filter_map(|(instance, scene)| {
            let watches_root = coordinator.policy(manager, instance).is_some();
            let sources = manager
                .asset_lease(instance)?
                .products()
                .iter()
                .filter(|reference| watches_root || **reference != AssetProductRef::primary(scene))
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

fn validate_reload(
    world: &mut World,
    batch: &mut ProjectReloadBatch,
) -> Result<Option<ProjectReloadCommit>, AssetLoadError> {
    let manager = world.resource::<SceneManager>();
    let coordinator = world.resource::<SceneHotReloadCoordinator>();
    let mut roots = BTreeMap::new();
    let mut dependencies = Vec::new();
    for (instance, scene) in manager.ready_instances() {
        let Some(reload) = manager.reload_scene(instance) else {
            continue;
        };
        let root = AssetProductRef::primary(scene);
        let watches_root = coordinator.policy(manager, instance).is_some();
        if watches_root && let Some(event) = batch.event(root) {
            roots.entry(scene).or_insert((instance, event));
            continue;
        }
        if manager.asset_lease(instance).is_some_and(|lease| {
            lease
                .products()
                .iter()
                .any(|&reference| (reference != root || watches_root) && batch.contains(reference))
        }) {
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
    for (instance, reload, mode) in dependencies {
        let scene = reload.scene_id;
        check_candidate(world, batch, instance, reload, mode)
            .map_err(|error| reload_rejection(world, batch, scene, instance, error))?;
    }
    if roots.is_empty() {
        return Ok(None);
    }
    let mut impacts = Vec::new();
    for (scene, (instance, event)) in roots {
        let impact = prepare_impact(world, batch, event)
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
) -> Result<PreparedImpact, SceneError> {
    use HotReloadInstanceDecision::*;
    use HotReloadInstancePolicy::*;
    let scene_id = event.reference.source_id();
    let asset = batch.inspect(world, |world| loaded_candidate(world, event))?;
    let mut plan = world
        .resource::<SceneHotReloadCoordinator>()
        .plan_hot_reload_impact(world, scene_id, event.version.raw(), &asset);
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
        prepare_candidate(world, &mut reload, asset.clone())?;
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
        // Later activations see an empty batch and retain independent rollback boundaries.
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
                Err(error @ SceneError::Asset(_)) => return Err(error),
                Err(error) if mode == ReloadMode::IfChanged => return Err(error),
                Err(error) => {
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
                    world
                        .resource_mut::<SceneHotReloadCoordinator>()
                        .deferred
                        .insert(*instance, *pending_revision);
                }
                HotReloadInstanceDecision::Rejected { instance, reason } => {
                    report_failure(world, scene, *instance, reason.clone());
                }
                HotReloadInstanceDecision::Apply { instance, .. } => {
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
            .insert(scene, self.event);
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
    if !batch.contains(AssetProductRef::primary(scene)) {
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
    reload: &mut ReloadScene,
    asset: SceneAsset,
) -> Result<(), SceneError> {
    let plugin = world.resource::<SceneHotReloadPlugin>();
    if let Some(prepare) = plugin.prepare {
        let prepared = prepare(world, reload.scene_id, asset.clone()).map_err(|message| {
            SceneError::ValidationFailed {
                scene_id: reload.scene_id,
                message,
            }
        })?;
        reload.include_published_root = std::ptr::eq(asset.bytes(), prepared.bytes());
        reload.asset = prepared;
    } else {
        reload.include_published_root = true;
        reload.asset = asset;
    }
    Ok(())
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
    if event.reference != AssetProductRef::primary(scene)
        || state.committed.get(&scene).copied() == Some(*event)
        || state
            .pending
            .get(&scene)
            .is_some_and(|pending| pending.event == *event)
        || server
            .get_product_handle::<SceneAsset>(event.reference)
            .is_none_or(|handle| handle.id() != event.handle)
        || states.version(event.handle) != Some(event.version)
    {
        return;
    }
    let previous = manager
        .reload_target()
        .filter(|&(_, id)| id == scene)
        .map(|(id, _)| id);
    if previous.is_some()
        || coordinator.policies.keys().any(|&instance| {
            manager
                .reload_scene(instance)
                .is_some_and(|reload| reload.scene_id == scene)
        })
    {
        state.pending.insert(
            scene,
            PendingReload {
                previous,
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
    let manager = world.resource::<SceneManager>();
    let switching = manager.reload_waits_for_switch(world);
    let main = manager.reload_target();
    let pending = std::mem::take(&mut world.resource_mut::<ReloadState>().pending);
    for (scene, reload) in pending {
        let PendingReload { previous, event } = reload;
        if previous.is_some_and(|id| main != Some((id, scene)))
            || world.resource::<AssetStates>().version(event.handle) != Some(event.version)
        {
            continue;
        }
        if previous.is_some() && switching {
            world
                .resource_mut::<ReloadState>()
                .pending
                .insert(scene, reload);
            continue;
        }
        let mut batch = ProjectReloadBatch::default();
        let result = prepare_impact(world, &mut batch, event)
            .and_then(|impact| impact.commit(world, &mut batch));
        if let Err(error) = result {
            let manager = world.resource::<SceneManager>();
            let coordinator = world.resource::<SceneHotReloadCoordinator>();
            let targets = manager
                .ready_instances()
                .filter(|&(id, asset)| asset == scene && coordinator.policy(manager, id).is_some())
                .collect::<Vec<_>>();
            for (instance, _) in targets {
                report_failure(world, scene, instance, error.to_string());
            }
        }
    }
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

fn report_load_failure(world: &mut World) {
    let failure = world
        .resource::<SceneManager>()
        .reload_target()
        .and_then(|(instance, scene)| {
            let handle = world
                .resource::<AssetServer>()
                .get_product_handle::<SceneAsset>(AssetProductRef::primary(scene))?;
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
    eprintln!("Could not hot-reload scene {scene}: {message}");
    world
        .resource_mut::<Messages<SceneHotReloadEvent>>()
        .write(SceneHotReloadEvent::Failed {
            scene,
            instance,
            message,
        });
}
