#[path = "plugins/loot.rs"]
mod loot;

use fret_host::{HostSession, session::SurfaceCoordinates};
use nara_editor::{
    app::EditorApp,
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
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
            compile_editor_blueprint().unwrap(),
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
        let (dock, _, _) = docking::validate_document_json(&bytes).unwrap();
        assert_eq!(dock.all_items().len(), docking::builtin_factories().len());
        assert_eq!(
            host.dock_tabs_node(docking::ANIMATION),
            host.dock_tabs_node(docking::ASSETS)
        );
        host.restore_dockspace_document(&bytes, docking::pane_id_for_key)
            .unwrap();
        assert_eq!(host.snapshot_workspace().unwrap(), bytes);
    })
    .unwrap();
}
