use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use super::{
    BuildEvent, Diagnostic, DiagnosticSeverity, OutputLine, ProjectInspection, ProjectTrust,
    VerifyOptions, VerifyReport, diagnostics_ok,
};
use nara_core::AssetId;
use nara_manifest::BudgetLimits;
use nara_telemetry::{EngineHealthSnapshot, HealthBudget};

use crate::workflow::{
    inspect::{InspectionContext, inspect_scene_with_context},
    shot::find_helper,
};

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerfBudgets {
    pub max_entities: Option<u64>,
    pub max_assets: Option<u64>,
    pub max_source_bytes: Option<u64>,
    pub max_archive_bytes: Option<u64>,
    pub max_cooked_products: Option<u64>,
    pub max_draw_calls: Option<u64>,
    pub max_frame_ns: Option<u64>,
    pub baseline_draw_calls: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthBudget>,
}

impl PerfBudgets {
    fn with_defaults(&self, defaults: &BudgetLimits) -> Self {
        Self {
            max_entities: self.max_entities.or(defaults.max_entities),
            max_assets: self.max_assets.or(defaults.max_assets),
            max_source_bytes: self.max_source_bytes.or(defaults.max_source_bytes),
            max_archive_bytes: self.max_archive_bytes.or(defaults.max_archive_bytes),
            max_cooked_products: self.max_cooked_products.or(defaults.max_cooked_products),
            max_draw_calls: self.max_draw_calls.or(defaults.max_draw_calls),
            max_frame_ns: self.max_frame_ns.or_else(|| {
                defaults
                    .max_frame_ms
                    .map(|ms| (ms * 1_000_000.0).round() as u64)
            }),
            baseline_draw_calls: self.baseline_draw_calls.or(defaults.baseline_draw_calls),
            health: self.health,
        }
    }

    pub(super) fn requires_capture(&self) -> bool {
        self.max_draw_calls.is_some()
            || self.max_frame_ns.is_some()
            || self.baseline_draw_calls.is_some()
    }
}

#[derive(Debug, Default, Serialize)]
pub struct PerfReport {
    pub authored_assets: u64,
    pub source_bytes: u64,
    pub archive_bytes: Option<u64>,
    pub cooked_products: Option<u64>,
    /// BLAKE3 of the published archive verified against its current Cook receipt.
    pub delivery_archive_blake3: Option<String>,
    /// BLAKE3 of each temporary archive used for the corresponding scene's render metrics.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub capture_archives: BTreeMap<AssetId, String>,
    pub max_scene_entities: Option<u64>,
    pub max_draw_calls: Option<u64>,
    pub max_frame_ns: Option<u64>,
    pub budgets: PerfBudgets,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub health_samples: Vec<EngineHealthSnapshot>,
    #[serde(skip)]
    pub(super) capture_failed: bool,
}

