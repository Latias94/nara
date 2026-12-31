//! Runtime budget verification over captured data or a trusted project probe.

mod evidence;
mod files;

use std::{
    ffi::OsString,
    fmt, io,
    path::{self, Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};

use nara_cook::process::{ProjectTrust, capture_stdout_with_timeout};
use nara_core::AssetId;
use nara_dev_protocol::visual_verification::CaptureAdapter;
use nara_manifest::{BudgetLimits, ProjectManifest};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::workflow::shot::find_helper;

pub use evidence::BudgetSnapshot;
use evidence::{BudgetEvidence, JsonObject};
use files::{TraceDestination, read_limited};

use super::{Diagnostic, FailureKind, OutputLine, VerifyOptions, VerifyReport, diagnostics_ok};

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_REPORT_BYTES: usize = 64 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Default, PartialEq)]
pub struct BudgetOptions {
    /// Per-metric overrides of the budget file and `nara.toml` values.
    pub limits: BudgetLimits,
    /// A JSON object, TOML table or RON struct with the same field names as `[verify.budget]`.
    pub config_file: Option<PathBuf>,
    /// A JSON [`BudgetSnapshot`], snapshot series, or Chrome Trace with budget samples.
    /// Accepts at most 64 MiB, 100,000 snapshots, and 200,001 trace events.
    /// When omitted, the trusted helper supplies the report via stdout.
    /// The helper runs in the project directory with `budget --json` and optional `--scene`.
    pub report_file: Option<PathBuf>,
    /// Require evidence that the preview skipped no components or dependencies.
    pub strict: bool,
    /// Destination for the capture with a budget summary counter appended.
    /// The annotated trace must fit the same byte and event limits as an input report.
    pub trace_out: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct BudgetReport {
    pub ok: bool,
    pub verdict: nara_telemetry::BudgetVerdict,
    pub gpu_coverage_bps: u16,
    pub hitches: Vec<nara_telemetry::HitchAttribution>,
    pub snapshot_count: usize,
    pub frame_sample_count: usize,
    pub checks: Vec<BudgetCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_sample_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<BudgetProvenance>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetProvenance {
    pub scene_id: Option<AssetId>,
    pub archive_blake3: Option<String>,
    pub adapter: Option<CaptureAdapter>,
    pub skipped_component_count: Option<usize>,
    pub skipped_dependency_count: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct BudgetCheck {
    pub metric: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_samples: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_outcome: Option<nara_telemetry::HealthOutcome>,
    pub observed: Option<BudgetValue>,
    pub limit: BudgetValue,
    pub ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(untagged)]
pub enum BudgetValue {
    Count(u64),
    Number(f64),
}

impl From<u64> for BudgetValue {
    fn from(value: u64) -> Self {
        Self::Count(value)
    }
}

impl From<f64> for BudgetValue {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl fmt::Display for BudgetValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count(value) => value.fmt(f),
            Self::Number(value) => value.fmt(f),
        }
    }
}

#[derive(Debug, Error)]
pub(super) enum BudgetError {
    #[error("could not read budget configuration: {0}")]
    ConfigRead(#[source] io::Error),
    #[error("invalid budget configuration: {0}")]
    ConfigInvalid(String),
    #[error("no runtime limits configured in [verify.budget], --budget-file, or the CLI")]
    NoLimits,
    #[error("could not read runtime budget report: {0}")]
    ReportRead(#[source] io::Error),
    #[error("invalid runtime budget report: {0}")]
    ReportInvalid(String),
    #[error("invalid runtime budget trace: {0}")]
    TraceInvalid(String),
    #[error("Pass --trusted to run the budget probe, or supply --budget-report.")]
    HelperUntrusted,
    #[error("{}", .0.message)]
    HelperMissing(Box<Diagnostic>),
    #[error("could not run budget probe: {0}")]
    HelperIo(#[source] io::Error),
    #[error("budget probe exited with {status}{detail}")]
    HelperFailed { status: ExitStatus, detail: String },
    #[error("budget capture failed{detail}")]
    CaptureFailed { detail: String },
    #[error("budget probe exceeded its {} second time limit", PROBE_TIMEOUT.as_secs())]
    HelperTimeout,
    #[error("Verification was interrupted")]
    Interrupted,
    #[error("could not write budget trace: {0}")]
    TraceWrite(#[source] io::Error),
}

impl BudgetError {
    pub(super) fn diagnostic(&self, path: Option<&Path>) -> Diagnostic {
        let code = match self {
            Self::ConfigRead(_) => "nara.verify.budget_config_read",
            Self::ConfigInvalid(_) => "nara.verify.budget_config_invalid",
            Self::NoLimits => "nara.verify.budget_limits_missing",
            Self::ReportRead(_) => "nara.verify.budget_report_read",
            Self::ReportInvalid(_) => "nara.verify.budget_report_invalid",
            Self::TraceInvalid(_) => "nara.verify.budget_trace_invalid",
            Self::HelperUntrusted => "nara.verify.helper_untrusted",
            Self::HelperMissing(_) | Self::HelperIo(_) => "nara.verify.budget_helper_io",
            Self::HelperFailed { .. } => "nara.verify.budget_helper_failed",
            Self::CaptureFailed { .. } => "nara.verify.budget_capture_failed",
            Self::HelperTimeout => "nara.verify.budget_helper_timeout",
            Self::Interrupted => "nara.verify.interrupted",
            Self::TraceWrite(_) => "nara.verify.budget_trace_write",
        };
        let mut diagnostic = Diagnostic::error(code, "verify", self.to_string());
        diagnostic.path = path.map(|path| path.to_string_lossy().into_owned());
        diagnostic
    }
}

enum EvidenceSource<'a> {
    Report(&'a Path),
    Probe(PathBuf),
}

impl EvidenceSource<'_> {
    fn path(&self) -> &Path {
        match self {
            Self::Report(path) => path,
            Self::Probe(path) => path,
        }
    }
}

pub(super) struct BudgetInputs<'a> {
    source: Result<EvidenceSource<'a>, BudgetError>,
    trace: io::Result<Option<TraceDestination>>,
}

pub(super) fn prepare_inputs<'a>(
    project: &Path,
    options: &'a VerifyOptions,
    replay_log: Option<&Path>,
    perf_health: bool,
) -> Option<BudgetInputs<'a>> {
    let budget = options.budget.as_ref();
    if budget.is_none() && !perf_health {
        return None;
    }
    let source = if let Some(path) = budget.and_then(|b| b.report_file.as_ref()) {
        Ok(EvidenceSource::Report(path))
    } else if options.trust == ProjectTrust::Trusted {
        find_helper(options.helper.as_deref())
            .map(EvidenceSource::Probe)
            .map_err(BudgetError::HelperMissing)
    } else {
        Err(BudgetError::HelperUntrusted)
    };
    let manifest = project.join("nara.toml");
    let archive = nara_cook::project::project_archive(project);
    let trace = budget
        .and_then(|b| b.trace_out.as_deref())
        .map(|path| {
            let evidence = source.as_ref().ok().map(EvidenceSource::path);
            let inputs = options.protected_inputs(&manifest, evidence, replay_log);
            TraceDestination::open(path, &archive, inputs)
        })
        .transpose();
    Some(BudgetInputs { source, trace })
}

pub(super) fn run(
    project: &Path,
    options: &VerifyOptions,
    inputs: BudgetInputs<'_>,
    (manifest, resolved): (Option<&ProjectManifest>, &ResolvedLimits),
    report: &mut VerifyReport,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) {
    let defaults = BudgetOptions::default();
    let budget = options.budget.as_ref().unwrap_or(&defaults);
    let limits = if options.budget.is_some() {
        &resolved.metrics
    } else {
        &defaults.limits
    };
    let health = resolved.health;
    if let Err(error) = validate_runtime_limits(limits, health.is_some()) {
        report
            .diagnostics
            .push(error.diagnostic(options.budget_file()));
        return;
    }
    let trace = match inputs.trace {
        Ok(trace) => trace,
        Err(error) => {
            report
                .diagnostics
                .push(BudgetError::TraceWrite(error).diagnostic(budget.trace_out.as_deref()));
            return;
        }
    };
    let source = match inputs.source {
        Ok(source) => source,
        Err(error) => {
            report
                .diagnostics
                .push(error.diagnostic(options.helper.as_deref()));
            return;
        }
    };
    let scene = if let Some(manifest) = manifest
        && (matches!(source, EvidenceSource::Probe(_)) || options.scene.is_some())
    {
        let mut diagnostics = Vec::new();
        let selection = crate::workflow::inspect::resolve_shot_scene(
            project,
            manifest,
            options.scene.as_deref(),
            false,
            &mut diagnostics,
        );
        let valid = crate::workflow::diagnostics::diagnostics_ok(&diagnostics);
        report.diagnostics.extend(diagnostics);
        match selection {
            Ok(scene) if valid => Some(scene),
            Ok(_) => return,
            Err(error) => {
                report.diagnostics.extend_from_slice(error.diagnostics());
                return;
            }
        }
    } else {
        options
            .scene
            .as_deref()
            .and_then(|scene| scene.parse().ok())
    };
    let bytes = match &source {
        EvidenceSource::Report(path) => {
            read_limited(path, MAX_REPORT_BYTES).map_err(BudgetError::ReportRead)
        }
        EvidenceSource::Probe(helper) => {
            run_probe(project, helper, scene, budget.strict, stop, output)
        }
    };
    let mut evidence = match bytes.and_then(BudgetEvidence::parse) {
        Ok(evidence) => evidence,
        Err(error) => {
            let path = if matches!(error, BudgetError::Interrupted) {
                None
            } else {
                Some(source.path())
            };
            report.diagnostics.push(error.diagnostic(path));
            return;
        }
    };
    if let Some(expected) = scene {
        evidence.check_scene(expected);
    }
    if budget.strict {
        let counts = evidence.capture.as_ref().and_then(|capture| {
            capture
                .skipped_component_count
                .zip(capture.skipped_dependency_count)
        });
        let issue = match counts {
            Some((0, 0)) => None,
            Some((components, dependencies)) => Some((
                "nara.verify.budget_skipped_content",
                format!(
                    "Strict budget verification requires a complete preview. The capture skipped {components} component rows and {dependencies} dependencies"
                ),
            )),
            None => Some((
                "nara.verify.budget_skip_counts_missing",
                "Strict budget verification requires skipped component and dependency counts"
                    .into(),
            )),
        };
        if let Some((code, message)) = issue {
            evidence
                .diagnostics
                .push(Diagnostic::error(code, "verify", message));
        }
    }
    let mut result = evaluate(&mut evidence, limits);
    if result.verdict != nara_telemetry::BudgetVerdict::Passed && result.checks.iter().all(|c| c.ok)
    {
        let (code, message) = if result.verdict == nara_telemetry::BudgetVerdict::Exceeded {
            (
                "nara.verify.budget_exceeded",
                format!(
                    "{} hitches exceed the budget of {}",
                    result.hitches.len(),
                    limits.max_hitches.unwrap_or_default()
                ),
            )
        } else {
            (
                "nara.verify.metric_unavailable",
                format!(
                    "Insufficient frame evidence for the budget (GPU coverage {} bps)",
                    result.gpu_coverage_bps
                ),
            )
        };
        report
            .diagnostics
            .push(Diagnostic::error(code, "verify", message));
    }
    for check in result.checks.iter().filter(|check| !check.ok) {
        let mut diagnostic = match check.observed {
            Some(observed) => Diagnostic::error(
                "nara.verify.budget_exceeded",
                "verify",
                format!(
                    "{} is {observed}, exceeding the budget of {}",
                    check.metric, check.limit
                ),
            ),
            None => Diagnostic::error(
                "nara.verify.metric_unavailable",
                "verify",
                format!(
                    "The {} budget could not be evaluated without its metric",
                    check.metric
                ),
            ),
        };
        diagnostic.slot = Some(check.metric.into());
        report.diagnostics.push(diagnostic);
    }
    if let Some(budget) = health
        && diagnostics_ok(&evidence.diagnostics)
    {
        let samples = &mut evidence.samples.health;
        result.health_sample_count = Some(evidence.samples.health_count);
        use nara_telemetry::BudgetVerdict;
        let checks = match health_checks(samples, &budget, result.verdict, report) {
            Ok(checks) => checks,
            Err(error) => {
                report
                    .diagnostics
                    .push(error.diagnostic(Some(source.path())));
                return;
            }
        };
        if checks.iter().any(|c| !c.ok) {
            result.ok = false;
            if result.verdict == BudgetVerdict::Passed {
                result.verdict = if checks.iter().any(|c| !c.ok && c.observed.is_some()) {
                    BudgetVerdict::Exceeded
                } else {
                    BudgetVerdict::InsufficientEvidence
                };
            }
        }
        result.checks.extend(checks);
        if let Some(perf) = &mut report.perf {
            perf.health_samples = std::mem::take(samples);
        }
    }
    if let Some(trace) = trace
        && let Err(error) = trace.write(|file| evidence.write_trace(file, &result), stop)
    {
        let path = budget
            .trace_out
            .as_deref()
            .filter(|_| !matches!(error, BudgetError::Interrupted));
        report.diagnostics.push(error.diagnostic(path));
    }
    report.diagnostics.append(&mut evidence.diagnostics);
    report.budget = Some(result);
}

fn health_checks(
    samples: &[nara_telemetry::EngineHealthSnapshot],
    budget: &nara_telemetry::HealthBudget,
    previous: nara_telemetry::BudgetVerdict,
    report: &mut VerifyReport,
) -> Result<Vec<BudgetCheck>, BudgetError> {
    use nara_telemetry::HealthOutcome;
    let checks = nara_telemetry::evaluate_health_budget(samples, budget)
        .map_err(|error| BudgetError::ReportInvalid(error.into()))?;
    // A missing secondary metric must not turn an observed failure into a tool error.
    let measured_failure = previous == nara_telemetry::BudgetVerdict::Exceeded
        || checks.iter().any(|c| {
            matches!(
                c.outcome,
                HealthOutcome::Exceeded | HealthOutcome::BreakerOpen
            )
        });
    Ok(checks
        .into_iter()
        .map(|check| {
            let ok = check.outcome == HealthOutcome::Passed;
            let insufficient = check.outcome == HealthOutcome::InsufficientEvidence;
            if !(ok || insufficient && measured_failure) {
                let (code, detail) = match check.observed {
                    Some(value) => (
                        "nara.verify.health_budget_failed",
                        format!("{:?}, observed {value}", check.outcome),
                    ),
                    None => (
                        "nara.verify.metric_unavailable",
                        String::from("insufficient evidence"),
                    ),
                };
                let mut diagnostic = Diagnostic::error(
                    code,
                    "verify",
                    format!(
                        "{} {detail}, limit {}, valid samples {}",
                        check.metric, check.limit, check.valid_samples
                    ),
                );
                diagnostic.slot = Some(check.metric.code().into());
                report.diagnostics.push(diagnostic);
            }
            BudgetCheck {
                metric: check.metric.code(),
                observed: check.observed.map(Into::into),
                limit: check.limit.into(),
                ok,
                valid_samples: Some(check.valid_samples),
                health_outcome: Some(check.outcome),
            }
        })
        .collect())
}

#[derive(Default)]
pub(super) struct ResolvedLimits {
    pub metrics: BudgetLimits,
    pub health: Option<nara_telemetry::HealthBudget>,
}

fn health_limits(h: nara_manifest::HealthBudget) -> nara_telemetry::HealthBudget {
    nara_telemetry::HealthBudget {
        max_device_losses: h.max_device_losses,
        max_audio_underruns: h.max_audio_underruns,
        max_audio_reopen_failures: h.max_audio_reopen_failures,
        max_io_rejected: h.max_io_rejected,
        max_storage_quota_failures: h.max_storage_quota_failures,
        max_io_queued: h.max_io_queued,
        max_saturated_frames: h.max_saturated_frames,
        min_drs_scale_bps: h.min_drs_scale_bps,
    }
}

pub(super) fn resolve_limits(
    manifest: Option<&ProjectManifest>,
    path: Option<&Path>,
    options: Option<&BudgetOptions>,
    overrides: Option<nara_telemetry::HealthBudget>,
) -> Result<ResolvedLimits, BudgetError> {
    let defaults = manifest
        .and_then(|manifest| manifest.verify.as_ref())
        .and_then(|verify| verify.budget.clone())
        .unwrap_or_default();
    defaults
        .validate()
        .map_err(|err| BudgetError::ConfigInvalid(err.to_string()))?;
    let file = path.map(read_limits).transpose()?.unwrap_or_default();
    let limits = defaults
        .try_override_with(&file)
        .map_err(|err| BudgetError::ConfigInvalid(err.to_string()))?;
    let mut metrics = match options {
        Some(options) => limits
            .try_override_with(&options.limits)
            .map_err(|err| BudgetError::ConfigInvalid(err.to_string()))?,
        None => limits,
    };
    let mut health = metrics.health.take().map(health_limits);
    if let Some(h) = overrides {
        h.validate()
            .map_err(|e| BudgetError::ConfigInvalid(e.into()))?;
        health = Some(health.unwrap_or_default().merge(&h));
    }
    Ok(ResolvedLimits { metrics, health })
}

#[test]
fn health_budget_layers_are_independent_across_all_formats() {
    use nara_telemetry::HealthBudget;
    let manifest:ProjectManifest=toml::from_str("[project]\nname='Test'\nversion='1'\n[verify.budget.health]\nmax_audio_underruns=1\nmax_io_queued=8").unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        (
            "limits.json",
            r#"{"health":{"max_device_losses":0,"max_io_queued":5}}"#,
        ),
        (
            "limits.toml",
            "[health]\nmax_device_losses=0\nmax_io_queued=5",
        ),
        (
            "limits.ron",
            "(health:(max_device_losses:0,max_io_queued:5))",
        ),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, source).unwrap();
        for max_io_queued in [None, Some(4)] {
            let h = resolve_limits(
                Some(&manifest),
                Some(&path),
                None,
                Some(HealthBudget {
                    max_io_queued,
                    ..Default::default()
                }),
            )
            .unwrap()
            .health
            .unwrap();
            assert_eq!(h.max_audio_underruns, Some(1));
            assert_eq!(h.max_device_losses, Some(0));
            assert_eq!(h.max_io_queued, max_io_queued.or(Some(5)));
        }
    }
}

