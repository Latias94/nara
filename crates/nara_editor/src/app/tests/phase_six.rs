use super::*;
use nara_editor_core::detect_autosave_recovery;
use std::fs;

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
        let results = palette_groups(
            &mut Default::default(),
            "autosave",
            ui.app.workspace.as_ref(),
            (&InspectorPanel::default()).into(),
            false,
            false,
        );
        let groups = results.as_list().unwrap();
        assert_eq!(groups.len(), 1);
        let file = groups[0].as_object().unwrap();
        assert_eq!(file["heading"].as_str(), Some("File"));
        assert_eq!(file["items"].as_list().unwrap().len(), 2);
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
