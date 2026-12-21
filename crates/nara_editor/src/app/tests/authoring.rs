use super::*;
use nara_editor_core::EditorCommand;
use nara_scene::components::{Collider3dSource, ColliderSource};

impl Workbench {
    pub(super) fn choose_shape(&mut self, shape: &str) {
        self.control("nara.Collider3dSource::shape", "choice");
        self.tap("inspector-enum");
        let option = nodes(&self.inspector, "enum-option")
            .into_iter()
            .find(|&n| {
                self.inspector
                    .tree
                    .authored_semantics(n)
                    .unwrap()
                    .label
                    .as_deref()
                    == Some(shape)
            })
            .unwrap();
        self.tap_at(self.point(option));
    }

    fn has_row(&self, name: &str) -> bool {
        let store = &self.inspector.store;
        store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .any(|r| r.as_object().unwrap()["id"].as_str() == Some(name))
    }

    fn feedback(&mut self) -> String {
        self.workspace()
            .console
            .entries()
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn assign_mesh(&mut self) -> bool {
        let selected = self.workspace().selected_asset.clone().unwrap();
        self.app.inspector_panel.assign_asset(
            "nara.Collider3dSource::mesh",
            Some(&selected),
            self.app.workspace.as_mut().unwrap(),
        )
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
            assert!(
                ui.app
                    .inspector_panel
                    .add_component(id, ui.app.workspace.as_mut().unwrap())
            );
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
            assert!(!ui.app.inspector_panel.assign_asset(
                field,
                Some(&wrong),
                ui.app.workspace.as_mut().unwrap()
            ));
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
fn mounted_2d_collider_discriminator_switches_geometry_and_undoes() {
    with_workbench_stack(|| {
        let (project, ws) = fixture();
        drop(ws);
        let mut ui = Workbench::new(project.path());
        let id = ui.inspect("Courier");
        let before = ui.document().clone();
        assert!(ui.has_row("nara.ColliderSource::radius"));
        assert!(!ui.has_row("nara.ColliderSource::half_extents"));
        ui.tap("collider-box");
        assert!(!ui.has_row("nara.ColliderSource::radius"));
        assert!(ui.has_row("nara.ColliderSource::half_extents"));
        let collider = ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .typed::<ColliderSource>()
            .unwrap()
            .unwrap();
        assert!(collider.radius.is_none() && collider.half_extents.min_element() > 0.);
        ui.round_trip(&before);
        let before = ui.document().clone();
        ui.tap("collider-circle");
        assert!(ui.has_row("nara.ColliderSource::radius"));
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn save_reports_drafts_with_and_without_committed_changes() {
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
        let before = std::fs::read(&path).unwrap();
        ui.replace_text("inspector-entity-name", "Station B");
        ui.point(find_key(&ui.inspector, "name-pending").unwrap());
        ui.workspace().console.clear();
        ui.press(
            KeyCode::Character("s".into()),
            ui.inspector.tree.shortcut_platform().primary_modifiers(),
        );
        let message = ui.feedback();
        assert!(
            message.contains("0 documents")
                && message.contains("1 unapplied Inspector draft")
                && message.contains("Apply, then Save"),
            "{message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let other = ui
            .document()
            .entities
            .iter()
            .find(|e| e.id != id)
            .unwrap()
            .id;
        assert!(ui.workspace().apply(EditorCommand::Rename {
            entity: other,
            name: "Saved other".into()
        }));
        ui.frame();
        ui.workspace().console.clear();
        ui.save_shortcut();
        let message = ui.feedback();
        assert!(
            message.contains("1 document") && message.contains("1 unapplied Inspector draft"),
            "{message}"
        );
        assert_eq!(ui.app.inspector_panel.draft_count(), 1);
        let disk = EditorDocument::open(&path).unwrap();
        let name = |id| {
            disk.scene()
                .entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .name
                .as_str()
        };
        assert_eq!(name(other), "Saved other");
        assert_eq!(name(id), "Maintenance station");
        ui.inspector_frame();
        ui.point(find_key(&ui.inspector, "name-pending").unwrap());
    })
    .unwrap();
}

#[test]
fn locked_inspector_opens_confirmation_and_refuses_a_stale_apply() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        let entity = ui.inspect("Power cell A");
        ui.tap("collider-box");
        let (id, mut locked) = ui.locked_inspector();
        click_pane(
            &mut ui.app,
            &mut locked,
            &mut ui.text,
            id,
            "collider-apply",
            PointerButton::Primary,
        );
        ui.frame();
        assert!(find_key(&ui.overlay, "prefab-modal").is_ok());
        let (source, _, edit) = ui.app.pending_prefab_apply.clone().unwrap();
        assert_eq!(source, id);
        ui.workspace().create(Vec2::ONE, None, None).unwrap();
        ui.click("prefab-confirm");
        assert!(ui.app.pending_prefab_apply.is_none());
        assert!(
            ui.workspace()
                .session()
                .prefab_overrides(entity)
                .contains(&edit)
        );
    })
    .unwrap();
}

#[test]
fn inherited_circle_actions_survive_the_hidden_radius() {
    with_workbench_stack(|| {
        let (project, ws) = fixture();
        drop(ws);
        let mut ui = Workbench::new(project.path());
        let entity = ui.inspect("Power cell A");
        ui.tap("collider-box");
        assert!(!ui.has_row("nara.ColliderSource::radius"));
        ui.tap("collider-reset");
        assert!(ui.has_row("nara.ColliderSource::radius"));
        ui.tap("collider-box");
        ui.tap("collider-apply");
        let (_, _, edit) = ui.app.pending_prefab_apply.clone().unwrap();
        assert_eq!(edit.instance, entity);
        assert_eq!(edit.path().field().top_level_field(), Some("radius"));
        assert!(ui.workspace().apply_to_prefab(&edit));
        assert!(
            !ui.workspace()
                .session()
                .prefab_overrides(entity)
                .iter()
                .any(|e| e.path() == edit.path())
        );
        assert!(ui.workspace().undo());
    })
    .unwrap();
}

#[test]
fn mounted_alpha_scrub_applies_the_pending_hex_in_one_edit() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let light = ui.inspect("Skylight");
        ui.tap("inspector-swatch");
        let before = ui.document().clone();
        ui.replace_text("picker-hex", "#FF000080");
        ui.scrub(
            ui.control("nara.DirectionalLight::color", "alpha"),
            -10.,
            None,
        );
        let color = ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == light)
            .unwrap()
            .components[&nara_reflect::ComponentTypeId::new("nara.DirectionalLight")]
            .value()
            .unwrap()
            .get("color")
            .unwrap();
        for (k, v) in [("r", 1.), ("g", 0.), ("b", 0.)] {
            assert!((color.get(k).unwrap().as_f64().unwrap() - v).abs() < 1e-6);
        }
        assert!(color.get("a").unwrap().as_f64().unwrap() < 128. / 255.);
        assert_eq!(ui.app.inspector_panel.draft_count(), 0);
        ui.round_trip(&before);
    })
    .unwrap();
}
