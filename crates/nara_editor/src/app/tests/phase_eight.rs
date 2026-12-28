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

#[test]
#[ignore = "requires a native WGPU adapter and NARA_EDITOR_CAPTURE_DIR"]
fn offscreen_profiler_six_states() {
    use nara_editor_core::{ProfilerFrameSample, ProfilerSource};
    use nara_telemetry::*;
    with_workbench_stack(|| {
        let dir = PathBuf::from(std::env::var_os("NARA_EDITOR_CAPTURE_DIR").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let (config, instance) = create_shared_gpu().unwrap();
        let mut gpu = SharedGpuContext::from_shared(&config).unwrap().unwrap();
        let (project, ws) = fixture();
        drop(ws);
        let mut text = editor_text_cache(false);
        let (mut app, mut panes) = EditorApp::build(
            load_editor_module().unwrap(),
            &mut text,
            instance,
            config.errors.clone(),
            Some(project.path()),
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        // Initialize the shared viewport device used by workbench PNG readback.
        capture::compose(
            &mut app,
            &mut panes,
            &mut gpu,
            &mut text,
            CONSOLE,
            DEFAULT_WINDOW_SIZE,
        )
        .unwrap();
        app.console_panel.profiler_active = true;
        for case in [
            "live",
            "hitch",
            "gpu-unavail",
            "vram-partial",
            "budget-fail",
            "play-paused",
        ] {
            let history = &mut app.console_panel.profiler;
            history.set_paused(false);
            history.clear();
            let play = case == "play-paused";
            for i in 1..=120u64 {
                let hitch = case == "hitch" && i == 99;
                let cpu = if hitch {
                    39_000_000
                } else if case == "budget-fail" {
                    18_000_000 + i * 73 % 11 * 630_000
                } else {
                    6_000_000 + (i * 37 % 13) * 350_000 + (i / 12 % 3) * 1_200_000
                };
                let gpu_ns = match case {
                    "gpu-unavail" => Measurement::Unavailable(ReasonCode::UnsupportedAdapter),
                    "vram-partial" if i == 120 => Measurement::Pending,
                    "budget-fail" if i == 120 => Measurement::Overflowed(ReasonCode::SlotExhausted),
                    _ => Measurement::Measured(5_000_000 + (i % 7) * 250_000),
                };
                let mib = |n: u64| Measurement::Measured(n * 1048576);
                let mut vram = VramLedgerSnapshot {
                    allocator_active: mib(288),
                    allocator_reserved: mib(384),
                    nara_tracked_bytes: mib(152),
                    ..Default::default()
                };
                if case != "vram-partial" {
                    vram.budget_bytes = mib(1024);
                    vram.budget_source = BudgetSource::EngineConfigured;
                }
                let evidence = FrameSample {
                    key: FrameKey {
                        session_epoch: 1,
                        sequence: i,
                        source: if play {
                            FrameSource::Runtime(1)
                        } else {
                            FrameSource::EditorViewport(1)
                        },
                    },
                    cpu_work_ns: Measurement::Measured(cpu),
                    fixed_sim_ns: Measurement::Measured(if hitch { 31_000_000 } else { 1_000_000 }),
                    gpu_ns,
                    present_wait_ns: Measurement::Measured(1_280_000),
                    vram,
                    ..Default::default()
                };
                history.push(ProfilerFrameSample {
                    source: if play {
                        ProfilerSource::PlayProcess
                    } else {
                        ProfilerSource::EditorViewport
                    },
                    simulation_paused: play,
                    evidence,
                    cpu_work_ms: cpu as f32 / 1e6,
                    present_interval_ms: Some(16.667),
                    gpu_timestamps_supported: case != "gpu-unavail",
                    gpu_ms: gpu_ns.value().map(|n| *n as f32 / 1e6),
                    entities: 1248,
                    draw_calls: 96,
                    uploaded_bytes: 786432,
                    ..Default::default()
                });
            }
            history.set_paused(play);
            let size = [1040, 268];
            let ui = &mut panes.console;
            let input = SurfaceFrameInput::new(
                ui.root,
                ViewportMetrics::new(size.map(|n| n as f32)),
                1.,
                0.,
            );
            for _ in 0..3 {
                app.console_panel
                    .sync(&mut ui.store, app.workspace.as_ref().unwrap(), false, true);
                ui.step_with_app(CONSOLE, input, &mut text, &mut app)
                    .unwrap();
            }
            assert_eq!(rows(&ui.store, "nara.profiler.bars"), 120);
            app.write_composite(
                ui.draw_list(),
                &mut gpu,
                &text,
                &dir.join(format!("w114-profiler-{case}.png")),
                size,
            )
            .unwrap();
        }
    })
    .unwrap();
}

#[test]
fn editor_mcp_cli_canonical_budget_parity() {
    use nara_editor_core::play::{PerfObservation, PerfQuery};
    use nara_project::workflow::verify::BudgetReport;
    use nara_telemetry::*;
    let mut state = nara_editor_core::profiler::ProfilerState::default();
    for i in 0..100 {
        state.push(nara_editor_core::ProfilerFrameSample {
            cpu_work_ms: i as f32,
            gpu_timestamps_supported: true,
            gpu_ms: (i % 3 != 0).then_some(3.),
            ..Default::default()
        });
    }
    let capture = state.capture();
    for metric in [
        PerfMetric::CpuWork,
        PerfMetric::Gpu,
        PerfMetric::AllocatorReserved,
    ] {
        let spec = PerfBudgetSpec {
            limits: [Aggregation::P50, Aggregation::P95, Aggregation::P99]
                .map(|aggregation| MetricLimit {
                    metric,
                    aggregation,
                    maximum: 58_000_000,
                })
                .to_vec(),
            ..Default::default()
        };
        let cli = BudgetReport::evaluate_capture(&capture, &spec);
        let mcp = PerfObservation::from_capture(
            &capture,
            &PerfQuery {
                budget: Some(spec.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cli, state.budget(&spec));
        assert_eq!(cli, mcp.report);
        if metric == PerfMetric::CpuWork {
            assert_eq!(cli.checks[1].observed, Some(94_000_000));
            assert_eq!(cli.verdict, BudgetVerdict::Exceeded);
        } else {
            assert_eq!(cli.verdict, BudgetVerdict::InsufficientEvidence);
        }
    }
}
