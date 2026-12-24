use fret_core::UiValue;
use fret_data::DataStore;
use nara_editor::panels::{set_bool, set_str};
use nara_editor::{
    blueprints::{
        editor_text_cache, find_key, load_editor_module, mount_pane_surface, with_workbench_stack,
    },
    inspector::InspectorPanel,
    panels::{assets::AssetsPanel, console::ConsolePanel, hierarchy::HierarchyPanel, seed_shared},
};

#[test]
fn editor_fret_blueprints_compile_and_mount_all_six_panes() {
    with_workbench_stack(|| {
        let blueprint = load_editor_module().expect("load Nara editor .fretb package");
        let mut text = editor_text_cache(false);

        for (template, seed_fn) in [
            (
                "ScenePane",
                Box::new(|s: &mut DataStore| {
                    seed_shared(s, "Test", true, true);
                    nara_editor::app::seed_scene_store(s);
                }) as Box<dyn Fn(&mut DataStore)>,
            ),
            (
                "HierarchyPane",
                Box::new(|s: &mut DataStore| {
                    seed_shared(s, "Test", true, true);
                    HierarchyPanel::seed(s);
                }),
            ),
            (
                "InspectorPane",
                Box::new(|s: &mut DataStore| {
                    seed_shared(s, "Test", true, true);
                    InspectorPanel::seed(s);
                }),
            ),
            (
                "AssetsPane",
                Box::new(|s: &mut DataStore| {
                    seed_shared(s, "Test", true, true);
                    AssetsPanel::seed(s);
                }),
            ),
            (
                "AnimationPane",
                Box::new(|s: &mut DataStore| {
                    seed_shared(s, "Test", true, true);
                    InspectorPanel::seed_timeline(s);
                }),
            ),
            (
                "ConsolePane",
                Box::new(|s: &mut DataStore| {
                    seed_shared(s, "Test", true, true);
                    ConsolePanel::seed(s);
                    nara_editor::panels::set_value(
                        s,
                        "nara.console.rows",
                        nara_editor::panels::list([nara_editor::panels::obj([
                            ("id", fret_core::UiValue::U64(1)),
                            ("time", "#0001".into()),
                            ("level", fret_core::UiValue::U64(0)),
                            ("level_label", fret_core::UiValue::Null),
                            ("message", "Ready".into()),
                            ("repeats", fret_core::UiValue::I64(1)),
                            ("detail", "".into()),
                        ])]),
                    );
                }),
            ),
        ] {
            let mut store = DataStore::new();
            seed_fn(&mut store);
            let (surface, _mount) = mount_pane_surface(&blueprint, template, store, &mut text)
                .unwrap_or_else(|e| panic!("failed to mount {template}: {e:#}"));
            if template == "ScenePane" {
                assert!(find_key(&surface, "viewport").is_ok());
            }
        }
    })
    .expect("workbench thread completed");
}
#[test]
fn folder_navigation_includes_empty_directories_counts_and_combined_filters() {
    fn items(store: &DataStore, path: &str) -> Vec<UiValue> {
        store
            .get(store.find_path(path).unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .to_vec()
    }
    let (_copy, mut ws) = super::projects::fixture();
    ws.create_asset_folder("phase2/empty").unwrap();
    ws.create_asset_document("phase2/nested", "Beacon", false)
        .unwrap();
    ws.create_asset_document("phase2/nested", "Beacon", true)
        .unwrap();
    let mut panel = AssetsPanel::default();
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false);
    let folders = items(&store, "nara.assets.folders");
    let folder = |label: &str| {
        folders
            .iter()
            .filter_map(UiValue::as_object)
            .find(|row| row.get("label").and_then(UiValue::as_str) == Some(label))
            .unwrap()
    };
    assert_eq!(
        folder("empty").get("count").and_then(UiValue::as_i64),
        Some(0)
    );
    assert_eq!(
        folder("nested").get("count").and_then(UiValue::as_i64),
        Some(2)
    );
    assert_eq!(
        folder("nested").get("depth").and_then(UiValue::as_i64),
        Some(2)
    );
    panel.set_folder_by_key(folder("nested").get("id").unwrap().as_u64().unwrap());
    panel.sync(&mut store, &ws, false);
    assert_eq!(items(&store, "nara.assets.tiles").len(), 2);
    assert_eq!(items(&store, "nara.assets.breadcrumbs").len(), 3);
    set_str(&mut store, "nara.assets.query", "  BEACON  ");
    for (filter, expected) in [
        ("all", 2),
        ("scenes", 1),
        ("prefabs", 1),
        ("models", 0),
        ("audio", 0),
        ("ui", 0),
        ("other", 0),
    ] {
        set_str(&mut store, "nara.assets.type_filter", filter);
        panel.sync(&mut store, &ws, false);
        assert_eq!(
            items(&store, "nara.assets.tiles").len(),
            expected,
            "{filter}"
        );
    }
    set_str(&mut store, "nara.assets.type_filter", "scenes");
    set_str(&mut store, "nara.assets.query", "missing");
    panel.sync(&mut store, &ws, false);
    assert!(items(&store, "nara.assets.tiles").is_empty());
    panel.set_folder_by_index(0);
    panel.sync(&mut store, &ws, false);
    assert!(panel.current_folder().is_empty());
    assert!(panel.create_asset(&mut ws, "folder"));
    panel.sync(&mut store, &ws, false);
    assert!(items(&store, "nara.assets.folders").iter().any(|row| {
        row.as_object()
            .unwrap()
            .get("label")
            .and_then(UiValue::as_str)
            == Some("NewFolder")
    }));
}
#[cfg(test)]
#[test]
fn success_is_counted_and_filterable_separately_from_info() {
    let (_copy, mut ws) = super::projects::fixture();
    ws.console.clear();
    ws.info("details");
    ws.success("saved");
    let mut store = DataStore::new();
    ConsolePanel::seed(&mut store);
    let mut panel = ConsolePanel::default();
    set_bool(&mut store, "nara.console.info", false);
    panel.sync(&mut store, &ws, false, false);
    let rows = |store: &DataStore| {
        store
            .get(store.find_path("nara.console.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .len()
    };
    assert_eq!(rows(&store), 1);
    set_bool(&mut store, "nara.console.success", false);
    panel.sync(&mut store, &ws, false, false);
    assert_eq!(rows(&store), 0);
    let counts = store
        .get(store.find_path("nara.console.severity_counts").unwrap())
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        counts
            .get("success")
            .unwrap()
            .as_object()
            .unwrap()
            .get("raw"),
        Some(&UiValue::I64(1))
    );
}
