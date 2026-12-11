use bevy_ecs::{
    observer::On,
    prelude::{Message, Messages, Res, ResMut, Resource, World},
    schedule::IntoScheduleConfigs,
};
use manager::ReloadScene;
use nara_app::{
    App, CoreStage, FrameCleanup, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
};
use nara_asset::{
    AssetLoadError, AssetLoadSet, AssetProductRef, AssetReloaded, AssetServer, AssetStates, Assets,
    LoadState, ProjectReloadBatch, ProjectReloadCommit, ProjectReloadConsumer,
    ProjectReloadValidation,
};
use nara_core::AssetId;

use super::{
    PreparedScene, SCENE_PLUGIN_ID, SceneAsset, SceneError, SceneInstanceId, SceneManager,
    SceneUpdateSet, manager,
};

type PrepareCandidate = fn(&World, AssetId, SceneAsset) -> Result<SceneAsset, String>;
type ValidateCandidate = fn(&PreparedScene<'_>) -> Result<(), String>;
type ValidateDependencies = fn(&World, &PreparedScene<'_>) -> Result<(), String>;

/// Replaces the running main scene when its project asset is reloaded. Install alongside the
/// project's asset watcher. Additive scenes and explicitly requested switches are independent.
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

/// The outcome of applying a main scene revision. A failed reload keeps the previous instance.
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
    pending: Option<PendingReload>,
    committed: Option<AssetReloaded>,
    load_failure: Option<(SceneInstanceId, String)>,
}

struct PendingReload {
    previous: SceneInstanceId,
    event: AssetReloaded,
}

impl Plugin for SceneHotReloadPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.scene-hot-reload"),
            PluginCategory::Runtime,
        )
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
            .init_resource::<Messages<SceneHotReloadEvent>>()?
            .add_observer(queue_reload)?
            .add_systems(
                CoreStage::TaskUpdate,
                apply_reload
                    .in_set(SceneUpdateSet)
                    .after(AssetLoadSet::Publish)
                    .after(manager::update_scenes),
            )?
            .add_systems(
                FrameCleanup,
                |mut messages: ResMut<Messages<SceneHotReloadEvent>>| messages.update(),
            )?;
        Ok(())
    }
}

fn reload_consumers(world: &World) -> Vec<ProjectReloadConsumer> {
    let manager = world.resource::<SceneManager>();
    let main = manager.reload_target().map(|(instance, _)| instance);
    let switching = manager.reload_waits_for_switch(world);
    manager
        .ready_instances()
        .filter_map(|(instance, scene)| {
            let replace = main == Some(instance);
            let sources = manager
                .asset_lease(instance)?
                .products()
                .iter()
                .filter(|reference| replace || **reference != AssetProductRef::primary(scene))
                .map(|reference| reference.source_id())
                .collect();
            Some(ProjectReloadConsumer {
                id: instance.raw(),
                sources,
                defer: replace && switching,
            })
        })
        .collect()
}

fn validate_reload(
    world: &mut World,
    batch: &mut ProjectReloadBatch,
) -> Result<Option<ProjectReloadCommit>, AssetLoadError> {
    let manager = world.resource::<SceneManager>();
    let main = manager.reload_target().map(|(instance, _)| instance);
    let consumers: Vec<_> = manager
        .ready_instances()
        .filter_map(|(instance, scene)| {
            let root = AssetProductRef::primary(scene);
            let replace = main == Some(instance);
            let event = replace.then(|| batch.event(root)).flatten();
            let reads_edit = manager
                .asset_lease(instance)?
                .products()
                .iter()
                .any(|&reference| {
                    // An additive instance keeps its authored snapshot when the root is edited.
                    (reference != root || replace) && batch.contains(reference)
                });
            reads_edit.then_some((
                instance,
                manager.reload_scene(instance)?.clone(),
                event,
                replace,
            ))
        })
        .collect();
    let mut pending = None;
    for (instance, mut reload, event, replace) in consumers {
        let scene = reload.scene_id;
        let result = (|| {
            if let Some(event) = event {
                let asset = batch.inspect(world, |world| loaded_candidate(world, event))?;
                prepare_candidate(world, &mut reload, asset)?;
            }
            check_candidate(world, batch, instance, reload, replace)
        })();
        let activation =
            result.map_err(|error| reload_rejection(world, batch, scene, instance, error))?;
        if let Some(event) = event {
            pending = Some((instance, event, activation));
        }
    }
    Ok(pending.map(|(previous, event, activation)| {
        Box::new(move |world: &mut World, batch: &mut ProjectReloadBatch| {
            let scene = event.reference.source_id();
            if let Some(activation) = activation {
                let instance = activation
                    .commit(world, batch)
                    .map_err(|error| reload_rejection(world, batch, scene, previous, error))?;
                report_applied(world, scene, previous, instance);
            } else {
                batch.commit(world)?;
            }
            world.resource_mut::<ReloadState>().committed = Some(event);
            Ok(())
        }) as ProjectReloadCommit
    }))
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
    replace: bool,
) -> Result<Option<manager::ReloadActivation>, SceneError> {
    let plugin = *world.resource::<SceneHotReloadPlugin>();
    manager::prepare_reload_scene(
        world,
        batch,
        previous,
        reload,
        replace,
        |world, prepared| {
            if let Some(validate) = plugin.validate_dependencies {
                validate(world, prepared)?;
            }
            if replace && let Some(validate) = plugin.validate {
                validate(prepared)?;
            }
            Ok(())
        },
    )
}

fn queue_reload(
    event: On<AssetReloaded>,
    manager: Res<SceneManager>,
    server: Res<AssetServer>,
    states: Res<AssetStates>,
    mut state: ResMut<ReloadState>,
) {
    if let Some((instance, scene)) = manager.reload_target()
        && event.reference == AssetProductRef::primary(scene)
        && let Some(handle) = server.get_product_handle::<SceneAsset>(event.reference)
        && handle.id() == event.handle
        && states.version(event.handle) == Some(event.version)
        && state.committed != Some(*event)
        && state
            .pending
            .as_ref()
            .is_none_or(|pending| pending.event != *event)
    {
        state.pending = Some(PendingReload {
            previous: instance,
            event: *event,
        });
    }
}

fn apply_reload(world: &mut World) {
    report_load_failure(world);
    let Some(&PendingReload { previous, event }) = world.resource::<ReloadState>().pending.as_ref()
    else {
        return;
    };
    let scene = event.reference.source_id();
    let manager = world.resource::<SceneManager>();
    if manager.reload_target() != Some((previous, scene))
        || world.resource::<AssetStates>().version(event.handle) != Some(event.version)
    {
        world.resource_mut::<ReloadState>().pending = None;
        return;
    }
    if manager.reload_waits_for_switch(world) {
        return;
    }
    world.resource_mut::<ReloadState>().pending = None;
    let result = (|| {
        let mut reload = world
            .resource::<SceneManager>()
            .reload_scene(previous)
            .unwrap()
            .clone();
        let asset = loaded_candidate(world, event)?;
        prepare_candidate(world, &mut reload, asset)?;
        let mut batch = ProjectReloadBatch::default();
        let activation = check_candidate(world, &mut batch, previous, reload, true)?;
        if let Some(activation) = activation {
            activation.commit(world, &mut batch).map(Some)
        } else {
            batch.commit(world)?;
            Ok(None)
        }
    })();
    match result {
        Ok(Some(instance)) => report_applied(world, scene, previous, instance),
        Ok(None) => (),
        Err(error) => report_failure(world, scene, previous, error.to_string()),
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
