use std::{cell::RefCell, fs, rc::Rc};

use fret_core::{MenuSurfaceId, ProjectedMenu, ProjectedMenuItem};
use fret_host::services::{
    FileDialogOutcome, MenuActivation, MenuProviderEvent, NativeMenuProvider, NativeMenuRevision,
    QueuedFileDialogProvider,
};
use nara_core::Vec2;

use super::*;

#[derive(Debug, Default)]
struct MockMenuProvider {
    synced_bars: Rc<RefCell<Vec<(NativeMenuRevision, ProjectedMenu)>>>,
    pending: Rc<RefCell<Vec<MenuProviderEvent>>>,
}

impl NativeMenuProvider for MockMenuProvider {
    fn sync_menu_bar(&mut self, revision: NativeMenuRevision, menu: &ProjectedMenu) {
        self.synced_bars.borrow_mut().push((revision, menu.clone()));
    }

    fn clear_menu_bar(&mut self) {}

    fn show_context_menu(
        &mut self,
        _revision: NativeMenuRevision,
        _anchor: [f32; 2],
        _menu: &ProjectedMenu,
    ) -> bool {
        false
    }

    fn dismiss_context_menu(&mut self, _surface: MenuSurfaceId) {}

    fn drain_activations(&mut self) -> Vec<MenuActivation> {
        self.drain_events()
            .into_iter()
            .filter_map(|event| match event {
                MenuProviderEvent::Activated(activation) => Some(activation),
                MenuProviderEvent::Dismissed { .. } => None,
            })
            .collect()
    }

    fn drain_events(&mut self) -> Vec<MenuProviderEvent> {
        std::mem::take(&mut *self.pending.borrow_mut())
    }
}

#[test]
fn phase3_presets_2d_and_3d_undo_cleanly_and_mark_dirty() {
    with_workbench_stack(|| {
        let (project_2d, _ws) = fixture();
        let mut ui = Workbench::new(project_2d.path());
        set_value(
            &mut ui.hierarchy.store,
            "nara.hierarchy.presets",
            preset_items(false),
        );
        let presets_path = ui.hierarchy.store.path("nara.hierarchy.presets");
        assert_eq!(
            ui.hierarchy
                .store
                .get(presets_path)
                .and_then(|v| v.as_list())
                .map(<[fret_core::UiValue]>::len),
            Some(4)
        );
        let initial_len = ui.workspace().session().preview_scene().entities.len();
        assert!(!ui.workspace().has_dirty_documents());

        for cmd in [CMD_SPRITE, CMD_POINTLIGHT2D, CMD_CAMERA2D] {
            ui.command(cmd);
            assert_eq!(
                ui.workspace().session().preview_scene().entities.len(),
                initial_len + 1
            );
            assert!(ui.workspace().has_dirty_documents());
            assert!(ui.workspace().undo());
            assert_eq!(
                ui.workspace().session().preview_scene().entities.len(),
                initial_len
            );
        }

        // Frame selected on a non-sprite 2D preset (Camera 2D) centers cleanly.
        ui.command(CMD_CAMERA2D);
        ui.command(CMD_FRAME);
        ui.command(CMD_RESET);

        let project_3d = copy_vault_project();
        let mut ui3d = Workbench::new(project_3d.path());
        set_value(
            &mut ui3d.hierarchy.store,
            "nara.hierarchy.presets",
            preset_items(true),
        );
        let presets_3d_path = ui3d.hierarchy.store.path("nara.hierarchy.presets");
        assert_eq!(
            ui3d.hierarchy
                .store
                .get(presets_3d_path)
                .and_then(|v| v.as_list())
                .map(<[fret_core::UiValue]>::len),
            Some(6)
        );
        assert_eq!(
            ui3d.app.viewport.mode,
            crate::viewport::ViewportMode::ThreeD
        );
        let initial_3d = ui3d.workspace().session().preview_scene().entities.len();
        for cmd in [
            CMD_CUBE,
            CMD_SPHERE,
            CMD_DIRECTIONALLIGHT,
            CMD_POINTLIGHT,
            CMD_CAMERA3D,
        ] {
            ui3d.command(cmd);
            assert_eq!(
                ui3d.workspace().session().preview_scene().entities.len(),
                initial_3d + 1
            );
            assert!(ui3d.workspace().has_dirty_documents());
            ui3d.app.sync_chrome(STATUS_BAR, &mut ui3d.status.store);
            let status_text = get_str(&ui3d.status.store, "nara.status.text").unwrap_or_default();
            assert!(
                status_text.contains(" * · "),
                "dirty status text should contain ' * · ': {status_text:?}"
            );
            assert!(ui3d.workspace().undo());
            assert_eq!(
                ui3d.workspace().session().preview_scene().entities.len(),
                initial_3d
            );
        }
    })
    .unwrap();
}

