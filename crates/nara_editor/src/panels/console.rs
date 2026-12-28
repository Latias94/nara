use fret_core::UiValue;
use fret_data::DataStore;
use nara_core::DiagnosticSeverity;
use nara_editor_core::{ProfilerHistory, ProfilerSeverity};

use super::{get_bool, get_str, list, obj, set_bool, set_str, set_value};
use crate::workspace::Workspace;

const MAX_CONSOLE_ROWS: usize = 250;

// Diagnostic messages can include quoted paths with spaces. Keep the diagnostic
// prefix in the workbench and leave the original details in the diagnostic model.
pub(crate) fn display_message(message: &str) -> std::borrow::Cow<'_, str> {
    for (index, ch) in message.char_indices() {
        let tail = &message[index..];
        let drive = ch.is_ascii_alphabetic()
            && (tail[1..].starts_with(":/") || tail[1..].starts_with(":\\"));
        let boundary = message[..index]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "'\"(=[`:".contains(c));
        if boundary
            && (drive
                || tail.starts_with("\\\\")
                || tail.starts_with('/')
                    && tail
                        .as_bytes()
                        .get(1)
                        .is_some_and(|b| !b.is_ascii_whitespace()))
        {
            return format!("{}[local path]", &message[..index]).into();
        }
    }
    message.into()
}

#[derive(Default)]
pub struct ConsolePanel {
    pub(crate) pending: Option<nara_editor_core::ProfilerFrameSample>,
    pub(crate) presented: Option<std::time::Instant>,
    pub(crate) profiler: ProfilerHistory,
    pub(crate) profiler_active: bool,
    pub(crate) selected: Option<u64>,
    last_selected: Option<u64>,
    last_revision: u64,
    last_search: String,
    last_filters: [bool; 5],
    last_floating: bool,
}

impl ConsolePanel {
    pub(crate) fn profiler_active(&self) -> bool {
        self.profiler_active
    }

    pub fn seed(store: &mut DataStore) {
        set_bool(store, "nara.console.details", false);
        for key in ["index", "severity", "source", "message"] {
            set_str(store, &format!("nara.console.{key}"), "");
        }
        set_bool(store, "nara.console.profiler_active", false);
        set_bool(store, "nara.profiler.paused", false);
        set_str(store, "nara.profiler.fps", "N/A");
        set_str(store, "nara.profiler.source", "Editor Viewport");
        set_str(store, "nara.profiler.present", "N/A");
        set_str(store, "nara.profiler.gpu", "GPU: N/A (unsupported)");
        set_value(store, "nara.profiler.passes", list([]));
        set_str(store, "nara.profiler.cpu_p50", "—");
        set_str(store, "nara.profiler.cpu_p95", "—");
        set_str(store, "nara.profiler.cpu_p99", "—");
        set_str(store, "nara.profiler.vram_label", "");
        set_str(store, "nara.profiler.verdict", "");
        set_str(store, "nara.profiler.hitch", "");
        set_bool(store, "nara.profiler.failed", false);
        set_bool(store, "nara.profiler.gpu_error", false);
        set_str(store, "nara.profiler.counts_label", "");
        set_value(store, "nara.profiler.bars", list([]));
        set_str(store, "nara.console.count", "0 entries");
        set_value(store, "nara.console.rows", list([]));
        set_value(
            store,
            "nara.console.severity_counts",
            severity_counts(0, 0, 0, 0),
        );
        set_str(store, "nara.console.search", "");
        set_bool(store, "nara.console.info", true);
        set_bool(store, "nara.console.warning", true);
        set_bool(store, "nara.console.error", true);
        set_bool(store, "nara.console.success", true);
        set_bool(store, "nara.console.collapse", false);
    }

