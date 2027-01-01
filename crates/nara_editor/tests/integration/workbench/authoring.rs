use super::*;
use nara_reflect::Schema;
use nara_scene::components::Collider3dSource;

impl Workbench {
    fn assign_mesh(&mut self) -> bool {
        let selected = self.workspace().selected_asset.clone().unwrap();
        let (inspector, ws) = self.app.inspector_context().unwrap();
        inspector.assign_asset("nara.Collider3dSource::mesh", Some(&selected), ws)
    }
}

fn disk_collider(path: &Path, id: EntityUuid) -> Collider3dSource {
    let opened = EditorDocument::open(path).unwrap();
    let collider = opened
        .scene()
        .entities
        .iter()
        .find(|e| e.id == id)
        .unwrap()
        .typed::<Collider3dSource>()
        .unwrap()
        .unwrap();
    let cooked = nara_scene::cook::cook_scene(opened.scene(), &Default::default(), |_| {
        EditorDocument::open(path.with_file_name("work-light.prefab.ron"))
            .map(|doc| doc.scene().clone())
    });
    assert!(collider.validate().is_ok(), "{collider:?}");
    assert!(cooked.is_ok(), "{cooked:?}");
    collider
}

fn disk_collider_draft_shape(path: &Path, id: EntityUuid) -> String {
    let opened = EditorDocument::open(path).unwrap();
    let row = opened.scene().entities.iter().find(|e| e.id == id).unwrap();
    assert!(row.typed::<Collider3dSource>().is_err());
    let cooked = nara_scene::cook::cook_scene(opened.scene(), &Default::default(), |_| {
        EditorDocument::open(path.with_file_name("work-light.prefab.ron"))
            .map(|doc| doc.scene().clone())
    });
    assert!(cooked.is_err(), "{cooked:?}");
    row.components
        .get(&nara_reflect::ComponentTypeId::new(
            Collider3dSource::COMPONENT_ID,
        ))
        .and_then(|record| record.value())
        .and_then(|value| value.get("shape"))
        .and_then(|value| value.as_str())
        .unwrap()
        .to_owned()
}

#[test]
fn lighting_image_slots_reject_non_image_assets() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.inspect("Maintenance station");
        for id in ["nara.LocalLightOptics2d", "nara.LightSurface2d"] {
            let (inspector, ws) = ui.app.inspector_context().unwrap();
            assert!(inspector.add_component(id, ws));
            ui.inspector_frame();
        }
        let wrong = VfsPath::new("relay-robot.glb").unwrap();
        let before = ui.document().clone();
        for field in [
            "nara.LocalLightOptics2d::cookie",
            "nara.LightSurface2d::normal_map",
            "nara.LightSurface2d::specular_roughness_map",
            "nara.LightSurface2d::mask_map",
        ] {
            assert!(ui.has_row(field));
            ui.workspace().console.clear();
            let (inspector, ws) = ui.app.inspector_context().unwrap();
            assert!(!inspector.assign_asset(field, Some(&wrong), ws));
            assert!(ui.feedback().contains("Incompatible asset"), "{field}");
            assert_eq!(ui.document().entities, before.entities);
        }
    })
    .unwrap();
}

#[test]
fn mounted_collider_switches_save_and_cook_with_one_step_undo() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let id = ui.inspect("Maintenance station");
        let path = ui
            .workspace()
            .session()
            .document()
            .path()
            .unwrap()
            .to_owned();
        let original = disk_collider(&path, id);
        assert!(ui.has_row("nara.Collider3dSource::half_extents"));
        for field in ["radius", "mesh", "heights", "heightfield_scale", "vertices"] {
            assert!(!ui.has_row(&format!("nara.Collider3dSource::{field}")));
        }
        ui.workspace().selected_asset = Some(VfsPath::new("relay-robot.glb").unwrap());
        assert!(!ui.assign_mesh());
        assert!(ui.feedback().contains("available asset slot"));
        assert!(!ui.workspace().has_dirty_documents());
        assert_eq!(disk_collider(&path, id), original);

        ui.choose_shape("mesh_bounds");
        assert!(ui.has_row("nara.Collider3dSource::mesh"));
        ui.point(find_key(&ui.inspector, "cook-warning").unwrap());
        let warning = get_str(&ui.inspector.store, "nara.inspector.cook_notice").unwrap();
        assert!(
            warning.contains("Maintenance station")
                && warning.contains("mesh asset for mesh_bounds"),
            "{warning}"
        );
        ui.workspace().console.clear();
        ui.save_shortcut();
        assert!(
            ui.feedback()
                .contains("Saved with cook-blocking errors (1)")
        );
        assert_eq!(disk_collider_draft_shape(&path, id), "mesh_bounds");
        ui.inspector_frame();
        ui.workspace().selected_asset = Some(VfsPath::new("work-light.prefab.ron").unwrap());
        assert!(!ui.assign_mesh());
        assert!(!ui.workspace().has_dirty_documents());
        ui.workspace().selected_asset = Some(VfsPath::new("relay-robot.glb").unwrap());
        assert!(ui.assign_mesh(), "{}", ui.feedback());
        ui.inspector_frame();
        assert!(find_key(&ui.inspector, "cook-warning").is_err());
        ui.workspace().console.clear();
        ui.save_shortcut();
        assert!(ui.feedback().contains("Saved to disk"), "{}", ui.feedback());
        assert!(!ui.feedback().contains("cook-blocking"));
        let paired = disk_collider(&path, id);
        assert!(!paired.mesh.unwrap().is_primary());
        ui.inspector_frame();
        ui.choose_shape("cuboid");
        ui.save_shortcut();
        assert_eq!(disk_collider(&path, id), original);
        assert!(ui.workspace().undo());
        ui.save_shortcut();
        assert_eq!(disk_collider(&path, id), paired);
        assert!(ui.workspace().redo());
        ui.save_shortcut();
        assert_eq!(disk_collider(&path, id), original);
    })
    .unwrap();
}

