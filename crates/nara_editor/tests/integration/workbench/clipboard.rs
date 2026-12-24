use super::*;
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
            leaf.typed::<Transform>().unwrap().unwrap(),
            Transform::from_xy(1.0, 1.0)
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