#[test]
fn health_options_are_shared_and_perf_only_fields_stay_scoped() {
    use super::VerifySuite;
    for suite in [
        VerifySuite::Budget,
        VerifySuite::Perf,
        VerifySuite::All,
        VerifySuite::Static,
        VerifySuite::Gameplay,
    ] {
        let mut options = VerifyOptions {
            suite,
            budget: Some(Default::default()),
            ..Default::default()
        };
        options.budgets.health = Some(Default::default());
        assert_eq!(
            options.validate().is_ok(),
            matches!(
                suite,
                VerifySuite::Budget | VerifySuite::Perf | VerifySuite::All
            )
        );
        options.budgets.max_draw_calls = Some(1);
        assert_eq!(
            options.validate().is_ok(),
            matches!(suite, VerifySuite::Perf | VerifySuite::All)
        );
    }
}

#[test]
fn invalid_health_is_rejected_in_both_reports_and_traces() {
    use serde_json::json;
    for health in [
        json!({"drs_scale_bps":{"measured":65535}}),
        json!({"drs_scale_bps":{"measured":0}}),
        json!({"frames_in_flight":{"measured":2},"frame_limit":{"measured":0}}),
    ] {
        let sample = json!({"health":health});
        let trace = json!({"traceEvents":[{"ph":"C","cat":"budget","name":"nara.runtime_budget","ts":0,"pid":1,"tid":1,"args":sample}]});
        for input in [sample, trace] {
            let err = BudgetEvidence::parse(serde_json::to_vec(&input).unwrap())
                .err()
                .unwrap();
            assert!(err.to_string().contains("must be"), "{err}");
        }
    }
}

