use super::*;
use crate::panels::get_bool;

fn rows(store: &DataStore, name: &str) -> usize {
    store
        .get(store.find_path(name).unwrap())
        .unwrap()
        .as_list()
        .unwrap()
        .len()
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