    fn sync_profiler(&self, store: &mut DataStore) {
        let summary = self.profiler.summary();
        let ms = |value: f32| {
            if summary.sample_count == 0 {
                "N/A".to_owned()
            } else {
                format!("{value:.2} ms")
            }
        };
        set_str(
            store,
            "nara.profiler.fps",
            summary
                .measured_fps
                .map_or_else(|| "N/A".to_owned(), |fps| format!("{fps:.0}")),
        );
        set_str(store, "nara.profiler.source", summary.source.label());
        set_str(
            store,
            "nara.profiler.present",
            summary
                .avg_present_ms
                .zip(summary.p95_present_ms)
                .map_or_else(
                    || "N/A".to_owned(),
                    |(avg, p95)| format!("{avg:.2} ms · p95 {p95:.2} ms"),
                ),
        );
        use nara_telemetry::{BudgetVerdict, Measurement, PerfBudgetSpec};
        let last = self.profiler.latest();
        let frame = last.map(|s| s.evidence).unwrap_or_default();
        let runtime = last.and_then(|s| s.runtime_window);
        let (verdict, coverage, hitch, detail) = if let Some(w) = runtime {
            (w.verdict, w.coverage, w.hitch, None)
        } else {
            let report = self.profiler.budget(&PerfBudgetSpec::realtime());
            let detail = report.hitches.last().copied();
            (
                report.verdict,
                report.gpu_coverage_bps,
                detail.map(|h| h.primary),
                detail,
            )
        };
        let failed = verdict == BudgetVerdict::Exceeded;
        set_bool(store, "nara.profiler.failed", failed);
        set_str(
            store,
            "nara.profiler.verdict",
            match verdict {
                BudgetVerdict::Passed => "P95 within 16.67 ms",
                BudgetVerdict::Exceeded => "P95 over 16.67 ms",
                _ => "Insufficient evidence",
            },
        );
        let paused = last.is_some_and(|s| s.simulation_paused);
        let hitch = if let Some(class) = hitch {
            let label = match class {
                nara_telemetry::HitchClass::FixedSimulation => "Fixed simulation",
                nara_telemetry::HitchClass::CpuWork => "CPU work",
                nara_telemetry::HitchClass::GpuBound => "GPU",
                nara_telemetry::HitchClass::PresentWait => "Present wait",
                nara_telemetry::HitchClass::Mixed => "Mixed",
                nara_telemetry::HitchClass::Unknown => "Unknown",
            };
            if let Some(h) = detail {
                format!(
                    "Hitch #{}  ·  {label}  +{:.2} ms",
                    h.frame_key.sequence,
                    h.excess_ns as f64 / 1e6
                )
            } else if paused {
                format!("Paused · Hitch · {label}")
            } else {
                format!("Hitch · {label}")
            }
        } else if paused {
            "Simulation paused".into()
        } else {
            format!("Frame #{}", frame.key.sequence)
        };
        set_str(store, "nara.profiler.hitch", hitch);
        set_bool(
            store,
            "nara.profiler.gpu_error",
            matches!(
                frame.gpu_ns,
                Measurement::Expired(_) | Measurement::Overflowed(_)
            ),
        );
        let mut gpu = match frame.gpu_ns {
            Measurement::Measured(ns) => format!("GPU  {:.2} ms", ns as f64 / 1e6),
            Measurement::Pending => "GPU pending".into(),
            Measurement::Overflowed(_) => "GPU overflowed".into(),
            Measurement::Expired(_) => "GPU expired".into(),
            Measurement::Disabled => "GPU disabled".into(),
            Measurement::Unavailable(nara_telemetry::ReasonCode::UnsupportedAdapter) => {
                "GPU: N/A (unsupported)".into()
            }
            Measurement::Unavailable(nara_telemetry::ReasonCode::MissingProvider)
                if !summary.gpu_timestamps_supported =>
            {
                "GPU: N/A (unsupported)".into()
            }
            Measurement::Unavailable(nara_telemetry::ReasonCode::MapFailed) => {
                "GPU unavailable (readback failed)".into()
            }
            _ => "GPU unavailable".into(),
        };
        if let Some((key, ns)) = summary.completed_gpu
            && key != frame.key
        {
            gpu.push_str(&format!(" · #{}  {:.2} ms", key.sequence, ns as f64 / 1e6));
        }
        if runtime.is_some() || summary.gpu_timestamps_supported {
            gpu.push_str(&format!(" · Coverage  {:.1}%", coverage as f64 / 100.));
        }
        set_str(store, "nara.profiler.gpu", gpu);
        super::sync_indexed_rows(
            store,
            "nara.profiler.passes",
            summary.gpu_passes.len(),
            |index| {
                let pass = &summary.gpu_passes[index];
                [
                    (
                        "label",
                        summary
                            .completed_gpu
                            .map_or_else(
                                || pass.label.clone(),
                                |(key, _)| format!("#{}  {}", key.sequence, pass.label),
                            )
                            .into(),
                    ),
                    ("time", ms(pass.gpu_ms).into()),
                ]
            },
        );
        if let Some(w) = runtime {
            set_str(store, "nara.profiler.cpu_p50", "—");
            set_str(
                store,
                "nara.profiler.cpu_p95",
                w.p95.map_or_else(|| "—".to_owned(), |n| ms(n as f32 / 1e6)),
            );
            set_str(store, "nara.profiler.cpu_p99", "—");
        } else {
            set_str(store, "nara.profiler.cpu_p50", ms(summary.p50_cpu_ms));
            set_str(store, "nara.profiler.cpu_p95", ms(summary.p95_cpu_ms));
            set_str(store, "nara.profiler.cpu_p99", ms(summary.p99_cpu_ms));
        }
        let mb = |v: Measurement<u64>| {
            v.value()
                .map_or_else(|| "—".into(), |x| format!("{:.0}", *x as f64 / 1048576.))
        };
        let v = frame.vram;
        let source = match v.budget_source {
            nara_telemetry::BudgetSource::DeviceReported => "Device budget",
            nara_telemetry::BudgetSource::EngineConfigured => "Engine budget",
            _ => "Budget",
        };
        let wait = frame
            .present_wait_ns
            .value()
            .map_or_else(|| "—".into(), |n| format!("{:.2} ms", *n as f64 / 1e6));
        set_str(
            store,
            "nara.profiler.vram_label",
            format!(
                "VRAM (MiB)   Active {}    Reserved {}    Tracked {} ({:?})    {source} {}    ·    Present wait {wait}",
                mb(v.allocator_active),
                mb(v.allocator_reserved),
                mb(v.nara_tracked_bytes),
                v.coverage,
                mb(v.budget_bytes)
            ),
        );
        let counts = if let Some(w) = runtime {
            format!(
                "{} samples · — entities · — draws · — KiB uploaded · {} dropped",
                summary.sample_count, w.dropped
            )
        } else {
            format!(
                "{} frames · {} entities · {} draws · {} KiB uploaded · {} GPU recoveries",
                summary.sample_count,
                summary.latest_entities,
                summary.latest_draw_calls,
                summary.latest_uploaded_bytes / 1024,
                summary.gpu_recoveries
            )
        };
        set_str(store, "nara.profiler.counts_label", counts);
        let bars = self.profiler.bars(120, 1000.0 / 60.0);
        super::sync_indexed_rows(store, "nara.profiler.bars", bars.len(), |index| {
            let bar = &bars[index];
            [
                ("height_px", UiValue::F64(f64::from(bar.height_px))),
                (
                    "warning",
                    UiValue::Bool(bar.severity == ProfilerSeverity::Warn),
                ),
                (
                    "over",
                    UiValue::Bool(bar.severity == ProfilerSeverity::Over),
                ),
            ]
        });
    }