#[test]
fn invalid_budget_layers_fail_even_if_a_later_override_is_valid() {
    let mut options = BudgetOptions::default();
    options.limits.min_gpu_coverage_bps = Some(10001);
    assert!(matches!(
        resolve_limits(None, None, Some(&options), None),
        Err(BudgetError::ConfigInvalid(_))
    ));
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("budget.json");
    std::fs::write(&file, r#"{"min_gpu_coverage_bps":10001}"#).unwrap();
    options.limits.min_gpu_coverage_bps = Some(8000);
    assert!(matches!(
        resolve_limits(None, Some(&file), Some(&options), None),
        Err(BudgetError::ConfigInvalid(_))
    ));
}

fn validate_runtime_limits(limits: &BudgetLimits, has_health: bool) -> Result<(), BudgetError> {
    for (name, value, scale) in [
        ("max_vram_mb", limits.max_vram_mb, 1048576.),
        ("max_frame_p95_ms", limits.max_frame_p95_ms, 1e6),
    ] {
        if value.is_some_and(|v| !(0.0..u64::MAX as f64).contains(&(v * scale))) {
            return Err(BudgetError::ConfigInvalid(format!(
                "{name} must fit a finite nonnegative u64 after scaling"
            )));
        }
    }
    if limits.min_gpu_coverage_bps.is_some_and(|n| n > 10000) {
        return Err(BudgetError::ConfigInvalid(
            "min_gpu_coverage_bps must be at most 10000".into(),
        ));
    }
    if !has_health
        && limits.max_vram_mb.is_none()
        && limits.max_steady_gpu_allocs.is_none()
        && limits.max_frame_p95_ms.is_none()
        && limits.max_entities.is_none()
        && limits.max_resident_assets.is_none()
        && limits.max_hitches.is_none()
        && limits.min_gpu_coverage_bps.is_none()
    {
        return Err(BudgetError::NoLimits);
    }
    Ok(())
}

fn read_limits(path: &Path) -> Result<BudgetLimits, BudgetError> {
    let source = read_limited(path, MAX_CONFIG_BYTES).map_err(BudgetError::ConfigRead)?;
    let invalid = BudgetError::ConfigInvalid;
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("ron") => {
            let source =
                std::str::from_utf8(&source).map_err(|error| invalid(error.to_string()))?;
            nara_asset::parse_authoring_ron(&format!("#![enable(implicit_some)]\n{source}"))
                .map_err(|error| invalid(error.to_string()))
        }
        Some(extension) if extension.eq_ignore_ascii_case("toml") => {
            let source =
                std::str::from_utf8(&source).map_err(|error| invalid(error.to_string()))?;
            toml::from_str(source).map_err(|error| invalid(error.to_string()))
        }
        Some(extension) if extension.eq_ignore_ascii_case("json") => {
            serde_json::from_slice::<JsonObject<_>>(&source)
                .map(|object| object.0)
                .map_err(|error| invalid(error.to_string()))
        }
        _ => Err(invalid(
            "expected a .ron, .toml or .json budget file".into(),
        )),
    }
}

