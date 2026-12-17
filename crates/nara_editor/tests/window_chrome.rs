use fret_host::HostSession;
use nara_editor::{
    app::EditorApp,
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
    docking,
};
use nara_project::workflow::ProjectTrust;

#[test]
fn registered_window_chrome_survives_five_pane_workspace_restore() {
    with_workbench_stack(|| {
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (_app, surfaces) = EditorApp::build(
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
        docking::install_workspace(&mut host, None).unwrap();
        let bytes = host.snapshot_workspace().unwrap();
        let (dock, _, _) = docking::validate_document_json(&bytes).unwrap();
        assert_eq!(dock.all_items().len(), 5);
        host.restore_dockspace_document(&bytes, docking::pane_id_for_key)
            .unwrap();
        assert_eq!(host.snapshot_workspace().unwrap(), bytes);
    })
    .unwrap();
}