pub(super) fn run(
    project: &Path,
    (options, limits): (&VerifyOptions, &super::budget::ResolvedLimits),
    context: &InspectionContext,
    inventory: &ProjectInspection,
    scenes: &[String],
    report: &mut VerifyReport,
    (stop, build, output): (
        &mut impl FnMut() -> bool,
        &mut impl FnMut(BuildEvent),
        &mut impl FnMut(OutputLine),
    ),
) {
    let mut metrics = PerfReport {
        authored_assets: inventory.assets.len() as u64,
        source_bytes: inventory
            .assets
            .iter()
            .fold(0_u64, |bytes, asset| bytes.saturating_add(asset.byte_size)),
        budgets: options.budgets.with_defaults(&limits.metrics),
        ..PerfReport::default()
    };
    metrics.budgets.health = limits.health;
    #[cfg(feature = "delivery")]
    match archive_metrics(project, Path::new(&inventory.assets_root), &mut *stop) {
        Ok(Some((bytes, products, digest))) => {
            metrics.archive_bytes = Some(bytes);
            metrics.cooked_products = Some(products);
            metrics.delivery_archive_blake3 = Some(digest);
        }
        Ok(None) => {}
        Err(error) if error.is_interrupted() => return,
        Err(error) => report.error("nara.verify.archive_read", error.to_string()),
    }
    let mut largest_scene = None;
    for scene in scenes {
        if stop() {
            return;
        }
        match inspect_scene_with_context(context, scene, stop) {
            Err(error) if error.is_cancelled() => return,
            Ok(result) => {
                report.diagnostics.extend(result.diagnostics);
                if let Some(count) = result.prefab_expansion.expanded_entity_count {
                    largest_scene = largest_scene.max(Some(count as u64));
                } else {
                    largest_scene = None;
                    break;
                }
            }
            Err(error) => {
                report.diagnostics.extend_from_slice(error.diagnostics());
                largest_scene = None;
                break;
            }
        }
    }
    metrics.max_scene_entities = largest_scene;
    let explicit = options.perf_helper();
    let required = metrics.budgets.requires_capture()
        || (explicit.is_some() && metrics.budgets.health.is_none());
    let capture_diagnostics = report.diagnostics.len();
    if required {
        if options.trust != ProjectTrust::Trusted {
            report.error(
                "nara.verify.helper_untrusted",
                "Performance capture was skipped. Pass --trusted to run nara-shot.",
            );
        } else {
            match find_helper(explicit.or(options.helper.as_deref())) {
                Ok(helper) => capture_metrics(
                    project,
                    scenes,
                    (&helper, options.trust),
                    &mut metrics,
                    report,
                    (stop, build, output),
                ),
                Err(diagnostic) => report.diagnostics.push(*diagnostic),
            }
        }
    }
    let capture_failed = !diagnostics_ok(&report.diagnostics[capture_diagnostics..]);
    check_budgets(&metrics, report, capture_failed);
    // Health uses the budget protocol, including for standalone perf runs.
    metrics.capture_failed = capture_failed;
    if let (Some(draws), Some(baseline)) =
        (metrics.max_draw_calls, metrics.budgets.baseline_draw_calls)
    {
        report.badges.draw_call_delta = i64::try_from(draws)
            .ok()
            .and_then(|draws| i32::try_from(draws - i64::from(baseline)).ok());
    }
    report.perf = Some(metrics);
}

#[cfg(feature = "delivery")]
fn archive_metrics(
    project: &Path,
    asset_root: &Path,
    stop: impl FnMut() -> bool,
) -> Result<Option<(u64, u64, String)>, nara_cook::delivery::DeliveryError> {
    let Some((archive, bytes, digest)) =
        nara_cook::delivery::verify_delivery_archive_interruptible(project, asset_root, stop)?
    else {
        return Ok(None);
    };
    let products = archive
        .entries()
        .iter()
        .filter(|entry| !nara_scene::cooked::boot::uses_boot_index_id(entry.reference()))
        .count();
    Ok(Some((bytes, products as u64, digest)))
}

fn check_budgets(metrics: &PerfReport, report: &mut VerifyReport, capture_failed: bool) {
    let budgets = &metrics.budgets;
    for (name, value, maximum) in [
        ("entities", metrics.max_scene_entities, budgets.max_entities),
        ("assets", Some(metrics.authored_assets), budgets.max_assets),
        (
            "source_bytes",
            Some(metrics.source_bytes),
            budgets.max_source_bytes,
        ),
        (
            "archive_bytes",
            metrics.archive_bytes,
            budgets.max_archive_bytes,
        ),
        (
            "cooked_products",
            metrics.cooked_products,
            budgets.max_cooked_products,
        ),
        (
            "draw_calls",
            metrics.max_draw_calls,
            budgets.max_draw_calls.filter(|_| !capture_failed),
        ),
        (
            "frame_ns",
            metrics.max_frame_ns,
            budgets.max_frame_ns.filter(|_| !capture_failed),
        ),
    ] {
        if let Some(maximum) = maximum {
            match value {
                Some(value) if value > maximum => {
                    let mut diagnostic = Diagnostic::error(
                        "nara.verify.budget_exceeded",
                        "verify",
                        format!("{name} is {value}, exceeding the budget of {maximum}"),
                    );
                    diagnostic.slot = Some(name.into());
                    report.diagnostics.push(diagnostic);
                }
                Some(_) => {}
                None => report.error(
                    "nara.verify.metric_unavailable",
                    format!("The {name} budget could not be evaluated without its metric"),
                ),
            }
        }
    }
    if metrics.archive_bytes.is_none()
        && budgets.max_archive_bytes.is_none()
        && budgets.max_cooked_products.is_none()
    {
        report.diagnostics.push(Diagnostic::new("nara.verify.archive_unavailable", DiagnosticSeverity::Info,
            "verify", "Cooked archive size and product count are unavailable. Run `nara build` to measure delivery artifacts."));
    }
}

