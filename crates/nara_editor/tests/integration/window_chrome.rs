#[path = "../plugins/loot.rs"]
mod loot;

use fret_host::{HostSession, session::SurfaceCoordinates};
use nara_editor::{
    app::EditorApp,
    blueprints::{editor_text_cache, load_editor_module, with_workbench_stack},
    docking,
};
use nara_project::workflow::ProjectTrust;

#[test]
fn registered_window_chrome_survives_six_pane_workspace_restore() {
    with_workbench_stack(|| {
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (mut app, surfaces) = EditorApp::build(
            load_editor_module().unwrap(),
            &mut text,
            wgpu::Instance::new(descriptor),
            Default::default(),
            None,
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        let mut host = surfaces
            .into_host(|scene| Ok(HostSession::new(Default::default(), scene)))
            .unwrap();
        *host.text_cache_mut() = text;
        docking::install_workspace(&mut host, None, &mut app).unwrap();
        host.present_dock_layout(&app, SurfaceCoordinates::new([1440, 900], 1., 1.))
            .unwrap();
        let config = host.dock_layout_config().unwrap();
        assert_eq!(config.surface_padding, dockspace::EdgeInsets::uniform(6.));
        assert_eq!(
            (
                config.pane_gap,
                config.splitter_thickness,
                config.splitter_hit_extent
            ),
            (6., 1., 8.)
        );
        for factory in docking::builtin_factories() {
            let id = factory.reserved.unwrap();
            assert!(host.dock_tab_decoration(id).unwrap().icon().is_some());
            assert!(host.surface(id).unwrap().store.icon("nara.brand").is_some());
        }
        assert_eq!(
            host.dock_tabs_node(docking::ASSETS),
            host.dock_tabs_node(docking::CONSOLE)
        );
        let bytes = host.snapshot_workspace().unwrap();
        let (dock, keys, items) = docking::validate_document_json(&bytes).unwrap();
        assert_eq!(dock.all_items().len(), docking::builtin_factories().len());
        assert_eq!(
            host.dock_tabs_node(docking::ANIMATION),
            host.dock_tabs_node(docking::ASSETS)
        );
        for (&pane, &item) in &items {
            let node = dock.item_location(item).unwrap().node;
            let expected = if matches!(
                pane,
                docking::ASSETS | docking::CONSOLE | docking::ANIMATION
            ) {
                3
            } else {
                1
            };
            assert_eq!(dock.pinned_tab_count(node), expected);
            assert!(!dock.can_close_tab(node, dockspace::TabKey::Item(item)));
        }
        let validated = dock.save_document(&keys, None).unwrap().to_json().unwrap();
        host.restore_dockspace_document(validated.as_bytes(), docking::pane_id_for_key)
            .unwrap();
        let restored = host.snapshot_workspace().unwrap();
        assert_eq!(restored, bytes);
        let (mut dock, mut keys, items) = docking::validate_document_json(&restored).unwrap();
        let mut dynamic = Vec::new();
        for (key, anchor) in [
            ("inspector/locked/current", docking::INSPECTOR),
            ("ext/sample.loot/weights/one", docking::ASSETS),
        ] {
            let item = keys.ensure_item(key);
            let node = dock.item_location(items[&anchor]).unwrap().node;
            dock.add_item(item, node, dockspace::DropZone::Center, None)
                .unwrap();
            dynamic.push(item);
        }
        let mut titles = fret_dockspace::TabTextNodes::new();
        for (id, key) in keys.iter() {
            titles.set_title(id, key.as_str());
        }
        let style = fret_core::text::TextStyle::default();
        let style = style.resolve(fret_core::layout::Direction::Ltr, None, 13.);
        let solved = fret_dockspace::DockChromeState::new()
            .solve(
                &dock,
                docking::DOCK_SURFACE,
                dockspace::LogicalRect::new(0., 36., 1440., 840.).unwrap(),
                dockspace::LayoutDirection::Ltr,
                &fret_dockspace::StaticMetrics::default(),
                &mut fret_dockspace::TabLabelMeasurer::new(
                    host.text_cache_mut(),
                    &mut titles,
                    style,
                    1.,
                ),
            )
            .unwrap();
        for &item in items.values().chain(&dynamic) {
            let group = dock.item_location(item).unwrap().node;
            let key = dockspace::TabKey::Item(item);
            let tab = solved
                .strip(group)
                .unwrap()
                .tabs
                .iter()
                .find(|tab| tab.key == key)
                .unwrap();
            let closable = dynamic.contains(&item);
            assert_eq!(tab.pinned, !closable);
            assert_eq!(dock.can_close_tab(group, key), closable);
            assert_eq!(tab.close_bounds().is_some(), closable);
        }
    })
    .unwrap();
}