#[test]
fn phase3_queued_file_dialog_saves_scene_as_and_rejects_escape() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let provider = QueuedFileDialogProvider::default();
        ui.app.services.file_dialog().set_provider(provider.clone());

        // Save Scene As into project assets/.
        ui.command(CMD_SAVE_AS);
        let opened = provider.opened();
        assert_eq!(opened.len(), 1);
        let target = project.path().join("assets").join("saved-copy.scene.ron");
        provider.complete(
            opened[0].0,
            FileDialogOutcome::Selected(vec![target.clone()]),
        );
        assert!(ui.app.poll_dialog());
        assert!(target.is_file(), "Save Scene As should write {target:?}");

        // Reject Save Scene As outside project assets/.
        ui.command(CMD_SAVE_AS);
        let opened_escape = provider.opened();
        assert_eq!(opened_escape.len(), 2);
        let outside = project.path().join("outside.scene.ron");
        provider.complete(
            opened_escape[1].0,
            FileDialogOutcome::Selected(vec![outside.clone()]),
        );
        assert!(ui.app.poll_dialog());
        assert!(
            !outside.exists(),
            "must reject Save Scene As outside assets/"
        );
    })
    .unwrap();
}

#[test]
fn phase3_native_menu_bridge_syncs_and_dispatches_commands() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let synced = Rc::new(RefCell::new(Vec::new()));
        let pending = Rc::new(RefCell::new(Vec::new()));
        ui.app.services.menu().set_provider(MockMenuProvider {
            synced_bars: Rc::clone(&synced),
            pending: Rc::clone(&pending),
        });

        ui.app.poll_platform(&mut ui.scene);
        let bars = synced.borrow();
        let (revision, latest) = bars.last().expect("menu bar synced");
        let revision = *revision;
        let bar_id = latest.id().to_owned();
        let create_action = latest
            .items()
            .iter()
            .find_map(|item| match item {
                ProjectedMenuItem::Submenu { menu, .. } if menu.id() == "Edit" => {
                    menu.items().iter().find_map(|child| match child {
                        ProjectedMenuItem::Command(node)
                            if node.command().label() == "Empty Entity" =>
                        {
                            Some(node.command().action())
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("Empty Entity command projected into Edit menu");
        drop(bars);

        let before = ui.workspace().session().preview_scene().entities.len();
        pending
            .borrow_mut()
            .push(MenuProviderEvent::Activated(MenuActivation::new(
                bar_id,
                create_action,
                revision,
            )));
        assert!(ui.app.poll_platform(&mut ui.scene));
        assert_eq!(
            ui.workspace().session().preview_scene().entities.len(),
            before + 1
        );
    })
    .unwrap();
}

#[test]
fn phase3_external_file_drop_imports_supported_and_rejects_unsafe_or_conflicting() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let drop_src = tempfile::tempdir().unwrap();

        let good_shader = drop_src.path().join("dropped.2d.wesl");
        fs::write(&good_shader, "// test shader\n").unwrap();
        let bad_ext = drop_src.path().join("payload.exe");
        fs::write(&bad_ext, b"MZ").unwrap();
        let hidden = drop_src.path().join(".secret.png");
        fs::write(&hidden, b"png").unwrap();

        let imported = ui
            .workspace()
            .import_external_files("", &[good_shader.clone(), bad_ext, hidden]);
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].as_str(), "dropped.2d.wesl");
        assert!(project.path().join("assets/dropped.2d.wesl").is_file());
        assert!(!project.path().join("assets/payload.exe").exists());
        assert!(!project.path().join("assets/.secret.png").exists());

        // Dropping the same filename again must reject conflict without overwriting.
        fs::write(&good_shader, "// overwritten\n").unwrap();
        let second = ui.workspace().import_external_files("", &[good_shader]);
        assert!(second.is_empty());
        assert_eq!(
            fs::read_to_string(project.path().join("assets/dropped.2d.wesl")).unwrap(),
            "// test shader\n"
        );

        // Verify subfolder drop works cleanly.
        ui.workspace().create_asset_folder("props").unwrap();
        let sub_shader = drop_src.path().join("prop.3d.wesl");
        fs::write(&sub_shader, "// prop\n").unwrap();
        let in_sub = ui.workspace().import_external_files("props", &[sub_shader]);
        assert_eq!(in_sub.len(), 1);
        assert_eq!(in_sub[0].as_str(), "props/prop.3d.wesl");
        assert!(project.path().join("assets/props/prop.3d.wesl").is_file());
    })
    .unwrap();
}

#[test]
fn phase3_reset_camera_returns_to_default_framing() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        ui.app.viewport.camera_2d = nara_editor_viewport::viewport::ViewportCamera2D::new(
            ui.app.viewport.camera_2d.panel_size(),
            nara_editor_viewport::viewport::WorldPoint(Vec2::new(500.0, -300.0)),
            4.0,
        )
        .unwrap();
        ui.command(CMD_RESET);
        assert!(ui.app.viewport.camera_2d.zoom() < 4.0);
    })
    .unwrap();
}