#[cfg(feature = "delivery")]
fn capture_metrics(
    project: &Path,
    scenes: &[String],
    (helper, trust): (&Path, ProjectTrust),
    metrics: &mut PerfReport,
    report: &mut VerifyReport,
    (stop, build, output): (
        &mut impl FnMut() -> bool,
        &mut impl FnMut(BuildEvent),
        &mut impl FnMut(OutputLine),
    ),
) {
    use crate::workflow::shot::{ArchiveSelection, ShotOptions, capture_project};
    use nara_dev_protocol::visual_verification::CaptureSettings;

    if scenes.is_empty() {
        report.error(
            "nara.verify.capture_scene_missing",
            "Performance capture requires an authored scene",
        );
        return;
    }
    let directory =
        match nara_cook::process::private_tempdir_in(&std::env::temp_dir(), "nara-verify-") {
            Ok(directory) => directory,
            Err(error) => {
                report.error("nara.verify.capture_output", error.to_string());
                return;
            }
        };
    let mut settings = CaptureSettings::default();
    (settings.width, settings.height, settings.frames) = (320, 180, 3);
    let mut capture = ShotOptions {
        scene: None,
        out: directory.path().join("frame.png"),
        archive: ArchiveSelection::Cook(trust),
        helper: Some(helper.to_path_buf()),
        settings,
        timeout: std::time::Duration::from_secs(120),
    };
    for scene in scenes {
        if stop() {
            return;
        }
        capture.scene = Some(scene.clone());
        let shot = capture_project(project, &capture, &mut *stop, &mut *build, &mut *output);
        report.diagnostics.extend(shot.diagnostics);
        if !shot.ok {
            metrics.max_draw_calls = None;
            metrics.max_frame_ns = None;
            return;
        }
        let Some(evidence) = shot.evidence else {
            continue;
        };
        metrics
            .capture_archives
            .insert(evidence.scene_id, evidence.archive_blake3);
        for frame in evidence.frame_metrics {
            metrics.max_draw_calls = metrics
                .max_draw_calls
                .max(frame.view_draw_calls.into_iter().max());
            metrics.max_frame_ns = metrics.max_frame_ns.max(Some(frame.render_ns));
        }
    }
}

#[cfg(all(test, feature = "delivery"))]
mod tests {
    use std::fs;

    use nara_cook::delivery::{cook_project, project_archive};

    use crate::workflow::verify::{VerifySuite, verify_project};

    use super::*;

