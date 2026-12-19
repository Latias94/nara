use super::*;
use nara_editor_core::detect_autosave_recovery;
use std::fs;

impl Workbench {
    fn primary_key(&mut self, key: &str) {
        let stroke = KeyStroke::logical(
            KeyCode::Character(key.into()),
            self.scene.tree.shortcut_platform().primary_modifiers(),
        );
        let response = self.dispatch(InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        });
        assert!(response.consumed, "unhandled primary shortcut {key}");
        self.dispatch(InputEvent::KeyUp { stroke });
        self.frame();
    }

    fn assert_paste(&mut self, root: EntityUuid, child: EntityUuid) -> EntityUuid {
        let before = self.document().clone();
        self.primary_key("v");
        let pasted = self.workspace().session().selection().active().unwrap();
        assert_ne!(root, pasted);
        let after = self.document();
        assert_eq!(after.entities.len(), before.entities.len() + 2);
        let parent = after.entities.iter().find(|r| r.id == pasted).unwrap();
        assert!(parent.name.ends_with(" (Copy)"));
        assert_eq!(parent.parent, None);
        let leaf = after
            .entities
            .iter()
            .find(|r| r.parent == Some(pasted))
            .unwrap();
        assert_ne!(leaf.id, child);
        assert_eq!(leaf.name, "New Entity");
        assert_eq!(
            leaf.typed::<Transform2d>().unwrap().unwrap(),
            Transform2d::from_translation(Vec2::ONE)
        );
        self.round_trip(&before);
        pasted
    }
}

#[test]
fn shortcuts_copy_subtrees_between_tabs_without_intercepting_text() {
    with_workbench_stack(|| {
        let (project, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(project.path());
        let root = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        let child = ui.workspace().create(Vec2::ONE, None, Some(root)).unwrap();
        ui.workspace().select([child, root]);
        ui.frame();
        ui.primary_key("c");
        let first = ui.assert_paste(root, child);
        ui.workspace().select([child]);
        ui.inspector_frame();
        ui.tap("inspector-entity-name");
        let before = ui.document().clone();
        let primary = ui.inspector.tree.shortcut_platform().primary_modifiers();
        for key in ["a", "c", "v"] {
            ui.press(KeyCode::Character(key.into()), primary);
        }
        assert_eq!(ui.document(), &before);
        ui.press(KeyCode::Escape, Modifiers::default());
        let other = VfsPath::new("sector-2.scene.ron").unwrap();
        assert!(ui.workspace().open_asset(&other));
        ui.frame();
        let second = ui.assert_paste(root, child);
        assert_ne!(first, second);
    })
    .unwrap();
}

#[test]
fn autosave_deadline_recovery_commands_and_save_leave_the_source_under_user_control() {
    with_workbench_stack(|| {
        let (project, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(project.path());
        let path = ui
            .workspace()
            .session()
            .document()
            .path()
            .unwrap()
            .to_owned();
        let original = fs::read(&path).unwrap();
        let root = ui.workspace().project.directory().to_owned();
        let relative = path.strip_prefix(&root).unwrap();
        let recovery = || detect_autosave_recovery(&root, relative);
        let now = Instant::now();
        ui.workspace().tick_autosave(now);
        let added = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        ui.workspace().tick_autosave(now);
        ui.workspace().tick_autosave(now + Duration::from_secs(29));
        assert!(recovery().is_none());
        ui.workspace().tick_autosave(now + Duration::from_secs(30));
        ui.workspace().drain_background_jobs_for_test();
        assert!(recovery().is_some());
        assert_eq!(fs::read(&path).unwrap(), original);
        drop(ui);

        let mut ui = Workbench::new(project.path());
        assert!(ui.workspace().session().has_autosave_recovery());
        let status = get_str(&ui.status.store, "nara.status.text").unwrap();
        assert!(status.contains("Autosave"));
        let results = palette_items(
            &mut Default::default(),
            "autosave",
            ui.app.workspace.as_ref(),
            (&InspectorPanel::default()).into(),
            false,
            false,
        );
        assert_eq!(results.as_list().unwrap().len(), 2);
        ui.command(CMD_RECOVER);
        assert!(ui.workspace().session().is_dirty());
        assert!(ui.document().entities.iter().any(|row| row.id == added));
        assert_eq!(fs::read(&path).unwrap(), original);
        ui.save_shortcut();
        assert!(recovery().is_none());
        assert!(!ui.workspace().session().is_dirty());
        let saved = fs::read(&path).unwrap();
        assert_ne!(saved, original);
        ui.workspace().create(Vec2::ONE, None, None).unwrap();
        assert!(ui.workspace().session().write_autosave().unwrap());
        drop(ui);

        let mut ui = Workbench::new(project.path());
        ui.command(CMD_DISCARD_RECOVERY);
        assert!(!ui.workspace().session().has_autosave_recovery());
        assert!(recovery().is_none());
        assert_eq!(fs::read(&path).unwrap(), saved);
    })
    .unwrap();
}