    pub fn sync(
        &mut self,
        store: &mut DataStore,
        workspace: &Workspace,
        floating: bool,
        force: bool,
    ) {
        set_bool(store, "nara.console.profiler_active", self.profiler_active);
        set_bool(store, "nara.profiler.paused", self.profiler.is_paused());
        if self.profiler_active || force {
            self.sync_profiler(store);
        }
        let revision = workspace.console.revision();
        let entries = workspace.console.entries();
        let search = get_str(store, "nara.console.search")
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let show_info = get_bool(store, "nara.console.info").unwrap_or(true);
        let show_warn = get_bool(store, "nara.console.warning").unwrap_or(true);
        let show_err = get_bool(store, "nara.console.error").unwrap_or(true);
        let collapse = get_bool(store, "nara.console.collapse").unwrap_or(false);
        let show_success = get_bool(store, "nara.console.success").unwrap_or(true);
        let filters = [show_info, show_warn, show_err, show_success, collapse];
        if !force
            && self.selected == self.last_selected
            && self.last_revision == revision
            && self.last_search == search
            && self.last_filters == filters
            && self.last_floating == floating
        {
            return;
        }
        self.last_revision = revision;
        self.last_search = search.clone();
        self.last_filters = filters;
        self.last_floating = floating;

        let mut success = 0i64;
        let mut info = 0i64;
        let mut warn = 0i64;
        let mut err = 0i64;
        let mut filtered: Vec<(u64, u64, &str, String, i64)> = Vec::new();

        for (offset, entry) in entries.iter().enumerate() {
            let detail = entry
                .location
                .as_ref()
                .map(|loc| {
                    let path = loc
                        .path
                        .strip_prefix(workspace.project.directory())
                        .unwrap_or(&loc.path);
                    let label = if path.is_absolute() {
                        path.file_name().unwrap_or_default().to_string_lossy()
                    } else {
                        path.to_string_lossy()
                    };
                    match loc.line_column {
                        Some((line, column)) => format!("{label}:{line}:{column}"),
                        None => label.into_owned(),
                    }
                })
                .unwrap_or_default();
            if !search.is_empty()
                && !entry.message.to_lowercase().contains(&search)
                && !detail.to_lowercase().contains(&search)
            {
                continue;
            }
            // LogSeverity enum ordinals in @fret_ui/studio/components/log_console.fret:
            // Info = 0, Warning = 1, Error = 2, Success = 3.
            let (level, enabled) = match entry.severity {
                DiagnosticSeverity::Info if entry.code.as_deref() == Some("editor.success") => {
                    success += 1;
                    (3u64, show_success)
                }
                DiagnosticSeverity::Info => {
                    info += 1;
                    (0u64, show_info)
                }
                DiagnosticSeverity::Warning => {
                    warn += 1;
                    (1u64, show_warn)
                }
                DiagnosticSeverity::Error => {
                    err += 1;
                    (2u64, show_err)
                }
            };
            if !enabled {
                continue;
            }
            if collapse
                && let Some(prev) = filtered.last_mut()
                && prev.1 == level
                && prev.2 == entry.message.as_str()
                && prev.3 == detail
            {
                prev.4 += 1;
                continue;
            }
            filtered.push((
                (offset + 1) as u64,
                level,
                entry.message.as_str(),
                detail,
                1,
            ));
        }

        let start = filtered.len().saturating_sub(MAX_CONSOLE_ROWS);
        let base = revision.saturating_sub(entries.len() as u64);
        let selection = filtered[start..]
            .iter()
            .find(|row| self.selected == Some(base + row.0));
        set_bool(store, "nara.console.details", selection.is_some());
        if let Some((id, level, message, detail, _)) = selection {
            let category = entries[*id as usize - 1]
                .code
                .as_deref()
                .unwrap_or("Editor");
            set_str(store, "nara.console.index", format!("#{id:04}"));
            set_str(
                store,
                "nara.console.severity",
                ["Info", "Warn", "Error", "OK"][*level as usize],
            );
            set_str(
                store,
                "nara.console.source",
                if detail.is_empty() {
                    category.to_owned()
                } else {
                    format!("{category} · {detail}")
                },
            );
            set_str(
                store,
                "nara.console.message",
                display_message(message).as_ref(),
            );
        } else {
            self.selected = None;
            set_str(store, "nara.console.message", "");
        }
        self.last_selected = self.selected;
        let rows: Vec<UiValue> = filtered[start..]
            .iter()
            .map(|(id, level, message, detail, repeats)| {
                obj([
                    ("id", UiValue::U64(base + *id)),
                    ("time", format!("#{id:04}").into()),
                    ("level", UiValue::U64(*level)),
                    ("level_label", UiValue::Null),
                    ("message", display_message(message).as_ref().into()),
                    ("repeats", UiValue::I64(*repeats)),
                    ("detail", display_message(detail).as_ref().into()),
                ])
            })
            .collect();

        set_str(
            store,
            "nara.console.count",
            if entries.len() == 1 {
                "1 entry".to_owned()
            } else {
                format!("{} entries", entries.len())
            },
        );
        set_value(
            store,
            "nara.console.severity_counts",
            severity_counts(info, warn, err, success),
        );
        set_value(store, "nara.console.rows", list(rows));
    }
}

