use super::*;

#[test]
fn hierarchy_shortcuts_duplicate_undo_and_focus_rename_with_escape_cancel() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let entity = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        let before = ui.workspace().session().preview_scene().clone();
        let press_hierarchy = |ui: &mut Workbench, key, modifiers| {
            ui.app.hierarchy_panel.sync(
                &mut ui.hierarchy.store,
                ui.app.workspace.as_ref().unwrap(),
                true,
            );
            let input = SurfaceFrameInput::new(
                ui.hierarchy.root,
                ViewportMetrics::new([260., 500.]),
                1.,
                0.,
            );
            let stroke = KeyStroke::logical(key, modifiers);
            let response = dispatch_pane(
                &mut ui.app,
                &mut ui.hierarchy,
                &mut ui.text,
                HIERARCHY,
                input,
                InputEvent::KeyDown {
                    stroke: stroke.clone(),
                    repeat: false,
                },
            );
            dispatch_pane(
                &mut ui.app,
                &mut ui.hierarchy,
                &mut ui.text,
                HIERARCHY,
                input,
                InputEvent::KeyUp { stroke },
            );
            assert!(response.consumed);
        };
        let primary = ui.hierarchy.tree.shortcut_platform().primary_modifiers();
        press_hierarchy(&mut ui, KeyCode::Character("d".into()), primary);
        let duplicate = ui.workspace().session().selection().active().unwrap();
        assert_ne!(duplicate, entity);
        assert_eq!(
            ui.workspace().session().preview_scene().entities.len(),
            before.entities.len() + 1
        );
        ui.workspace().select([entity, duplicate]);
        assert!(!ui.app.execute_command(CMD_RENAME, &mut Vec::new()));
        assert!(!ui.app.rename_requested);
        press_hierarchy(&mut ui, KeyCode::Character("z".into()), primary);
        assert_eq!(ui.workspace().session().preview_scene(), &before);
        ui.workspace().select([entity]);
        press_hierarchy(
            &mut ui,
            KeyCode::Character("f".into()),
            Modifiers::default(),
        );
        press_hierarchy(&mut ui, KeyCode::Function(2), Modifiers::default());
        ui.inspector_frame();
        let name = find_key(&ui.inspector, "inspector-entity-name").unwrap();
        assert_eq!(ui.inspector.tree.focused(), Some(name));
        ui.replace_text("inspector-entity-name", "Pending Rename");
        ui.press(KeyCode::Escape, Modifiers::default());
        assert_eq!(ui.workspace().session().preview_scene(), &before);
        assert!(!ui.app.inspector_panel.has_drafts());
        ui.replace_text("inspector-entity-name", "Renamed Entity");
        ui.press(KeyCode::Enter, Modifiers::default());
        assert_eq!(
            ui.workspace()
                .session()
                .preview_scene()
                .entities
                .iter()
                .find(|row| row.id == entity)
                .unwrap()
                .name,
            "Renamed Entity"
        );
        assert!(ui.workspace().undo());
        assert_eq!(ui.workspace().session().preview_scene(), &before);
    })
    .unwrap();
}

#[test]
fn numpad_shortcuts_select_standard_views_and_toggle_projection() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        assert_eq!(ui.app.viewport.mode, crate::viewport::ViewportMode::ThreeD);
        for (key, direction) in [
            (KeyCode::Numpad1, nara_core::Vec3::Z),
            (KeyCode::Numpad3, nara_core::Vec3::X),
            (KeyCode::Numpad7, nara_core::Vec3::Y),
        ] {
            let response = ui.dispatch(InputEvent::KeyDown {
                stroke: KeyStroke::logical(key, Modifiers::default()),
                repeat: false,
            });
            assert!(response.consumed);
            let camera = ui.app.viewport.camera_3d;
            assert!(
                (camera.position() - camera.focus())
                    .normalize()
                    .abs_diff_eq(direction, 1.0e-5)
            );
        }
        let before = ui.app.viewport.camera_3d.projection();
        assert!(
            ui.dispatch(InputEvent::KeyDown {
                stroke: KeyStroke::logical(KeyCode::Numpad5, Modifiers::default()),
                repeat: false
            })
            .consumed
        );
        assert_ne!(ui.app.viewport.camera_3d.projection(), before);
    })
    .unwrap();
}
