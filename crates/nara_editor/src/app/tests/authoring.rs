use super::*;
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
