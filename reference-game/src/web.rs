use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use nara::{
    asset::{
        AssetProductRef, SegmentBudgetConfig, SegmentCancellation, load_asset_sync,
        web::{wasm_bindgen, wasm_bindgen_futures},
    },
    ecs::{
        Local,
        bevy_ecs::{error::Result as SystemResult, schedule::IntoScheduleConfigs},
    },
    prelude::{App, First, PluginError, RealTime, Resource, RuntimeAssetSource, Schema, World},
    save::{ResilientWebSaveBackend, SaveError, SaveOperationId},
    scene::{SceneAsset, SceneManager},
    tasks::io_pool,
};

use super::{web_save_slot::WebSaveSlot, web_save_startup::InitialSave};
use crate::campaign::{Campaign, PROGRESS_SLOT, PendingSector, SaveSnapshot};

// An explicit bindgen start suppresses the desktop binary's synchronous main on Web.
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn init_web() {}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        RuntimeAssetSource::preload_web(SegmentBudgetConfig::default()).await?;
        let mut app = super::web_app()?;
        app.insert_resource(SceneFetch::default())?;
        app.add_systems(First, request_pending_scene)?;
        app.run()?;
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

type FetchResult = Arc<Mutex<Option<Result<(), String>>>>;

#[derive(Default, Resource)]
struct SceneFetch {
    target: Option<PendingSector>,
    active: Option<(SegmentCancellation, FetchResult)>,
}

impl Drop for SceneFetch {
    fn drop(&mut self) {
        if let Some((cancel, _)) = &self.active {
            cancel.cancel();
        }
    }
}

fn request_pending_scene(world: &mut World) -> SystemResult {
    let target = world.resource::<Campaign>().pending;
    let mut fetch = world.resource_mut::<SceneFetch>();
    if fetch.target != target {
        // Dropping the old state cancels an outstanding request if its scene was superseded.
        *fetch = SceneFetch {
            target,
            active: None,
        };
        let Some(pending) = target else { return Ok(()) };
        let reference = AssetProductRef::primary(pending.sector.asset()?);
        let cancel = SegmentCancellation::default();
        let result = FetchResult::default();
        fetch.active = Some((cancel.clone(), result.clone()));
        let source = world.resource::<RuntimeAssetSource>().clone();
        io_pool()
            .spawn_local(async move {
                let fetched = source.request_product(reference, &cancel).await;
                *result.lock().unwrap() = Some(fetched.map_err(|error| error.to_string()));
            })
            .detach();
        return Ok(());
    }
    let Some(pending) = target else { return Ok(()) };
    let Some(result) = fetch
        .active
        .as_ref()
        .and_then(|(_, result)| result.lock().unwrap().take())
    else {
        return Ok(());
    };
    fetch.active = None;
    // SceneManager may already have tried its resident read. Retry that same slot after GET.
    if let Err(error) = result.and_then(|()| {
        let id = pending.sector.asset().map_err(|error| error.to_string())?;
        load_asset_sync::<SceneAsset>(world, id)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }) {
        world
            .resource_mut::<SceneManager>()
            .despawn_scene(pending.instance);
        let message = format!(
            "Could not enter Sector {}: {error}",
            pending.sector.number()
        );
        eprintln!("Night Relay: {message}");
        let mut campaign = world.resource_mut::<Campaign>();
        campaign.pending = None;
        campaign.switch_failure = Some(message);
    }
    Ok(())
}

const PROJECT_ID: &str = "93ed26c5-a753-4c36-a39f-a17f33201102";
const PROGRESS_RECOVERY_INTERVAL: Duration = Duration::from_secs(1);

#[wasm_bindgen::prelude::wasm_bindgen(
    inline_js = "export function show_save_status(message) { globalThis.__nara_on_save_status?.(message); }"
)]
extern "C" {
    fn show_save_status(message: &str);
}

#[derive(Clone, Copy)]
enum SaveRole {
    Progress,
    Settings,
}

impl SaveRole {
    const ALL: [Self; 2] = [Self::Progress, Self::Settings];

