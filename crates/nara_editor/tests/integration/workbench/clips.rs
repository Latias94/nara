use super::*;
use fret_data::DataStore;
use nara_editor::{app::Command, inspector::InspectorPanel, panels::get_bool};
use nara_editor_core::{
    AnimationTimelineSession as Timeline,
    animation_timeline::{Easing, PropertyAnimationClip, PropertyPlaybackMode},
};
use std::{fs, time::Duration};

fn rows(store: &DataStore, name: &str) -> usize {
    store
        .get(store.find_path(name).unwrap())
        .unwrap()
        .as_list()
        .unwrap()
        .len()
}

#[test]
fn animation_actions_round_trip_the_selected_asset() {
    with_workbench_stack(|| {
        let (project, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(project.path());
        let asset = VfsPath::new("phase-eight.anim.ron").unwrap();
        let path = ui
            .workspace()
            .project
            .asset_directory()
            .join(asset.as_str());
        fs::write(
            &path,
            r#"PropertyAnimationClip(
                duration_ns: 1000000000,
                tracks: [(component: "nara.RenderOrder2d", path: "sub_order",
                    keyframes: [(time_ns: 0, value: F32(1.5))])],
            )"#,
        )
        .unwrap();
        ui.workspace().selected_asset = Some(asset);
        ui.workspace().select([]);
        ui.inspector_frame();
        let flag = |ui: &Workbench, key| get_bool(&ui.inspector.store, key).unwrap();
        assert!(flag(&ui, "nara.anim.visible"));
        assert!(flag(&ui, "nara.anim.ready"));
        assert!(!flag(&ui, "nara.anim.dirty"));
        assert_eq!(rows(&ui.inspector.store, "nara.anim.tracks"), 1);
        let mut dock = DataStore::new();
        InspectorPanel::seed_timeline(&mut dock);
        let (inspector, ws) = ui.app.inspector_context().unwrap();
        inspector.sync_timeline(&mut dock, ws, 0., true);
        assert_eq!(rows(&dock, "nara.timeline.lanes"), 1);
        assert_eq!(get_bool(&dock, "nara.timeline.ready"), Some(true));
        inspector.timeline_command("play", &mut dock, ws);
        inspector.sync_timeline(&mut dock, ws, 0.25, false);
        assert_eq!(
            get_str(&dock, "nara.timeline.clock"),
            Some("250 / 1000 ms · F15")
        );
        inspector.timeline_command("0:0", &mut dock, ws);
        assert!(!inspector.has_drafts());
        ui.tap("anim-mode");
        assert_eq!(get_str(&ui.inspector.store, "nara.anim.mode"), Some("Loop"));
        assert!(ui.app.inspector().has_drafts());
        ui.tap("anim-key");
        assert_eq!(rows(&ui.inspector.store, "nara.anim.keys"), 2);
        ui.tap("anim-tangent");
        ui.tap("anim-marker");
        assert_eq!(rows(&ui.inspector.store, "nara.anim.markers"), 1);
        ui.tap("anim-undo");
        assert_eq!(rows(&ui.inspector.store, "nara.anim.markers"), 0);
        assert!(flag(&ui, "nara.anim.can_redo"));
        ui.tap("anim-redo");
        ui.tap("anim-save");
        assert!(!flag(&ui, "nara.anim.dirty"));
        assert!(!ui.app.inspector().has_drafts());
        let saved = PropertyAnimationClip::from_ron(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.mode(), PropertyPlaybackMode::Loop);
        let keys = saved.tracks()[0].keyframes();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[1].easing, Easing::QuadInOut);
        assert_eq!(keys[1].time, Duration::from_millis(100));
        assert_eq!(saved.markers()[0].time, keys[1].time);
        ui.tap("anim-mode");
        ui.tap("anim-revert");
        assert_eq!(get_str(&ui.inspector.store, "nara.anim.mode"), Some("Loop"));
        assert!(!flag(&ui, "nara.anim.can_undo"));
    })
    .unwrap();
}
#[test]
fn review_gate_inspector_primary_z() {
    with_workbench_stack(|| {
        let (tmp, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(tmp.path());
        let id = setup_edits(&mut ui);
        ui.press(
            KeyCode::Character("z".into()),
            ui.inspector.tree.shortcut_platform().primary_modifiers(),
        );
        let retained = ui.document().entities.iter().any(|row| row.id == id);
        let pending = ui.app.inspector().animation_pending();
        assert!(retained && !pending);
        let primary = ui.inspector.tree.shortcut_platform().primary_modifiers();
        ui.press(KeyCode::Character("z".into()), primary);
        assert!(ui.document().entities.iter().any(|row| row.id == id));
        ui.press(KeyCode::Character("y".into()), primary);
        assert!(ui.app.inspector().animation_pending());
        ui.command(Command::Undo.id());
        ui.press(
            KeyCode::Character("z".into()),
            Modifiers {
                shift: true,
                ..primary
            },
        );
        assert!(ui.app.inspector().animation_pending());
    })
    .unwrap();
}

#[test]
fn review_gate_save_all_includes_clip() {
    with_workbench_stack(|| {
        let (tmp, initial) = fixture();
        drop(initial);
        let path = tmp.path().join("assets/courier.flipbook.ron");
        let bytes = fs::read(&path).unwrap();
        let mut ui = Workbench::new(tmp.path());
        let id = setup_edits(&mut ui);
        let scene_path = ui
            .workspace()
            .session()
            .document()
            .path()
            .unwrap()
            .to_owned();
        let primary = ui.inspector.tree.shortcut_platform().primary_modifiers();
        ui.press(
            KeyCode::Character("s".into()),
            Modifiers {
                shift: true,
                ..primary
            },
        );
        let changed = fs::read(&path).unwrap() != bytes;
        let pending = ui.app.inspector().animation_pending();
        let dirty = ui.workspace().session().is_dirty();
        assert!(!dirty && !pending && changed);
        assert!(
            EditorDocument::open(scene_path)
                .unwrap()
                .scene()
                .entities
                .iter()
                .any(|row| row.id == id)
        );
    })
    .unwrap();
}

#[test]
fn animation_inspector_history_and_save_all_follow_selection() {
    with_workbench_stack(|| {
        let (tmp, initial) = fixture();
        drop(initial);
        let path = tmp.path().join("assets/cell-breathe.anim.ron");
        let initial = Timeline::open(&path).unwrap().mode();
        let mut ui = Workbench::new(tmp.path());
        ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        ui.workspace().select([]);
        ui.workspace().selected_asset = Some(VfsPath::new("cell-breathe.anim.ron").unwrap());
        ui.inspector_frame();
        ui.tap("anim-mode");
        ui.command(Command::Undo.id());
        assert!(!ui.app.inspector().animation_pending());
        assert!(!ui.app.execute_command(Command::Undo.id(), &mut Vec::new()));
        assert!(ui.workspace().session().is_dirty());
        ui.command(Command::Redo.id());
        ui.command(Command::SaveAll.id());
        assert!(!ui.app.inspector().animation_pending());
        assert!(!ui.workspace().session().is_dirty());
        assert_ne!(Timeline::open(path).unwrap().mode(), initial);
    })
    .unwrap();
}

#[test]
fn save_active_clip_leaves_scene_dirty() {
    with_workbench_stack(|| {
        let (tmp, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(tmp.path());
        setup_edits(&mut ui);
        ui.save_shortcut();
        assert!(!ui.app.inspector().animation_pending());
        assert!(ui.workspace().session().is_dirty());
    })
    .unwrap();
}

fn stage(ws: &mut Workspace) {
    let instance = ws
        .session()
        .document()
        .scene()
        .entities
        .iter()
        .find(|e| e.prefab.is_some())
        .unwrap()
        .id;
    ws.select([instance]);
    assert!(ws.open_prefab_stage_for_selection());
    assert_eq!(ws.prefab_stage_breadcrumbs().len(), 2);
}

#[test]
fn review_gate_stage_after_direct_switch() {
    let (_tmp, mut ws) = fixture();
    let root = ws.active_tab().id;
    stage(&mut ws);
    assert!(ws.switch_tab(root));
    let crumbs = ws.prefab_stage_breadcrumbs();
    assert!(crumbs.is_empty() || crumbs.last().unwrap().document == root);
}

#[test]
fn review_gate_dirty_prefab_autosave() {
    let (tmp, mut ws) = fixture();
    stage(&mut ws);
    let entity = ws.session().document().scene().entities[0].id;
    assert!(ws.apply(EditorCommand::Rename {
        entity,
        name: "Review variant".into()
    }));
    let s = ws.session();
    assert!(s.is_dirty() && s.can_autosave());
    assert!(s.write_autosave().unwrap());
    let expected = s.document().scene().clone();
    drop(ws);
    let mut reopened = Workspace::open(tmp.path(), ProjectTrust::Untrusted, None).unwrap();
    stage(&mut reopened);
    assert!(reopened.session().has_autosave_recovery());
    reopened.recover_autosave();
    assert_eq!(reopened.session().document().scene(), &expected);
    assert!(reopened.session().is_dirty());
}
