use nara::{
    asset::{
        SegmentBudgetConfig,
        web::{wasm_bindgen, wasm_bindgen_futures},
    },
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::{App, First, RealTime, Resource, RuntimeAssetSource, World},
    save::prelude::*,
};

use super::{save_startup::blocks_input, settings};
use crate::campaign::{Campaign, PROGRESS_SLOT, progress_config};

// An explicit bindgen start suppresses the desktop binary's synchronous main on Web.
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn init_web() {}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    run()
        .await
        .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

pub(super) async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let source =
        RuntimeAssetSource::preload_web_source(SegmentBudgetConfig::wasm_standard()).await?;
    let mut app = super::web_app_with_source(source)?;
    app.run()?;
    Ok(())
}

#[derive(Resource)]
pub(super) struct PendingSaves;

#[derive(Default, Resource)]
struct WebSaves {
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

// retry_access installs its worker on the slot on first poll. Dropping the waiter is
// cancellation safe. Normal frame polling finishes it before the queued checkpoint.
pub(super) fn retry_access<T: nara::reflect::Schema>(slot: &mut ManagedSaveSlot<T>) {
    use std::task::{Context, Poll, Waker};
    let mut retry = std::pin::pin!(slot.retry_access());
    match retry.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        // Repeated input can coalesce a newer checkpoint behind the active probe.
        Poll::Pending | Poll::Ready(Ok(()) | Err(SaveError::SlotBusy)) => {}
        Poll::Ready(Err(error)) => {
            eprintln!("Night Relay could not restore storage access: {error}");
        }
    }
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
        let mut notice = world.resource::<super::storage::SaveWarnings>().message();
        if !waiting && [progress, settings].contains(&Some(&SaveSlotStatus::Loading)) {
            notice.push_str(" Saving will resume when storage finishes loading.");
        }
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
