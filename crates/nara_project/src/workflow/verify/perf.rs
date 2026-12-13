use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{
    BuildEvent, Diagnostic, DiagnosticSeverity, OutputLine, ProjectInspection, ProjectTrust,
    VerifyOptions, VerifyReport, diagnostics_ok,
};
use nara_manifest::BudgetLimits;

use crate::workflow::{inspect::inspect_scene, read_manifest_config, shot::find_helper};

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
}

impl PerfBudgets {
    fn with_defaults(&self, defaults: BudgetLimits) -> Self {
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
    pub max_scene_entities: Option<u64>,
    pub max_draw_calls: Option<u64>,
    pub max_frame_ns: Option<u64>,
    pub budgets: PerfBudgets,
}

pub(super) fn run(
    project: &Path,
    options: &VerifyOptions,
    inventory: &ProjectInspection,
    scenes: &[String],
    report: &mut VerifyReport,
    (stop, build, output): (
        &mut impl FnMut() -> bool,
        &mut impl FnMut(BuildEvent),
        &mut impl FnMut(OutputLine),
    ),
) {
    let mut defaults = match read_manifest_config(project) {
        Ok(manifest) => manifest
            .verify
            .and_then(|verify| verify.budget)
            .unwrap_or_default(),
        Err(error) => {
            report.diagnostics.push(Diagnostic::from(&error));
            return;
        }
    };
    if let Some(budget) = &options.budget {
        if let Some(path) = &budget.config_file {
            match super::budget::read_limits(path) {
                Ok(file_limits) => defaults = defaults.override_with(&file_limits),
                Err(error) => {
                    report.diagnostics.push(error.diagnostic(Some(path)));
                    return;
                }
            }
        }
        defaults = defaults.override_with(&budget.limits);
    }
    let mut metrics = PerfReport {
        authored_assets: inventory.assets.len() as u64,
        source_bytes: inventory
            .assets
            .iter()
            .fold(0_u64, |bytes, asset| bytes.saturating_add(asset.byte_size)),
        budgets: options.budgets.with_defaults(defaults),
        ..PerfReport::default()
    };
    #[cfg(feature = "delivery")]
    match archive_metrics(project, &mut *stop) {
        Ok(archive) => {
            if let Some((bytes, products)) = archive {
                metrics.archive_bytes = Some(bytes);
                metrics.cooked_products = Some(products);
            }
        }
        Err(error) => report.error("nara.verify.archive_read", error),
    }
    let mut largest_scene = None;
    for scene in scenes {
        if stop() {
            return;
        }
        match inspect_scene(project, scene) {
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
    let required = metrics.budgets.requires_capture() || explicit.is_some();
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
    stop: impl FnMut() -> bool,
) -> Result<Option<(u64, u64)>, String> {
    let file = match nara_cook::delivery::open_project_archive_interruptible(project, stop) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let bytes = file.metadata().map_err(|error| error.to_string())?.len();
    let archive =
        nara_asset::cooked::NpakArchive::from_file(file).map_err(|error| error.to_string())?;
    let products = archive
        .entries()
        .iter()
        .filter(|entry| !nara_scene::cooked::boot::uses_boot_index_id(entry.reference()))
        .count();
    Ok(Some((bytes, products as u64)))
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
            "verify", "Cooked archive size and product count are unavailable. Run `nara cook` to measure delivery artifacts."));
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
    let directory = match tempfile::Builder::new().prefix("nara-verify-").tempdir() {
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
        for frame in shot
            .evidence
            .into_iter()
            .flat_map(|evidence| evidence.frame_metrics)
        {
            metrics.max_draw_calls = metrics
                .max_draw_calls
                .max(frame.view_draw_calls.into_iter().max());
            metrics.max_frame_ns = metrics.max_frame_ns.max(Some(frame.render_ns));
        }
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