    #[test]
    fn health_budget_is_optional_and_strict_in_json_and_toml() {
        let budgets = PerfBudgets::default();
        assert_eq!(serde_json::from_str::<PerfBudgets>("{}").unwrap(), budgets);
        assert!(!budgets.requires_capture());
        assert!(
            serde_json::to_value(&budgets)
                .unwrap()
                .get("health")
                .is_none()
        );
        let previous = toml::from_str::<PerfBudgets>("max_entities = 42").unwrap();
        assert_eq!(previous.max_entities, Some(42));
        assert_eq!(previous.health, None);
        let configured: PerfBudgets = toml::from_str("[health]\nmax_io_queued = 0").unwrap();
        assert_eq!(configured.health.unwrap().max_io_queued, Some(0));
        assert_eq!(configured.with_defaults(&Default::default()), configured);
        assert!(serde_json::from_str::<PerfBudgets>(r#"{"health":{"max_io_queue":1}}"#).is_err());
    }

    fn verify_health(budget: serde_json::Value, samples: serde_json::Value) -> VerifyReport {
        use crate::workflow::verify::BudgetOptions;
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("budget.json");
        let report = fixture.path().join("report.json");
        fs::write(&config, serde_json::json!({"health":budget}).to_string()).unwrap();
        fs::write(
            &report,
            serde_json::json!({"snapshots":samples}).to_string(),
        )
        .unwrap();
        let options = VerifyOptions {
            suite: VerifySuite::Budget,
            budget_file: Some(config),
            budget: Some(BudgetOptions {
                report_file: Some(report),
                ..Default::default()
            }),
            ..Default::default()
        };
        verify_project(fixture.path(), &options, || false, |_| {}, |_| {})
    }

    #[test]
    fn health_window_gates_deltas_and_preserves_gaps() {
        use serde_json::json;
        let first = json!({"health":{"io_rejected":{"measured":27}}});
        let last = json!({"health":{"io_rejected":{"measured":29}}});
        let pass = verify_health(json!({"max_io_rejected":2}), json!([first, last]));
        assert!(pass.ok, "{:?}", pass.diagnostics);
        assert_eq!(pass.budget.unwrap().health_sample_count, Some(2));
        for (limit, samples) in [(1, json!([first, last])), (2, json!([first, {}, last]))] {
            let failed = verify_health(json!({"max_io_rejected":limit}), samples);
            assert!(!failed.ok);
            assert!(!failed.budget.unwrap().ok);
            assert!(failed.diagnostics.iter().any(|d| d.code
                == if limit == 1 {
                    "nara.verify.health_budget_failed"
                } else {
                    "nara.verify.metric_unavailable"
                }
                && d.slot.as_deref() == Some("io_rejected")
                && d.message.contains("IoRejected")));
        }
    }

    #[test]
    fn health_breaker_preempts_limits_and_missing_providers_fail_closed() {
        use serde_json::json;
        let budget = json!({"max_audio_underruns":0});
        let failed = verify_health(
            budget.clone(),
            json!([{"health":{"gpu_breaker":{"measured":"open"}}}]),
        );
        assert!(!failed.ok);
        assert!(
            failed
                .diagnostics
                .iter()
                .any(|d| d.message.contains("BreakerOpen"))
        );
        assert_eq!(failed.exit_code(), 1);
        let check = &failed.budget.unwrap().checks[0];
        assert_eq!(check.metric, "gpu_breaker");
        assert_eq!(
            check.health_outcome,
            Some(nara_telemetry::HealthOutcome::BreakerOpen)
        );
        let absent = verify_health(budget.clone(), json!([{}, {}]));
        assert!(!absent.ok);
        assert!(
            absent
                .diagnostics
                .iter()
                .any(|d| d.code == "nara.verify.metric_unavailable")
        );
        let missing = verify_health(
            budget,
            json!([{"health":{}},{"health":{"audio_underruns":{"unavailable":"missing_provider"}}}]),
        );
        assert!(!missing.ok);
        assert_eq!(missing.exit_code(), 3);
        assert!(
            missing
                .diagnostics
                .iter()
                .any(|d| d.message.contains("AudioUnderruns"))
        );
    }

    #[test]
    fn health_checks_drive_reports_and_trace_counts() {
        use crate::workflow::verify::BudgetOptions;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.json");
        let trace = dir.path().join("trace.json");
        let file = dir.path().join("limits.json");
        fs::write(&file, r#"{"health":{"max_device_losses":0}}"#).unwrap();
        for (samples, expected, valid) in [
            (
                json!([{"health":{"device_losses":{"measured":0}}}]),
                nara_telemetry::BudgetVerdict::InsufficientEvidence,
                1,
            ),
            (
                json!([{"health":{"device_losses":{"measured":0}}},{"health":{"device_losses":{"measured":1}}}]),
                nara_telemetry::BudgetVerdict::Exceeded,
                2,
            ),
        ] {
            fs::write(&path, json!({"snapshots":samples}).to_string()).unwrap();
            let options = VerifyOptions {
                suite: VerifySuite::Budget,
                budget_file: Some(file.clone()),
                budgets: PerfBudgets {
                    health: Some(HealthBudget::default()),
                    ..Default::default()
                },
                budget: Some(BudgetOptions {
                    report_file: Some(path.clone()),
                    trace_out: Some(trace.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let result = verify_project(dir.path(), &options, || false, |_| {}, |_| {});
            let budget = result.budget.unwrap();
            assert_eq!(budget.verdict, expected);
            let checks = json!(budget.checks);
            assert_eq!(checks[0]["metric"], "device_losses");
            assert_eq!(checks[0]["valid_samples"], valid);
            assert_eq!(checks[0]["ok"], false);
            let wire: serde_json::Value =
                serde_json::from_slice(&fs::read(&trace).unwrap()).unwrap();
            let summary = &wire["traceEvents"].as_array().unwrap().last().unwrap()["args"];
            assert_eq!(summary["failed"], 1);
            assert_eq!(summary["device_losses_valid_samples"], valid);
            assert_eq!(summary["device_losses"], checks[0]["observed"]);
        }
    }

    #[test]
    fn failed_capture_does_not_produce_missing_health_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("assets")).unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname='Fixture'\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='1.0.0'\n",
        )
        .unwrap();
        let options = VerifyOptions {
            suite: VerifySuite::Perf,
            budgets: PerfBudgets {
                max_draw_calls: Some(0),
                health: Some(HealthBudget {
                    max_device_losses: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let result = verify_project(root, &options, || false, |_| {}, |_| {});
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|d| d.code == "nara.verify.helper_untrusted")
                .count(),
            1
        );
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|d| d.code == "nara.verify.metric_unavailable")
        );
    }

    #[test]
    fn combined_perf_budget_uses_the_same_window_as_trace_replay() {
        use crate::workflow::verify::BudgetOptions;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join("assets")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'health-fixture'\nversion = '1.0.0'\n",
        )
        .unwrap();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname = 'Health'\nversion = '1.0.0'\n",
        )
        .unwrap();
        let source = root.join("samples.json");
        let trace = root.join("trace.json");
        let mut sample = EngineHealthSnapshot::default();
        sample.set_pacing(2, 2);
        sample.set_io(3, 2, 17);
        let snapshots = serde_json::json!({"snapshots":[{"entity_count": 1, "health":sample}, {"entity_count": 2, "health":sample}]});
        fs::write(&source, snapshots.to_string()).unwrap();
        let verify = |path, trace_out| {
            let options = VerifyOptions {
                suite: VerifySuite::Perf,
                budgets: PerfBudgets {
                    health: Some(HealthBudget {
                        max_io_rejected: Some(0),
                        max_saturated_frames: Some(2),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                budget: Some(BudgetOptions {
                    report_file: Some(path),
                    trace_out,
                    ..Default::default()
                }),
                ..Default::default()
            };
            verify_project(root, &options, || false, |_| {}, |_| {})
        };
        for report in [verify(source, Some(trace.clone())), verify(trace, None)] {
            assert!(report.ok, "{:?}", report.diagnostics);
            assert_eq!(report.perf.unwrap().health_samples, [sample; 2]);
            assert!(report.budget.unwrap().ok);
        }
    }

    #[test]
    fn archive_budgets_require_a_fresh_cook_receipt() {
        const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        fs::write(root.join("nara.toml"), format!("[project]\nname = 'Perf fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{SCENE}']\n")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'perf-fixture'\nversion = '1.0.0'\n",
        )
        .unwrap();
        fs::create_dir(root.join("assets")).unwrap();
        let scene_path = root.join("assets/level.scene.ron");
        let scene = format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#);
        fs::write(
            root.join("assets/level.scene.ron.meta"),
            format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
        fs::write(&scene_path, &scene).unwrap();
        cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        let archive = project_archive(root);
        let published = fs::read(&archive).unwrap();
        let options = VerifyOptions {
            suite: VerifySuite::Perf,
            budgets: PerfBudgets {
                max_archive_bytes: Some(published.len() as u64),
                max_cooked_products: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };
        let verify = || verify_project(root, &options, || false, |_| {}, |_| {});
        let fresh = verify();
        assert!(fresh.ok, "{:?}", fresh.diagnostics);
        let perf = fresh.perf.unwrap();
        assert_eq!(perf.archive_bytes, Some(published.len() as u64));
        assert_eq!(perf.cooked_products, Some(1));
        assert_eq!(
            perf.delivery_archive_blake3,
            Some(blake3::hash(&published).to_hex().to_string())
        );
        assert!(perf.capture_archives.is_empty());

        fs::write(&scene_path, format!("{scene}\n// Changed after Cook\n")).unwrap();
        let stale = verify();
        assert!(!stale.ok);
        assert!(
            stale
                .diagnostics
                .iter()
                .any(|entry| entry.code == "nara.verify.archive_read")
        );
        let perf = stale.perf.unwrap();
        assert!(perf.archive_bytes.is_none());
        assert!(perf.cooked_products.is_none());
        assert!(perf.delivery_archive_blake3.is_none());
        assert_eq!(fs::read(&archive).unwrap(), published);

        fs::write(&scene_path, &scene).unwrap();
        let manifest = root.join("nara.toml");
        let original = fs::read_to_string(&manifest).unwrap();
        fs::write(manifest, format!("{original}boot_assets = ['{SCENE}']\n")).unwrap();
        let changed_delivery = verify();
        assert!(!changed_delivery.ok);
        assert!(
            changed_delivery
                .perf
                .unwrap()
                .delivery_archive_blake3
                .is_none()
        );
        assert_eq!(fs::read(archive).unwrap(), published);
    }
}

#[cfg(not(feature = "delivery"))]
fn capture_metrics(
    _: &Path,
    _: &[String],
    _: (&Path, ProjectTrust),
    _: &mut PerfReport,
    report: &mut VerifyReport,
    _: (
        &mut impl FnMut() -> bool,
        &mut impl FnMut(BuildEvent),
        &mut impl FnMut(OutputLine),
    ),
) {
    report.error(
        "nara.verify.capture_unavailable",
        "Performance capture requires nara built with the delivery feature",
    );
}