fn run_probe(
    project: &Path,
    helper: &Path,
    scene: Option<AssetId>,
    strict: bool,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) -> Result<Vec<u8>, BudgetError> {
    let project = path::absolute(project).map_err(BudgetError::HelperIo)?;
    let mut arguments: Vec<OsString> = vec!["budget".into(), "--json".into()];
    if strict {
        arguments.push("--strict".into());
    }
    if let Some(scene) = scene {
        arguments.extend(["--scene".into(), scene.to_string().into()]);
    }

    let capture = capture_stdout_with_timeout(
        &project,
        helper,
        &arguments,
        MAX_REPORT_BYTES,
        PROBE_TIMEOUT,
        &mut *stop,
        output,
    );
    if stop() {
        return Err(BudgetError::Interrupted);
    }
    let (status, bytes) = capture.map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            BudgetError::HelperTimeout
        } else {
            BudgetError::HelperIo(error)
        }
    })?;
    if !status.success() {
        #[derive(Deserialize)]
        struct FailureReport {
            schema_version: u32,
            ok: bool,
            diagnostics: Vec<Diagnostic>,
            failure_kind: Option<FailureKind>,
            snapshots: Option<serde::de::IgnoredAny>,
        }
        let failed = serde_json::from_slice::<FailureReport>(&bytes)
            .ok()
            .filter(|report| report.schema_version == 1 && !report.ok);
        let domain = status.code() == Some(1)
            && failed
                .as_ref()
                .is_some_and(|report| report.failure_kind == Some(FailureKind::Domain));
        if domain
            && failed
                .as_ref()
                .is_some_and(|report| report.snapshots.is_some())
        {
            return Ok(bytes);
        }
        let detail = failed
            .and_then(|report| report.diagnostics.into_iter().next())
            .map_or_else(String::new, |entry| format!(": {}", entry.message));
        if domain {
            return Err(BudgetError::CaptureFailed { detail });
        }
        return Err(BudgetError::HelperFailed { status, detail });
    }
    Ok(bytes)
}

