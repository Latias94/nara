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
#[ignore = "requires a native WGPU adapter"]
fn offscreen_profiler_six_states() {
    use nara_editor_core::ProfilerFrameSample;
    use nara_telemetry::*;
    with_workbench_stack(|| {
        let scratch = tempfile::tempdir().unwrap();
        let dir = std::env::var_os("NARA_EDITOR_CAPTURE_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| scratch.path().to_owned());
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
        app.presented_viewport();
        let submitted = app.viewport.stats().rendered_frames;
        if app.viewport.gpu_timestamps_supported() {
            let deadline = Instant::now() + std::time::Duration::from_secs(10);
            while app.viewport.has_pending_timings() {
                app.poll_background();
                assert!(Instant::now() < deadline, "static viewport did not drain");
                std::thread::yield_now();
            }
            assert_eq!(app.viewport.stats().rendered_frames, submitted);
            assert!(app.console_panel.profiler.summary().completed_gpu.is_some());
        }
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
            let mut capture = PerfCapture::default();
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
                if play {
                    capture.frames.push(FrameSample {
                        present_interval_ns: Measurement::Measured(16_667_000),
                        ..evidence
                    });
                    history.push(
                        nara_editor_core::play::PerfSummaryV2::sample(&capture, true, 0)
                            .unwrap()
                            .into(),
                    );
                    continue;
                }
                history.push(ProfilerFrameSample {
                    evidence,
                    cpu_work_ms: cpu as f32 / 1e6,
                    present_interval_ms: Some(16.667),
                    gpu_timestamps_supported: case != "gpu-unavail",
                    gpu_ms: gpu_ns.value().map(|n| *n as f32 / 1e6),
                    gpu_passes: if case == "vram-partial" && i == 119 {
                        vec![nara_editor_core::GpuPassTimingSample {
                            label: "Scene".into(),
                            gpu_ms: 5.0,
                        }]
                    } else {
                        Vec::new()
                    },
                    entities: 1248,
                    draw_calls: 96,
                    uploaded_bytes: 786432,
                    ..Default::default()
                });
            }
            history.set_paused(play);
            let size = [1040, 268];
            let path = dir.join(format!("w114-profiler-{case}.png"));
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
            app.write_composite(ui.draw_list(), &mut gpu, &text, &path, size)
                .unwrap();
            let bytes = std::fs::read(path).unwrap();
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            let decoded =
                nara_asset::image::decode_png_with_settings(&bytes, Default::default()).unwrap();
            assert_eq!([decoded.extent().width, decoded.extent().height], size);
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

#[test]
fn play_window_includes_slow_frame_between_telemetry_samples() {
    use nara_dev_protocol::dev_channel::{
        DevChannelClient, DevChannelHost, DevTelemetrySample, PerfPublisher,
    };
    use nara_telemetry::*;
    use std::time::Duration;
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        ui.app.console_panel.profiler_active = true;
        let mut capture = PerfCapture::default();
        let mut host = DevChannelHost::bind().unwrap();
        let mut bootstrap = Vec::new();
        host.write_bootstrap(&mut bootstrap).unwrap();
        let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
        let mut publisher = PerfPublisher::default();
        let start = Instant::now();
        for (i, at_ms) in [0, 100, 200].into_iter().enumerate() {
            let slow = at_ms == 100;
            let sequence = i as u64 + 1;
            capture.frames.push(FrameSample {
                key: FrameKey {
                    sequence,
                    source: FrameSource::Runtime(3),
                    ..Default::default()
                },
                cpu_work_ns: Measurement::Measured(if slow { 39_000_000 } else { 1_000_000 }),
                fixed_sim_ns: Measurement::Measured(0),
                gpu_ns: if slow {
                    Measurement::Measured(1)
                } else {
                    Measurement::Pending
                },
                ..Default::default()
            });
            let base = DevTelemetrySample {
                frame_index: sequence,
                fixed_tick: 0,
                paused: false,
                frame_dt_ms: 1.,
            };
            publisher
                .publish_at(
                    start + Duration::from_millis(at_ms),
                    client.sender(),
                    base,
                    false,
                    || {
                        assert!(!slow, "the slow frame must fall between publications");
                        Some(capture.clone())
                    },
                )
                .unwrap();
            if !slow {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Some(wire) = host.try_recv().unwrap() {
                        assert!(ui.workspace().play_perf.receive(8, &wire));
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
            }
        }
        assert!(ui.app.poll_background());
        ui.console_frame();
        assert_eq!(rows(&ui.console.store, "nara.profiler.bars"), 2);
        let label =
            |field: &str| get_str(&ui.console.store, &format!("nara.profiler.{field}")).unwrap();
        assert_eq!(label("cpu_p95"), "39.00 ms");
        assert_eq!(label("verdict"), "P95 over 16.67 ms");
        assert!(label("hitch").contains("CPU work"));
        assert!(label("gpu").contains("33.3%"));
        assert!(label("counts_label").contains("— entities · — draws · — KiB"));
    })
    .unwrap();
}

#[test]
fn one_frame_gpu_lag_keeps_pending_and_labels_completed_passes() {
    use nara_telemetry::*;
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        ui.app.console_panel.profiler_active = true;
        let history = &mut ui.app.console_panel.profiler;
        let ticket = |serial| SubmissionTicket { epoch: 7, serial };
        for serial in 1..=2 {
            history.push(nara_editor_core::ProfilerFrameSample {
                evidence: FrameSample {
                    gpu_ns: Measurement::Pending,
                    ..Default::default()
                },
                gpu_timestamps_supported: true,
                ticket: Some(ticket(serial)),
                ..Default::default()
            });
        }
        assert!(history.patch_gpu(
            0,
            ticket(1),
            Measurement::Measured(2_000_000),
            vec![nara_editor_core::GpuPassTimingSample {
                label: "Scene".into(),
                gpu_ms: 2.
            }]
        ));
        assert_eq!(
            history.latest().unwrap().evidence.gpu_ns,
            Measurement::Pending
        );
        ui.console_frame();
        assert!(
            get_str(&ui.console.store, "nara.profiler.gpu")
                .unwrap()
                .contains("pending · #1  2.00 ms")
        );
        assert_eq!(rows(&ui.console.store, "nara.profiler.passes"), 1);
    })
    .unwrap();
}