    fn store(self) -> (&'static str, &'static str) {
        match self {
            Self::Progress => ("campaign", PROGRESS_SLOT),
            Self::Settings => ("settings", "settings"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Progress => "Progress",
            Self::Settings => "Settings",
        }
    }
}

type RestoredSlots = [InitialSave<Result<WebSaveStore, SaveError>>; 2];

#[derive(Resource)]
pub(super) struct PendingSaves;

#[derive(Resource)]
struct SaveRestoration {
    slots: Arc<Mutex<RestoredSlots>>,
    notices: [Option<String>; 2],
}

pub(super) fn restore_saves(app: &mut App) -> Result<(), PluginError> {
    let slots = Arc::new(Mutex::new([InitialSave::Loading, InitialSave::Loading]));
    app.insert_resource(PendingSaves)?;
    app.insert_resource(SaveRestoration {
        slots: slots.clone(),
        notices: [None, None],
    })?;
    app.add_systems(First, (apply_restored_saves, retry_progress_save).chain())?;
    for role in SaveRole::ALL {
        let slots = slots.clone();
        io_pool()
            .spawn_local(async move {
                let (namespace, slot) = role.store();
                let result = WebSaveSlot::open(namespace, slot).await;
                if let Ok(mut slots) = slots.lock() {
                    slots[role as usize].complete(result);
                }
            })
            .detach();
    }
    Ok(())
}

fn apply_restored_saves(world: &mut World) -> SystemResult {
    if !world.contains_resource::<SaveRestoration>() {
        return Ok(());
    }
    let complete = world.resource_scope(|world, mut restoration: nara::ecs::Mut<SaveRestoration>| {
        let elapsed = world.resource::<RealTime>().elapsed;
        let (results, waiting, recovering) = {
            let mut slots = restoration.slots.lock().map_err(|_| SaveError::Aborted)?;
            let results = slots.each_mut().map(|slot| slot.take(elapsed));
            let waiting = slots.iter().any(InitialSave::blocks_input);
            let recovering = slots.each_ref().map(InitialSave::pending_recovery);
            (results, waiting, recovering)
        };
        if !waiting {
            world.remove_resource::<PendingSaves>();
        }
        let mut notice_changed = false;
        for ((role, result), recovering) in SaveRole::ALL.into_iter().zip(results).zip(recovering) {
            let label = role.label();
            let notice = &mut restoration.notices[role as usize];
            if let Some((result, after_timeout)) = result {
                *notice = match result.and_then(|store| apply_save(world, store, role, after_timeout)) {
                    Ok(notice) => notice,
                    Err(error) => {
                        eprintln!("Night Relay could not restore {label}: {error}");
                        Some(format!("{label} could not be loaded ({error}). Saving is unavailable for this session."))
                    }
                };
                notice_changed = true;
            } else if recovering && notice.is_none() {
                *notice = Some(format!("{label} is still loading. Saving will resume after recovery."));
                notice_changed = true;
            }
        }
        if notice_changed {
            let message = restoration.notices.iter().filter_map(Option::as_deref).collect::<Vec<_>>().join(" ");
            show_save_status(&message);
        }
        Ok::<_, SaveError>(!waiting && !recovering.into_iter().any(|slot| slot))
    })?;
    if complete {
        world.remove_resource::<SaveRestoration>();
    }
    Ok(())
}

fn apply_save(
    world: &mut World,
    store: WebSaveStore,
    role: SaveRole,
    after_timeout: bool,
) -> Result<Option<String>, SaveError> {
    let backend = store.backend();
    let label = role.label();
    let notice = if let Some(reason) = backend.write_unavailable_reason() {
        Some(format!("{label} storage is read-only ({reason})."))
    } else {
        backend
            .fallback_reason()
            .map(|_| format!("{label} storage is session-only."))
    };
    match role {
        SaveRole::Progress => {
            let snapshot = match store.load_with_backup::<SaveSnapshot>(PROGRESS_SLOT) {
                Ok(loaded) => {
                    if loaded.recovered {
                        eprintln!("Night Relay recovered progress from its backup save");
                    }
                    loaded.value
                }
                Err(SaveError::NotFound(_)) => SaveSnapshot::default(),
                Err(error) => return Err(error),
            };
            world
                .resource_mut::<Campaign>()
                .restore_web(store, snapshot);
            super::menu::sync_title_progress(world);
        }
        SaveRole::Settings => {
            super::settings::restore_web(world, store, after_timeout)?;
        }
    }
    Ok(notice)
}

fn retry_progress_save(world: &mut World, mut next_recovery: Local<Duration>) {
    let elapsed = world.resource::<RealTime>().elapsed;
    let recovery_due = elapsed >= *next_recovery;
    if recovery_due {
        *next_recovery = elapsed + PROGRESS_RECOVERY_INTERVAL;
    }
    match world
        .resource_mut::<Campaign>()
        .retry_web_checkpoint(recovery_due)
    {
        Ok(true) => super::menu::sync_title_progress(world),
        Ok(false) => {}
        Err(error) => eprintln!("Night Relay could not retry saving progress: {error}"),
    }
}

pub(crate) type WebSaveStore = Arc<WebSaveSlot<ResilientWebSaveBackend>>;

impl WebSaveSlot<ResilientWebSaveBackend> {
    async fn open(role: &str, slot: &str) -> Result<WebSaveStore, SaveError> {
        let project = PROJECT_ID
            .parse()
            .map_err(|_| SaveError::InvalidAppId(PROJECT_ID.into()))?;
        let backend = ResilientWebSaveBackend::open(project, role).await?;
        Self::load(backend, slot).await.map(Arc::new)
    }

    /// Queues a checkpoint. Acknowledgement comes from the worker's commit receipt.
    pub(crate) fn save<T: Schema>(
        self: &Arc<Self>,
        slot: &str,
        value: &T,
    ) -> Result<SaveOperationId, SaveError> {
        let operation_id = self.backend().new_operation_id()?;
        self.enqueue(slot, operation_id, value)?;
        self.retry()?;
        Ok(operation_id)
    }

    pub(crate) fn retry_recovery(self: &Arc<Self>, recovery_due: bool) -> Result<(), SaveError> {
        if self.backend().write_unavailable_reason().is_some() {
            return Ok(());
        }
        // Some browsers lack BroadcastChannel. Periodically check an unresolved write there too.
        if self.waiting_for_recovery()? && (recovery_due || self.backend().take_change_hint()) {
            self.retry()?;
        }
        Ok(())
    }

    pub(crate) fn retry(self: &Arc<Self>) -> Result<(), SaveError> {
        if self.begin_write()? {
            let writer = self.clone();
            io_pool()
                .spawn_local(
                    async move { writer.write(|| writer.backend().take_change_hint()).await },
                )
                .detach();
        }
        Ok(())
    }
}