impl BudgetReport {
    /// Evaluate a typed capture before projecting legacy CLI units and diagnostics.
    pub fn evaluate_capture(
        capture: &nara_telemetry::PerfCapture,
        spec: &nara_telemetry::PerfBudgetSpec,
    ) -> nara_telemetry::PerfBudgetReport {
        nara_telemetry::evaluate_budget(capture, spec)
    }
}
fn evaluate(evidence: &mut BudgetEvidence, limits: &BudgetLimits) -> BudgetReport {
    use nara_telemetry::{Aggregation::*, PerfMetric::*, *};
    let samples = &mut evidence.samples;
    let frame_sample_count = samples.frame_times_ns.len();
    let mut frames = std::mem::take(&mut samples.frames);
    // A trace can supply CPU intervals without budget counter events.
    if frames.is_empty() {
        frames.resize_with(frame_sample_count, FrameSample::default);
    }
    if frames.len() == frame_sample_count {
        for (i, (frame, time)) in frames.iter_mut().zip(&samples.frame_times_ns).enumerate() {
            frame.key.sequence = i as u64 + 1;
            frame.cpu_work_ns = Measurement::Measured(*time);
        }
    }
    let capture = PerfCapture {
        frames,
        ..Default::default()
    };
    let mut spec = PerfBudgetSpec {
        max_hitches: limits.max_hitches,
        hitch_limits_ns: limits.hitch_limits_ns,
        min_gpu_coverage_bps: limits.min_gpu_coverage_bps.unwrap_or_default(),
        ..Default::default()
    };
    let independent_cpu = frame_sample_count != 0 && frame_sample_count != capture.frames.len();
    let mut names = Vec::new();
    for (metric, name, limit, scale) in [
        (
            AllocatorReserved,
            "vram_mb",
            limits.max_vram_mb.map(BudgetValue::Number),
            1048576.,
        ),
        (
            Allocations,
            "steady_gpu_allocs",
            limits.max_steady_gpu_allocs.map(BudgetValue::Count),
            1.,
        ),
        (
            CpuWork,
            "frame_p95_ms",
            limits.max_frame_p95_ms.map(BudgetValue::Number),
            1e6,
        ),
        (
            Entities,
            "entities",
            limits.max_entities.map(BudgetValue::Count),
            1.,
        ),
        (
            ResidentAssets,
            "resident_assets",
            limits.max_resident_assets.map(BudgetValue::Count),
            1.,
        ),
    ] {
        if let Some(limit) = limit {
            names.push((name, limit, scale));
            spec.limits.push(MetricLimit {
                metric,
                aggregation: if metric == CpuWork { P95 } else { Peak },
                maximum: match limit {
                    BudgetValue::Number(x) => {
                        // Validation rejects non-finite and out-of-range scaled limits.
                        let n = (x * scale).floor() as u64;
                        if n as f64 / scale > x {
                            n.saturating_sub(1)
                        } else {
                            n
                        }
                    }
                    BudgetValue::Count(x) => x,
                },
            });
        }
    }
    // Unpaired trace spans are an independent CPU population. Never duplicate a
    // counter or infer GPU coverage or a cross-domain hitch from unmatched spans.
    let cpu = independent_cpu
        .then(|| spec.limits.iter().position(|l| l.metric == CpuWork))
        .flatten();
    let cpu_limit = cpu.map(|i| (i, spec.limits.remove(i)));
    let mut canonical = BudgetReport::evaluate_capture(&capture, &spec);
    if let Some((i, limit)) = cpu_limit {
        samples.frame_times_ns.sort_unstable();
        let observed = percentile(&samples.frame_times_ns, 95);
        let verdict = if observed.is_some_and(|n| n > limit.maximum) {
            if canonical.verdict == BudgetVerdict::Passed {
                canonical.verdict = BudgetVerdict::Exceeded;
            }
            BudgetVerdict::Exceeded
        } else {
            BudgetVerdict::Passed
        };
        canonical.checks.insert(
            i,
            nara_telemetry::BudgetCheck {
                limit,
                observed,
                verdict,
            },
        );
    }
    let checks = canonical
        .checks
        .iter()
        .zip(names)
        .map(|(check, (metric, limit, scale))| self::BudgetCheck {
            metric,
            limit,
            valid_samples: None,
            health_outcome: None,
            ok: check.verdict == BudgetVerdict::Passed,
            observed: check.observed.map(|v| match limit {
                BudgetValue::Number(_) => BudgetValue::Number(v as f64 / scale),
                BudgetValue::Count(_) => BudgetValue::Count(v),
            }),
        })
        .collect::<Vec<_>>();
    BudgetReport {
        ok: diagnostics_ok(&evidence.diagnostics) && canonical.verdict == BudgetVerdict::Passed,
        verdict: canonical.verdict,
        gpu_coverage_bps: canonical.gpu_coverage_bps,
        hitches: canonical.hitches,
        snapshot_count: samples.count,
        health_sample_count: None,
        frame_sample_count,
        checks,
        capture: evidence.capture.take(),
    }
}
