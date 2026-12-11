use std::sync::{Arc, Mutex};

use nara::{
    asset::{
        AssetProductRef, SegmentBudgetConfig, SegmentCancellation, load_asset_sync,
        web::{wasm_bindgen, wasm_bindgen_futures},
    },
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::{App, First, RealTime, Resource, RuntimeAssetSource, World},
    save::prelude::*,
    scene::{SceneAsset, SceneManager},
    tasks::io_pool,
};

use super::{save_startup::blocks_input, settings};
use crate::campaign::{Campaign, PROGRESS_SLOT, PendingSector, progress_config};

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

#[derive(Resource)]
pub(super) struct PendingSaves;

#[derive(Default, Resource)]
struct WebSaves {
    settings_notice: Option<String>,
    notice: String,
}

pub(super) fn restore_saves(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let progress = progress_config(PROGRESS_SLOT)?;
    let settings = settings::save_config()?;
    app.world_mut()?.resource_mut::<Campaign>().save =
        Some(ManagedSaveSlot::with_role(progress, "campaign"));
    app.insert_resource(ManagedSaveSlot::with_role(settings, "settings"))?;
    app.insert_resource(PendingSaves)?;
    app.init_resource::<WebSaves>()?;
    app.add_systems(First, poll_web_saves)?;
    Ok(())
}

pub(super) fn settings_notice(world: &World) -> Option<&str> {
    world.get_resource::<WebSaves>()?.settings_notice.as_deref()
}

fn poll_web_saves(world: &mut World) -> SystemResult {
    world.resource_scope(|world, mut saves: nara::ecs::Mut<WebSaves>| {
        super::poll_saves(world)?;
        let progress = world
            .resource::<Campaign>()
            .save
            .as_ref()
            .map(ManagedSaveSlot::status);
        let settings = settings::storage_status(world);
        let waiting = blocks_input(world.resource::<RealTime>().elapsed, [progress, settings]);
        let progress_notice = storage_notice("Progress", progress, !waiting);
        saves.settings_notice = storage_notice("Settings", settings, !waiting);
        let notice = progress_notice
            .as_deref()
            .into_iter()
            .chain(saves.settings_notice.as_deref())
            .collect::<Vec<_>>()
            .join(" ");
        if !waiting {
            world.remove_resource::<PendingSaves>();
        }
        if notice != saves.notice {
            notify_web_save_status((!notice.is_empty()).then_some(notice.as_str()));
            saves.notice = notice;
        }
        Ok(())
    })
}

fn storage_notice(label: &str, status: Option<&SaveSlotStatus>, timed_out: bool) -> Option<String> {
    match status {
        Some(SaveSlotStatus::ReadOnly(error)) => {
            Some(format!("{label} storage is read-only ({error})."))
        }
        Some(SaveSlotStatus::Error(error)) => {
            Some(format!("{label} storage could not load or save ({error})."))
        }
        None | Some(SaveSlotStatus::Loading) if timed_out => Some(format!(
            "{label} is still loading. Saving will resume after recovery."
        )),
        _ => None,
    }
}
