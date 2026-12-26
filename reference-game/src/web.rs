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
    app.insert_resource(nara::render_core::gpu::RenderMemoryBudget::wasm_standard())?;
    app.run()?;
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