#[test]
fn particle_mesh_uses_the_imported_product_and_undoes_in_one_step() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let id = ui.inspect("Maintenance station");
        let (inspector, ws) = ui.app.inspector_context().unwrap();
        assert!(inspector.add_component("nara.ParticleEmitter3dSource", ws));
        ui.inspector_frame();
        let before = ui.document().clone();
        let path = VfsPath::new("relay-robot.glb").unwrap();
        let (inspector, ws) = ui.app.inspector_context().unwrap();
        assert!(inspector.assign_asset("nara.ParticleEmitter3dSource::mesh", Some(&path), ws));
        let mesh = ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .typed::<nara_scene::components::ParticleEmitter3dSource>()
            .unwrap()
            .unwrap()
            .mesh
            .unwrap();
        assert!(!mesh.is_primary());
        assert_eq!(
            mesh.source_id(),
            ui.workspace().project.asset_reference(&path).unwrap().id
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn editor_control_arbitrates_real_tabs_drafts_and_redo() {
    use nara_project::dev_session::codegen::{CodegenError, CodegenOptions, run_codegen};

    use nara_editor_core::editor_ipc::{
        AuthoringConflictKind as Kind, EditorControlClient, EditorControlEnvelope,
        EditorControlRequest as Request, EditorControlResponse as Response,
    };
    with_workbench_stack(|| {
        let (project, ws) = fixture();
        drop(ws);
        let mut ui = Workbench::new(project.path());
        let runtime = tempfile::tempdir().unwrap();
        ui.workspace().bind_control_at(runtime.path());
        let ws = ui.workspace();
        let id = ws.active_tab().id;
        let path = ws
            .session()
            .document()
            .path()
            .unwrap()
            .strip_prefix(ws.project.directory())
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        let entity = ws.session().document().scene().entities[0].id;
        ws.select([entity]);
        let request = |ui: &mut Workbench, request| {
            let root = project.path().to_owned();
            let runtime = runtime.path().to_owned();
            let client = std::thread::spawn(move || {
                EditorControlClient::connect(&runtime, &root)
                    .unwrap()
                    .request(EditorControlEnvelope {
                        request_id: 1,
                        request,
                    })
                    .unwrap()
                    .response
            });
            drive(ui, client)
        };
        let codegen = |ui: &mut Workbench| {
            let root = project.path().to_owned();
            let options = CodegenOptions {
                check: false,
                editor_ipc_dir: Some(runtime.path().to_owned()),
            };
            drive(ui, std::thread::spawn(move || run_codegen(&root, &options)))
        };
        let acquire = |client: &str, path: &str| Request::AcquireAuthoringLease {
            client_id: client.into(),
            paths: vec![path.into()],
            ttl_ms: 30000,
        };
        let denied = |ui: &mut Workbench, path: &str, kind| {
            let response = request(ui, acquire("second", path));
            let Response::AuthoringLeaseDenied { conflicts } = response else {
                panic!("{response:?}")
            };
            assert!(
                conflicts.iter().any(|c| c.kind == kind && c.path == path),
                "{conflicts:?}"
            );
            conflicts
        };
        let Response::AuthoringLeaseGranted { lease_id, .. } =
            request(&mut ui, acquire("first", &path))
        else {
            panic!()
        };
        denied(&mut ui, &path, Kind::ActiveWriteLease);
        assert!(matches!(
            request(&mut ui, Request::ReleaseAuthoringLease { lease_id }),
            Response::AuthoringLeaseReleased { released: true, .. }
        ));
        ui.inspector_frame();
        let store = &mut ui.inspector.store;
        let field = store.find_path("nara.inspector.entity_name").unwrap();
        let (panel, _) = ui.app.inspector_context().unwrap();
        assert!(panel.edit_draft(store, field, Some("draft pending")));
        assert_eq!(
            denied(&mut ui, &path, Kind::InspectorDraft)[0].document_id,
            Some(id)
        );
        assert!(
            ui.app
                .inspector_context()
                .unwrap()
                .0
                .cancel_drafts(&mut ui.inspector.store, true)
        );
        ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        assert!(
            ui.workspace()
                .open_asset(&VfsPath::new("sector-2.scene.ron").unwrap())
        );
        assert_eq!(
            denied(&mut ui, &format!("{path}.meta"), Kind::DirtyTab)[0].document_id,
            Some(id)
        );
        denied(
            &mut ui,
            "src/generated/assets.rs",
            Kind::GeneratedSourceOpen,
        );
        let Err(CodegenError::EditorConflict(conflicts)) = codegen(&mut ui) else {
            panic!("The editor must deny codegen while an inactive tab is dirty");
        };
        assert_eq!(conflicts.len(), 2);
        assert!(
            conflicts
                .iter()
                .all(|c| c.kind == Kind::GeneratedSourceOpen)
        );
        assert!(!project.path().join("src/generated").exists());
        assert!(ui.workspace().switch_tab(id));
        assert!(ui.workspace().undo());
        assert!(!ui.workspace().session().is_dirty());
        assert_eq!(denied(&mut ui, &path, Kind::UndoHistoryConflict).len(), 1);
        assert_eq!(codegen(&mut ui).unwrap().written_files, 3);
        // An independent client can immediately claim the just-published file.
        assert!(matches!(
            request(&mut ui, acquire("second", "src/generated/assets.rs")),
            Response::AuthoringLeaseGranted { .. }
        ));
    })
    .unwrap();
}

fn drive<T>(ui: &mut Workbench, client: std::thread::JoinHandle<T>) -> T {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(8);
    while !client.is_finished() {
        assert!(Instant::now() < deadline);
        ui.app.poll_background();
        std::thread::park_timeout(Duration::from_millis(2));
    }
    client.join().unwrap()
}

#[test]
fn external_lease_blocks_workbench_save_and_inspector_apply_until_release() {
    use nara_project::dev_session::codegen::AuthoringLease;
    with_workbench_stack(|| {
        let (project, ws) = fixture();
        drop(ws);
        let mut ui = Workbench::new(project.path());
        let runtime = tempfile::tempdir().unwrap();
        let ws = ui.workspace();
        ws.bind_control_at(runtime.path());
        let scene = ws.session().document().path().unwrap().to_owned();
        let scene_path = scene
            .strip_prefix(ws.project.directory())
            .unwrap()
            .to_str()
            .unwrap()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let before = std::fs::read(&scene).unwrap();
        let image = "courier.png";
        let meta = ws.project.asset_directory().join(format!("{image}.meta"));
        let settings = std::fs::read(&meta).unwrap();
        let root = project.path().to_owned();
        let endpoint = runtime.path().to_owned();
        let lease = drive(
            &mut ui,
            std::thread::spawn(move || {
                AuthoringLease::acquire(
                    &root,
                    Some(&endpoint),
                    "cli",
                    &[
                        format!("{scene_path}.META").to_uppercase(),
                        "assets/COURIER.png".into(),
                    ],
                )
                .unwrap()
                .unwrap()
            }),
        );
        let ws = ui.workspace();
        let entity = ws.session().document().scene().entities[0].id;
        ws.select([entity]);
        ui.inspector_frame();
        let store = &mut ui.inspector.store;
        let field = store.find_path("nara.inspector.entity_name").unwrap();
        let (panel, ws) = ui.app.inspector_context().unwrap();
        assert!(panel.edit_draft(store, field, Some("leased rename")));
        assert!(!panel.apply_pending_drafts(store, ws));
        assert!(panel.has_drafts());
        assert!(panel.cancel_drafts(store, true));
        ws.create(Vec2::ZERO, None, None).unwrap();
        let blocked = ws.save(0);
        assert!(
            blocked.failures[0]
                .to_string()
                .contains("external write lease")
        );
        assert_eq!(std::fs::read(&scene).unwrap(), before);
        assert!(ws.session().is_dirty());
        ws.select([]);
        ws.selected_asset = Some(VfsPath::new(image).unwrap());
        ui.inspector_frame();
        let (panel, ws) = ui.app.inspector_context().unwrap();
        panel.edit_import("filter", ws);
        assert!(panel.import_pending());
        panel.edit_import("apply", ws);
        assert!(panel.import_pending());
        assert_eq!(std::fs::read(&meta).unwrap(), settings);
        assert!(ui.feedback().contains("external write lease"));
        drive(&mut ui, std::thread::spawn(move || drop(lease)));
        let (panel, ws) = ui.app.inspector_context().unwrap();
        panel.edit_import("apply", ws);
        assert!(!panel.import_pending());
        assert_ne!(std::fs::read(&meta).unwrap(), settings);
        assert_eq!(ws.save(0).saved_documents.len(), 1);
        assert_ne!(std::fs::read(&scene).unwrap(), before);
    })
    .unwrap();
}
