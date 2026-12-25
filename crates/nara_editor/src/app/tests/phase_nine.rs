use super::*;
use crate::panels::get_bool;
fn sync_hierarchy(ui: &mut Workbench) {
    ui.app.hierarchy_panel.sync(
        &mut ui.hierarchy.store,
        ui.app.workspace.as_ref().unwrap(),
        false,
    );
}

fn click_hierarchy(ui: &mut Workbench, key: &str) {
    sync_hierarchy(ui);
    click_pane(
        &mut ui.app,
        &mut ui.hierarchy,
        &mut ui.text,
        HIERARCHY,
        key,
        PointerButton::Primary,
    );
    sync_hierarchy(ui);
}

#[test]
fn remote_tab_follows_the_play_document_and_selects_sampled_entities() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        sync_hierarchy(&mut ui);
        assert_eq!(
            get_str(&ui.hierarchy.store, "nara.hierarchy.tab"),
            Some("tree")
        );
        click_hierarchy(&mut ui, "hierarchy-tab-remote");
        assert_eq!(
            get_bool(&ui.hierarchy.store, "nara.hierarchy.remote_empty"),
            Some(true)
        );
        assert_eq!(
            get_str(&ui.hierarchy.store, "nara.hierarchy.remote_status"),
            Some("Start Play to inspect live runtime entities")
        );
        let entity = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        stage_post_play_review(ui.workspace(), entity);
        ui.workspace().select([]);
        set_str(
            &mut ui.hierarchy.store,
            "nara.hierarchy.query",
            "New Entity",
        );
        for status in [JobStatus::Running, JobStatus::Idle] {
            ui.workspace().status = status;
            sync_hierarchy(&mut ui);
            let store = &ui.hierarchy.store;
            let rows = store
                .get(store.find_path("nara.hierarchy.remote_rows").unwrap())
                .unwrap()
                .as_list()
                .unwrap();
            assert_eq!(rows.len(), 1);
            let row = rows[0].as_object().unwrap();
            assert_eq!(row["label"].as_str(), Some("New Entity"));
            assert_eq!(row["badge"].as_str(), Some("1 live"));
            assert_eq!(
                row["summary"].as_str(),
                Some("rotation = W 0.811 · X 0.000 · Y 0.000 · Z 0.585")
            );
        }
        click_hierarchy(&mut ui, "remote-row");
        assert_eq!(ui.workspace().session().selection().active(), Some(entity));
        ui.inspector_frame();
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.entity_name"),
            Some("New Entity")
        );
        click_hierarchy(&mut ui, "hierarchy-tab-tree");
        assert_eq!(ui.workspace().outliner_lens, OutlinerLensKind::Spatial);
        assert_eq!(
            get_bool(&ui.hierarchy.store, "nara.hierarchy.remote_active"),
            Some(false)
        );
        set_str(
            &mut ui.overlay.store,
            "nara.palette.query",
            "View: Remote Scene Tree",
        );
        ui.frame();
        let palette = ui
            .overlay
            .store
            .get(ui.overlay.store.find_path("nara.palette.groups").unwrap())
            .unwrap()
            .as_list()
            .unwrap();
        assert_eq!(palette.len(), 1);
        let group = palette[0].as_object().unwrap();
        assert_eq!(group["heading"].as_str(), Some("View"));
        let items = group["items"].as_list().unwrap();
        assert_eq!(items.len(), 1);
        let item = items[0].as_object().unwrap();
        assert_eq!(item["label"].as_str(), Some("Remote Scene Tree"));
        assert_eq!(item["icon"].as_str(), Some("icon://nara.hierarchy"));
        assert!(
            item["keywords"]
                .as_str()
                .unwrap()
                .contains("View: Remote Scene Tree")
        );
        let id = item["id"].as_u64().unwrap();
        assert_eq!(id, CMD_TAB_REMOTE);
        ui.command(id);
        assert_eq!(ui.workspace().outliner_lens, OutlinerLensKind::Remote);
        let owner = ui.workspace().active_tab().id;
        let other = VfsPath::new("sector-2.scene.ron").unwrap();
        assert!(ui.workspace().open_asset(&other));
        sync_hierarchy(&mut ui);
        assert_eq!(
            get_str(&ui.hierarchy.store, "nara.hierarchy.remote_status"),
            Some("Open the Play scene to inspect its entities")
        );
        assert!(ui.workspace().switch_tab(owner));
        ui.workspace().dismiss_post_play();
        sync_hierarchy(&mut ui);
        assert_eq!(
            get_bool(&ui.hierarchy.store, "nara.hierarchy.remote_empty"),
            Some(true)
        );
    })
    .unwrap();
}
