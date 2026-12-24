mod authoring;
mod clips;
mod interactions;
mod tools;
use super::projects::{copy_vault_project, fixture};
use fret_core::UiValue;
use fret_core::{
    InputEvent, InputResponse, KeyCode, KeyStroke, Modifiers, NodeId, PointerButton, PointerId,
    layout::ViewportMetrics, text::TextLayoutCache,
};
use fret_data::frame::SurfaceFrameInput;
use fret_host::{
    HostApp, HostCommand, HostWindowId, SurfaceId,
    session::{ClipboardService, HostedSurface},
};
use nara_core::{EntityUuid, Vec2, vfs::VfsPath};
use nara_editor::{
    app::EditorApp,
    blueprints::{editor_text_cache, find_key, load_editor_module, with_workbench_stack},
    docking::{INSPECTOR, OVERLAY, SCENE},
    panels::get_str,
    workspace::Workspace,
};
use nara_editor_core::{EditorCommand, EditorDocument};
use nara_project::workflow::ProjectTrust;
use nara_render_host::encode_rgba8_png;
use nara_scene::components::ColliderSource;
use nara_scene::spatial::Transform;
use std::{path::Path, sync::Arc};
#[path = "../support/workbench.rs"]
mod harness;
use harness::*;
mod clipboard;
mod thumbnail;
mod timeline;

