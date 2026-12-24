use super::*;
pub(super) fn open_spatial_tab(ws: &mut Workspace) -> nara_core::DocumentId {
    use nara_core::DocumentId;
    let id = DocumentId::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let session = EditorSession::new_untitled(id, ws.session().registry().clone()).unwrap();
    ws.documents.open_scene(session).unwrap();
    ws.active_tab = ws.tabs.len();
    ws.tabs.push(nara_editor::workspace::DocumentTab {
        id,
        title: "Spatial".into(),
        opened_asset: None,
    });
    id
}

pub(super) fn scene_pane() -> (
    fret_host::session::HostedSurface,
    fret_data::patch::MountedBlueprint,
    NodeId,
) {
    use nara_editor::{
        blueprints::{editor_text_cache, find_key, load_editor_module, mount_pane_surface},
        panels::seed_shared,
    };

    let mut store = fret_data::DataStore::new();
    seed_shared(&mut store, "Drag test", true, false);
    nara_editor::app::seed_scene_store(&mut store);
    let mut text = editor_text_cache(false);
    let (mut ui, mount) = mount_pane_surface(
        &load_editor_module().unwrap(),
        "ScenePane",
        store,
        &mut text,
    )
    .unwrap();
    ui.layout(
        UiSurface::ScreenOverlay {
            width: 800.0,
            height: 600.0,
            scale_factor: 1.0,
        },
        &mut text,
    )
    .unwrap();
    let node = find_key(&ui, "viewport").unwrap();
    (ui, mount, node)
}
