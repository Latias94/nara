use super::*;
use crate::panels::get_bool;
use nara_editor_core::animation_timeline::{Easing, PropertyAnimationClip, PropertyPlaybackMode};
use std::fs;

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
        let app = &mut ui.app;
        let ws = app.workspace.as_mut().unwrap();
        app.inspector_panel.sync_timeline(&mut dock, ws, 0., true);
        assert_eq!(rows(&dock, "nara.timeline.lanes"), 1);
        assert_eq!(get_bool(&dock, "nara.timeline.ready"), Some(true));
        app.inspector_panel.timeline_command("play", &mut dock, ws);
        app.inspector_panel
            .sync_timeline(&mut dock, ws, 0.25, false);
        assert_eq!(
            get_str(&dock, "nara.timeline.clock"),
            Some("250 / 1000 ms · F15")
        );
        app.inspector_panel.timeline_command("0:0", &mut dock, ws);
        assert!(!app.inspector_panel.has_drafts());
        ui.tap("anim-mode");
        assert_eq!(get_str(&ui.inspector.store, "nara.anim.mode"), Some("Loop"));
        assert!(ui.app.inspector_panel.has_drafts());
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
        assert!(!ui.app.inspector_panel.has_drafts());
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

impl Workbench {
    fn console_frame(&mut self) {
        self.app.console_panel.sync(
            &mut self.console.store,
            self.app.workspace.as_ref().unwrap(),
            false,
            false,
        );
        let input = SurfaceFrameInput::new(
            self.console.root,
            ViewportMetrics::new([1000., 220.]),
            1.,
            0.,
        );
        self.console
            .step_with_app(CONSOLE, input, &mut self.text, &mut self.app)
            .unwrap();
    }

    fn console_tap(&mut self, key: &str) {
        click_pane(
            &mut self.app,
            &mut self.console,
            &mut self.text,
            CONSOLE,
            key,
            PointerButton::Primary,
        );
        self.console_frame();
    }

    fn timed_frame(&mut self) {
        let started = Instant::now();
        self.frame();
        self.app.record_viewport_frame(started);
        self.app.presented_viewport();
        self.console_frame();
    }
}

#[test]
fn console_profiler_records_workbench_frames_and_respects_pause_and_clear() {
    with_workbench_stack(|| {
        let (project, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(project.path());
        ui.timed_frame();
        let active =
            |ui: &Workbench| get_bool(&ui.console.store, "nara.console.profiler_active").unwrap();
        let bars = |ui: &Workbench| rows(&ui.console.store, "nara.profiler.bars");
        assert!(!active(&ui));
        ui.console_tap("console-tab-profiler");
        assert!(active(&ui));
        assert_eq!(bars(&ui), 1);
        ui.timed_frame();
        assert_eq!(bars(&ui), 2);
        let summary = ui.app.console_panel.profiler.summary();
        assert!(summary.avg_cpu_ms > 0.0);
        assert_eq!(
            get_str(&ui.console.store, "nara.profiler.source"),
            Some("Editor Viewport")
        );
        assert_eq!(
            get_str(&ui.console.store, "nara.profiler.gpu"),
            Some("GPU: N/A (unsupported)")
        );
        assert_eq!(
            summary.latest_entities,
            ui.workspace().session().preview_scene().entities.len()
        );
        for field in [
            "fps",
            "cpu_p50",
            "cpu_p95",
            "cpu_p99",
            "counts_label",
            "vram_label",
        ] {
            let label = get_str(&ui.console.store, &format!("nara.profiler.{field}")).unwrap();
            assert!(!label.is_empty() && label != "—");
        }
        ui.console_tap("profiler-pause");
        assert_eq!(
            get_bool(&ui.console.store, "nara.profiler.paused"),
            Some(true)
        );
        ui.timed_frame();
        assert_eq!(bars(&ui), 2);
        ui.command(CMD_PROFILER_PAUSE);
        ui.timed_frame();
        assert_eq!(bars(&ui), 3);
        ui.console_tap("profiler-clear");
        assert_eq!(bars(&ui), 0);
        ui.command(CMD_TAB_CONSOLE);
        ui.console_frame();
        assert!(!active(&ui));
        assert!(find_key(&ui.console, "search").is_ok());
    })
    .unwrap();
}
