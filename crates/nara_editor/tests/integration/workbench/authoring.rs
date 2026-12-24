use super::*;
use nara_scene::components::Collider3dSource;

impl Workbench {
    fn assign_mesh(&mut self) -> bool {
        let selected = self.workspace().selected_asset.clone().unwrap();
        let (inspector, ws) = self.app.inspector_context().unwrap();
        inspector.assign_asset("nara.Collider3dSource::mesh", Some(&selected), ws)
    }
}

fn disk_collider(path: &Path, id: EntityUuid, complete: bool) -> Collider3dSource {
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
    assert_eq!(collider.validate().is_ok(), complete, "{collider:?}");
    assert_eq!(cooked.is_ok(), complete, "{cooked:?}");
    collider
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
        let original = disk_collider(&path, id, true);
        assert!(ui.has_row("nara.Collider3dSource::half_extents"));
        for field in ["radius", "mesh", "heights", "heightfield_scale", "vertices"] {
            assert!(!ui.has_row(&format!("nara.Collider3dSource::{field}")));
        }
        ui.workspace().selected_asset = Some(VfsPath::new("relay-robot.glb").unwrap());
        assert!(!ui.assign_mesh());
        assert!(ui.feedback().contains("available asset slot"));
        assert!(!ui.workspace().has_dirty_documents());
        assert_eq!(disk_collider(&path, id, true), original);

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
        assert_eq!(disk_collider(&path, id, false).shape, "mesh_bounds");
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
        assert!(ui.feedback().contains("Saved to disk"));
        assert!(!ui.feedback().contains("cook-blocking"));
        let paired = disk_collider(&path, id, true);
        assert!(!paired.mesh.unwrap().is_primary());
        ui.inspector_frame();
        ui.choose_shape("cuboid");
        ui.save_shortcut();
        assert_eq!(disk_collider(&path, id, true), original);
        assert!(ui.workspace().undo());
        ui.save_shortcut();
        assert_eq!(disk_collider(&path, id, true), paired);
        assert!(ui.workspace().redo());
        ui.save_shortcut();
        assert_eq!(disk_collider(&path, id, true), original);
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