#[test]
fn mounted_rotation_and_mixed_vec3_scrubs_acknowledge_and_undo() {
    with_workbench_stack(|| {
        let (copy, ws) = fixture();
        drop(ws);
        let mut ui = Workbench::new(copy.path());
        let a = ui
            .workspace()
            .create(Vec2::new(1., 2.), None, None)
            .unwrap();
        let b = ui
            .workspace()
            .create(Vec2::new(3., 4.), None, None)
            .unwrap();
        ui.inspector_frame();
        let before = ui.document().clone();
        ui.scrub(ui.control("nara.Transform::rotation", "z"), 20., None);
        assert!(rotation(ui.document(), b) > rotation(&before, b));
        ui.round_trip(&before);
        ui.workspace().select([a, b]);
        ui.inspector_frame();
        let before = ui.document().clone();
        let x = ui.control("nara.Transform::translation", "x");
        ui.scrub(x, 20., None);
        let pane = &ui.inspector;
        assert_eq!(
            pane.controls
                .state(pane.controls.control(x).unwrap())
                .unwrap()
                .accepted_value(),
            &UiValue::Null
        );
        for (id, expected) in [(a, 1.2), (b, 3.2)] {
            let row = ui
                .document()
                .entities
                .iter()
                .find(|row| row.id == id)
                .unwrap();
            let position = row.typed::<Transform>().unwrap().unwrap().translation;
            assert!((position.x - expected).abs() < 1e-5, "{position:?}");
        }
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_vec3_cross_axis_scrub_is_one_transaction() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        // Studio stacks axes on narrow inspectors. A vertical sweep joins the second axis.
        ui.inspector_width = 216.;
        let id = ui.inspect("Maintenance station");
        let field = "nara.Transform::translation";
        assert!(ui.point(ui.control(field, "x"))[1] < ui.point(ui.control(field, "y"))[1]);
        let before = ui.document().clone();
        ui.scrub(ui.control(field, "x"), 10., Some(ui.control(field, "y")));
        let translation = |doc: &nara_scene::authoring::SceneDocument| {
            doc.entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .typed::<nara_scene::spatial::Transform>()
                .unwrap()
                .unwrap()
                .translation
        };
        let delta = translation(ui.document()) - translation(&before);
        assert!(delta.x > 0. && delta.y > 0. && delta.z == 0., "{delta:?}");
        ui.round_trip(&before);

        // Crossing a horizontal neighbor must not start another edit.
        ui.inspector_width = 440.;
        ui.inspector_frame();
        let before = ui.document().clone();
        let x = ui.control(field, "x");
        let y = ui.control(field, "y");
        let dx = ui.point(y)[0] - ui.point(x)[0];
        assert!(dx > 0.);
        ui.scrub(x, dx, None);
        let delta = translation(ui.document()) - translation(&before);
        assert!(delta.x > 0. && delta.y == 0. && delta.z == 0., "{delta:?}");
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_select_commits_choice_and_undoes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let entity = ui.inspect("Maintenance station");
        let before = ui.document().clone();
        ui.choose_shape("sphere");
        let collider = &ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == entity)
            .unwrap()
            .components[&nara_reflect::ComponentTypeId::new("nara.Collider3dSource")];
        assert_eq!(
            collider.value().unwrap().get("shape").unwrap().as_str(),
            Some("sphere")
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_hue_strip_changes_the_scene_and_undoes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.inspect("Skylight");
        ui.tap("inspector-swatch");
        ui.replace_text("picker-hex", "#FF0000");
        ui.press(KeyCode::Enter, Modifiers::default());
        let before = ui.document().clone();
        ui.tap("picker-hue");
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_color_channels_and_hex_commit_and_undo() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let light = ui.inspect("Skylight");
        ui.tap("inspector-swatch");
        for port in ["red", "green", "blue", "alpha"] {
            let before = ui.document().clone();
            ui.scrub(ui.control("nara.DirectionalLight::color", port), -10., None);
            ui.round_trip(&before);
        }
        let before = ui.document().clone();
        ui.replace_text("picker-hex", "#FF000080");
        assert_eq!(ui.app.inspector().draft_count(), 1);
        ui.press(KeyCode::Enter, Modifiers::default());
        assert_eq!(ui.app.inspector().draft_count(), 0);
        let component = &ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == light)
            .unwrap()
            .components[&nara_reflect::ComponentTypeId::new("nara.DirectionalLight")];
        let color = component.value().unwrap().get("color").unwrap();
        for (channel, expected) in [("r", 1.), ("g", 0.), ("b", 0.), ("a", 128. / 255.)] {
            assert!((color.get(channel).unwrap().as_f64().unwrap() - expected).abs() < 1e-6);
        }
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_escape_dismisses_popovers_without_discarding_name() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        for (entity, trigger) in [
            ("Skylight", "inspector-swatch"),
            ("Maintenance station", "inspector-enum"),
        ] {
            ui.inspect(entity);
            ui.replace_text("inspector-entity-name", "Pending");
            let pending = ui.app.inspector().draft_count();
            assert!(pending > 0);
            ui.tap(trigger);
            let content = if trigger == "inspector-swatch" {
                "picker-hex"
            } else {
                "enum-option"
            };
            assert!(ui.visible(content));
            ui.press(KeyCode::Escape, Modifiers::default());
            assert!(!ui.visible(content));
            assert_eq!(ui.app.inspector().draft_count(), pending);
            assert_eq!(
                get_str(&ui.inspector.store, "nara.inspector.entity_name"),
                Some("Pending")
            );
        }
    })
    .unwrap();
}

impl Workbench {
    fn visible(&self, key: &str) -> bool {
        nodes(&self.inspector, key).iter().any(|&n| {
            self.inspector.tree.layers().paint_order().next().is_some()
                && self
                    .inspector
                    .tree
                    .visual_bounds(n)
                    .is_some_and(|b| b.width > 0. && b.height > 0.)
        })
    }
}