fn severity_counts(info: i64, warning: i64, error: i64, success: i64) -> UiValue {
    let bucket = |n: i64| obj([("raw", UiValue::I64(n)), ("groups", UiValue::I64(n))]);
    obj([
        ("info", bucket(info)),
        ("warning", bucket(warning)),
        ("error", bucket(error)),
        ("success", bucket(success)),
    ])
}

#[cfg(test)]
#[test]
fn startup_and_console_rows_do_not_expose_host_paths() {
    let (copy, mut ws) = crate::workspace::fixture();
    let runtime = tempfile::tempdir().unwrap();
    ws.bind_control_at(runtime.path());
    assert!(
        ws.console
            .entries()
            .iter()
            .any(|entry| entry.message == "Editor IPC ready")
    );
    for entry in ws.console.entries() {
        assert_eq!(display_message(&entry.message), entry.message);
    }
    ws.console.push(nara_core::Diagnostic {
        severity: DiagnosticSeverity::Info,
        code: None,
        message: "External file".into(),
        location: Some(nara_core::SourceLoc {
            path: runtime.path().join("external.ron"),
            line_column: None,
        }),
    });
    ws.console.push(nara_core::Diagnostic {
        severity: DiagnosticSeverity::Warning,
        code: None,
        message: format!(
            "Failed to read '{}'",
            runtime.path().join("private data").display()
        ),
        location: Some(nara_core::SourceLoc {
            path: ws.project.directory().join("assets").join("scene.ron"),
            line_column: None,
        }),
    });
    let mut store = DataStore::new();
    ConsolePanel::seed(&mut store);
    ConsolePanel::default().sync(&mut store, &ws, false, true);
    let rows = store
        .get(store.find_path("nara.console.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    assert_eq!(
        rows[rows.len() - 2].as_object().unwrap()["detail"].as_str(),
        Some("external.ron")
    );
    let diagnostic = rows.last().unwrap().as_object().unwrap();
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .ends_with("[local path]")
    );
    assert_eq!(
        std::path::Path::new(diagnostic["detail"].as_str().unwrap()),
        std::path::Path::new("assets/scene.ron")
    );
    for path in [copy.path(), runtime.path()] {
        assert!(!format!("{rows:?}").contains(path.file_name().unwrap().to_str().unwrap()));
    }
}

#[cfg(test)]
#[test]
fn detail_selection_tracks_the_entry_and_clears_when_filtered() {
    let (_copy, mut ws) = crate::workspace::fixture();
    ws.console.clear();
    ws.warn("First line\nSecond line");
    let mut panel = ConsolePanel::default();
    let mut store = DataStore::new();
    ConsolePanel::seed(&mut store);
    panel.selected = Some(ws.console.revision());
    panel.sync(&mut store, &ws, false, false);
    assert_eq!(get_str(&store, "nara.console.index"), Some("#0001"));
    assert_eq!(
        get_str(&store, "nara.console.message"),
        Some("First line\nSecond line")
    );
    ws.info("Next");
    panel.sync(&mut store, &ws, false, false);
    assert_eq!(get_str(&store, "nara.console.severity"), Some("Warn"));
    set_bool(&mut store, "nara.console.warning", false);
    panel.sync(&mut store, &ws, false, false);
    assert_eq!(panel.selected, None);
}
