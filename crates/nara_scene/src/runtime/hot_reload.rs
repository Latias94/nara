use bevy_ecs::{
    observer::On,
    prelude::{Message, Messages, Res, ResMut, Resource, World},
    schedule::IntoScheduleConfigs,
};
use nara_app::{
    App, CoreStage, FrameCleanup, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
};
use nara_asset::{
    AssetLoadSet, AssetProductRef, AssetReloaded, AssetServer, AssetStates, Assets, LoadState,
};
use nara_core::AssetId;

use super::{
    PreparedScene, SCENE_PLUGIN_ID, SceneAsset, SceneError, SceneInstanceId, SceneManager,
    SceneUpdateSet, manager,
};

type PrepareCandidate = fn(&World, AssetId, SceneAsset) -> Result<SceneAsset, String>;
type ValidateCandidate = fn(&PreparedScene<'_>) -> Result<(), String>;

/// Replaces the running main scene when its project asset is reloaded. Install alongside the
/// project's asset watcher. Additive scenes and explicitly requested switches are independent.
#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct SceneHotReloadPlugin {
    prepare: Option<PrepareCandidate>,
    validate: Option<ValidateCandidate>,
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
    pending: Option<(SceneInstanceId, AssetReloaded)>,
    load_failure: Option<(SceneInstanceId, String)>,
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

fn queue_reload(
    event: On<AssetReloaded>,
    manager: Res<SceneManager>,
    server: Res<AssetServer>,
    mut state: ResMut<ReloadState>,
) {
    if let Some((instance, scene)) = manager.reload_target()
        && event.reference == AssetProductRef::primary(scene)
        && let Some(handle) = server.get_product_handle::<SceneAsset>(event.reference)
        && handle.id() == event.handle
    {
        state.pending = Some((instance, *event));
    }
}

fn apply_reload(world: &mut World) {
    report_load_failure(world);
    let Some((previous, event)) = world.resource_mut::<ReloadState>().pending.take() else {
        return;
    };
    let scene = event.reference.source_id();
    if world.resource::<SceneManager>().reload_target() != Some((previous, scene))
        || world.resource::<AssetStates>().version(event.handle) != Some(event.version)
    {
        return;
    }
    let result = (|| {
        let asset = world
            .resource::<AssetServer>()
            .get_product_handle::<SceneAsset>(event.reference)
            .and_then(|handle| world.resource::<Assets<SceneAsset>>().get(handle))
            .cloned()
            .ok_or(SceneError::DependencyNotResident {
                scene_id: scene,
                reference: event.reference,
            })?;
        let plugin = *world.resource::<SceneHotReloadPlugin>();
        let asset = match plugin.prepare {
            Some(prepare) => {
                prepare(world, scene, asset).map_err(|message| SceneError::ValidationFailed {
                    scene_id: scene,
                    message,
                })?
            }
            None => asset,
        };
        manager::reload_main_asset(world, scene, &asset, |prepared| {
            plugin
                .validate
                .map_or(Ok(()), |validate| validate(prepared))
        })
    })();
    let outcome = match result {
        Ok(Some(instance)) => SceneHotReloadEvent::Applied {
            scene,
            previous,
            instance,
        },
        Ok(None) => return,
        Err(error) => return report_failure(world, scene, previous, error.to_string()),
    };
    world
        .resource_mut::<Messages<SceneHotReloadEvent>>()
        .write(outcome);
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