#[test]
fn mounted_add_component_dismisses_and_clears_filter() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.inspect("Skylight");
        ui.tap("add-component");
        assert!(ui.visible("component-search"));
        ui.tap_at([6., 6.]);
        assert!(!ui.visible("component-search"));
        ui.tap("add-component");
        ui.press(KeyCode::Escape, Modifiers::default());
        assert!(!ui.visible("component-search"));
        ui.tap("add-component");
        ui.replace_text("component-search", "Sensor3d");
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.search"),
            Some("Sensor3d")
        );
        ui.inspect("Maintenance station");
        assert!(!ui.visible("component-search"));
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.search"),
            Some("")
        );
        ui.tap("add-component");
        ui.replace_text("component-search", "Sensor3d");
        let before = ui.document().clone();
        ui.tap("component-option");
        assert!(!ui.visible("component-search"));
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.search"),
            Some("")
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_toolbar_arrows_move_focus_between_shortcuts() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let tools = nodes(&ui.scene, "viewport-tool");
        let shortcut = |key: &str| {
            tools
                .iter()
                .copied()
                .find(|&n| {
                    ui.scene.tree.authored_semantics(n).is_some_and(|sem| {
                        sem.properties
                            .as_ref()
                            .and_then(|p| p.keyshortcuts.as_deref())
                            == Some(key)
                    })
                })
                .unwrap()
        };
        let (select, move_tool) = (shortcut("Q"), shortcut("W"));
        ui.scene.tree.set_focus(Some(select));
        ui.dispatch(InputEvent::KeyDown {
            stroke: KeyStroke::logical(
                KeyCode::Arrow(fret_core::NavDirection::Right),
                Modifiers::default(),
            ),
            repeat: false,
        });
        assert_eq!(ui.scene.tree.focused(), Some(move_tool));
    })
    .unwrap();
}

#[test]
fn mounted_target_switch_retires_color_and_select_layers() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        for (entity, trigger, next) in [
            ("Skylight", "inspector-swatch", "Ambient fill"),
            ("Maintenance station", "inspector-enum", "Amber power cell"),
        ] {
            ui.inspect(entity);
            ui.tap(trigger);
            assert_eq!(ui.inspector.tree.layers().paint_order().count(), 1);
            ui.inspect(next);
            assert_eq!(ui.inspector.tree.layers().paint_order().count(), 0);
            ui.tap(trigger);
            assert_eq!(ui.inspector.tree.layers().paint_order().count(), 1);
        }
    })
    .unwrap();
}

#[test]
fn mounted_stale_scrub_reports_conflict_and_preserves_scene() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let entity = ui.inspect("Skylight");
        let node = ui.control("nara.DirectionalLight::intensity", "number");
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        let mut point = ui.point(node);
        ui.send(InputEvent::PointerDown { id, point, button });
        point[0] += 20.;
        ui.send(InputEvent::PointerMove {
            id,
            point,
            delta: [20., 0.],
        });
        assert!(
            ui.workspace()
                .apply(nara_editor_core::EditorCommand::Rename {
                    entity,
                    name: "Changed".into()
                })
        );
        let stamp = ui.workspace().session().stamp();
        ui.send(InputEvent::PointerUp { id, point, button });
        assert_eq!(ui.workspace().session().stamp(), stamp);
        let pane = &ui.inspector;
        let state = pane
            .controls
            .state(pane.controls.control(node).unwrap())
            .unwrap();
        assert!(
            matches!(state.issue(), Some(fret_base::WriteIssue::Conflict { .. })),
            "{:?}",
            state.issue()
        );
    })
    .unwrap();
}

#[test]
fn project_manager_scrim_leaves_the_titlebar_clear() {
    with_workbench_stack(|| {
        let ui = Workbench::build(None);
        let bounds = ui
            .overlay
            .tree
            .bounds(find_key(&ui.overlay, "project-manager").unwrap())
            .unwrap();
        assert_eq!(bounds.y, 36.);
        assert_eq!(bounds.height, 564.);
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
        assert_eq!(ui.app.inspector().draft_count(), 1);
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
        assert_eq!(ui.app.inspector().draft_count(), 0);
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn precompiled_workbench_mounts_header_and_console_controls() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let ui = Workbench::new(project.path());
        assert!(find_key(&ui.header, "menu-trigger").is_ok());
        assert!(find_key(&ui.console, "search").is_ok());
    })
    .unwrap();
}

impl Workbench {
    fn round_trip(&mut self, before: &nara_scene::authoring::SceneDocument) {
        let after = self.document().clone();
        assert!(
            before.entities != after.entities,
            "no scene edit: {:?}",
            get_str(&self.inspector.store, "nara.inspector.notice")
        );
        assert!(self.workspace().undo());
        assert_eq!(self.document().entities, before.entities);
        assert!(self.workspace().redo());
        assert_eq!(self.document().entities, after.entities);
        self.inspector_frame();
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
    fn choose_shape(&mut self, shape: &str) {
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
}
