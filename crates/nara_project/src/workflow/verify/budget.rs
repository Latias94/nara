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

use nara_core::AssetId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    BudgetLimits,
    play::{ProjectTrust, capture_stdout_with_timeout},
    workflow::{ProjectCheckError, read_manifest_config},
};

pub use evidence::BudgetSnapshot;
use evidence::{BudgetEvidence, JsonObject};
use files::{TraceDestination, read_limited};

use super::{Diagnostic, OutputLine, VerifyOptions, VerifyReport};

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_REPORT_BYTES: usize = 64 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Default, PartialEq)]
pub struct BudgetOptions {
    /// Per-metric overrides of the budget file and `nara.toml` values.
    pub limits: BudgetLimits,
    /// A JSON object or a RON struct with the same field names as `[verify.budget]`.
    pub config_file: Option<PathBuf>,
    /// A JSON [`BudgetSnapshot`], snapshot series, or Chrome Trace with budget samples.
    /// Accepts at most 64 MiB, 100,000 snapshots, and 200,001 trace events.
    /// When omitted, `VerifyOptions::helper` supplies the report via stdout and must be trusted.
    /// The helper runs in the project directory with `--budget --json` and optional `--scene`.
    pub report_file: Option<PathBuf>,
    /// Destination for the capture with a budget summary counter appended.
    /// The annotated trace must fit the same byte and event limits as an input report.
    pub trace_out: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct BudgetReport {
    pub ok: bool,
    pub snapshot_count: usize,
    pub frame_sample_count: usize,
    pub checks: Vec<BudgetCheck>,
}

#[derive(Debug, Serialize)]
pub struct BudgetCheck {
    pub metric: &'static str,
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
enum BudgetError {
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
    #[error("runtime budget verification requires --budget-report or --trusted --helper")]
    SourceMissing,
    #[error("Pass --trusted to run the budget probe supplied via --helper.")]
    HelperUntrusted,
    #[error("could not run budget probe: {0}")]
    HelperIo(#[source] io::Error),
    #[error("budget probe exited with {status}{detail}")]
    HelperFailed { status: ExitStatus, detail: String },
    #[error("budget probe exceeded its {} second time limit", PROBE_TIMEOUT.as_secs())]
    HelperTimeout,
    #[error("Verification was interrupted")]
    Interrupted,
    #[error("could not write budget trace: {0}")]
    TraceWrite(#[source] io::Error),
}

impl BudgetError {
    fn diagnostic(&self, path: Option<&Path>) -> Diagnostic {
        let code = match self {
            Self::ConfigRead(_) => "nara.verify.budget_config_read",
            Self::ConfigInvalid(_) => "nara.verify.budget_config_invalid",
            Self::NoLimits => "nara.verify.budget_limits_missing",
            Self::ReportRead(_) => "nara.verify.budget_report_read",
            Self::ReportInvalid(_) => "nara.verify.budget_report_invalid",
            Self::TraceInvalid(_) => "nara.verify.budget_trace_invalid",
            Self::SourceMissing => "nara.verify.budget_source_missing",
            Self::HelperUntrusted => "nara.verify.helper_untrusted",
            Self::HelperIo(_) => "nara.verify.budget_helper_io",
            Self::HelperFailed { .. } => "nara.verify.budget_helper_failed",
            Self::HelperTimeout => "nara.verify.budget_helper_timeout",
            Self::Interrupted => "nara.verify.interrupted",
            Self::TraceWrite(_) => "nara.verify.budget_trace_write",
        };
        let mut diagnostic = Diagnostic::error(code, "verify", self.to_string());
        diagnostic.path = path.map(|path| path.to_string_lossy().into_owned());
        diagnostic
    }
}

pub(super) fn prepare_trace(
    project: &Path,
    options: &VerifyOptions,
    replay_log: Option<&Path>,
) -> io::Result<Option<TraceDestination>> {
    let Some(budget) = &options.budget else {
        return Ok(None);
    };
    let manifest = project.join("nara.toml");
    let archive = project.join(".nara/game.npak");
    budget
        .trace_out
        .as_deref()
        .map(|path| {
            TraceDestination::open(
                path,
                &archive,
                [
                    Some(manifest.as_path()),
                    budget.config_file.as_deref(),
                    budget.report_file.as_deref(),
                    options.helper.as_deref(),
                    replay_log,
                ]
                .into_iter()
                .flatten(),
            )
        })
        .transpose()
}

pub(super) fn run(
    project: &Path,
    options: &VerifyOptions,
    trace: io::Result<Option<TraceDestination>>,
    report: &mut VerifyReport,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) {
    let Some(budget) = &options.budget else {
        return;
    };
    let manifest = match read_manifest_config(project) {
        Ok(manifest) => Some(manifest),
        Err(ProjectCheckError::Read { source, .. })
            if budget.report_file.is_some()
                && source.kind() == io::ErrorKind::NotFound
                && project.is_dir() =>
        {
            None
        }
        Err(error) => {
            report.tool_failure(Diagnostic::from(&error));
            return;
        }
    };
    let defaults = manifest
        .as_ref()
        .and_then(|manifest| manifest.verify.as_ref())
        .and_then(|verify| verify.budget.clone())
        .unwrap_or_default();
    let limits = match resolve_limits(defaults, budget) {
        Ok(limits) => limits,
        Err(error) => {
            report.tool_failure(error.diagnostic(budget.config_file.as_deref()));
            return;
        }
    };
    let trace = match trace {
        Ok(trace) => trace,
        Err(error) => {
            report.tool_failure(
                BudgetError::TraceWrite(error).diagnostic(budget.trace_out.as_deref()),
            );
            return;
        }
    };
    let scene = if let Some(manifest) = &manifest
        && budget.report_file.is_none()
        && options.helper.is_some()
        && options.trust == ProjectTrust::Trusted
    {
        let mut diagnostics = Vec::new();
        let selection = crate::workflow::inspect::resolve_shot_scene(
            project,
            manifest,
            options.scene.as_deref(),
            &mut diagnostics,
        );
        let valid = crate::workflow::diagnostics::diagnostics_ok(&diagnostics);
        report.diagnostics.extend(diagnostics);
        match selection {
            Ok(scene) if valid => Some(scene),
            Ok(_) => {
                report.tool_error = true;
                return;
            }
            Err(error) => {
                report.tool_error = true;
                report.diagnostics.extend_from_slice(error.diagnostics());
                return;
            }
        }
    } else {
        None
    };
    let mut evidence = match load_evidence(project, budget, options, scene, stop, output) {
        Ok(evidence) => evidence,
        Err(error) => {
            let path = if matches!(error, BudgetError::Interrupted) {
                None
            } else {
                budget.report_file.as_deref().or(options.helper.as_deref())
            };
            report.tool_failure(error.diagnostic(path));
            return;
        }
    };
    report.diagnostics.append(&mut evidence.diagnostics);
    let result = evaluate(&mut evidence, &limits);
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
        report.tool_error |= check.observed.is_none();
        report.diagnostics.push(diagnostic);
    }
    if let Some(trace) = trace
        && let Err(error) = trace.write(|file| evidence.write_trace(file, &result), stop)
    {
        let path = budget
            .trace_out
            .as_deref()
            .filter(|_| !matches!(error, BudgetError::Interrupted));
        report.tool_failure(error.diagnostic(path));
    }
    report.budget = Some(result);
}

impl BudgetLimits {
    fn override_with(&self, overrides: &Self) -> Self {
        Self {
            max_vram_mb: overrides.max_vram_mb.or(self.max_vram_mb),
            max_steady_gpu_allocs: overrides
                .max_steady_gpu_allocs
                .or(self.max_steady_gpu_allocs),
            max_frame_p95_ms: overrides.max_frame_p95_ms.or(self.max_frame_p95_ms),
            max_entities: overrides.max_entities.or(self.max_entities),
            max_resident_assets: overrides.max_resident_assets.or(self.max_resident_assets),
        }
    }
}

fn resolve_limits(
    defaults: BudgetLimits,
    options: &BudgetOptions,
) -> Result<BudgetLimits, BudgetError> {
    let limits = match &options.config_file {
        Some(path) => defaults.override_with(&read_limits(path)?),
        None => defaults,
    };
    let limits = limits.override_with(&options.limits);
    for (name, value) in [
        ("max_vram_mb", limits.max_vram_mb),
        ("max_frame_p95_ms", limits.max_frame_p95_ms),
    ] {
        if value.is_some_and(|value| !value.is_finite() || value < 0.0) {
            return Err(BudgetError::ConfigInvalid(format!(
                "{name} must be finite and nonnegative"
            )));
        }
    }
    if limits == BudgetLimits::default() {
        return Err(BudgetError::NoLimits);
    }
    Ok(limits)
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
        Some(extension) if extension.eq_ignore_ascii_case("json") => {
            serde_json::from_slice::<JsonObject<_>>(&source)
                .map(|object| object.0)
                .map_err(|error| invalid(error.to_string()))
        }
        _ => Err(invalid("expected a .ron or .json budget file".into())),
    }
}

fn load_evidence(
    project: &Path,
    budget: &BudgetOptions,
    options: &VerifyOptions,
    scene: Option<AssetId>,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) -> Result<BudgetEvidence, BudgetError> {
    let bytes = if let Some(path) = &budget.report_file {
        read_limited(path, MAX_REPORT_BYTES).map_err(BudgetError::ReportRead)?
    } else {
        run_probe(project, options, scene, stop, output)?
    };
    BudgetEvidence::parse(bytes)
}

fn run_probe(
    project: &Path,
    options: &VerifyOptions,
    scene: Option<AssetId>,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) -> Result<Vec<u8>, BudgetError> {
    let helper = options
        .helper
        .as_deref()
        .ok_or(BudgetError::SourceMissing)?;
    if options.trust != ProjectTrust::Trusted {
        return Err(BudgetError::HelperUntrusted);
    }
    let helper = helper.canonicalize().map_err(BudgetError::HelperIo)?;
    let project = path::absolute(project).map_err(BudgetError::HelperIo)?;
    let mut arguments: Vec<OsString> = vec!["--budget".into(), "--json".into()];
    if let Some(scene) = scene {
        arguments.extend(["--scene".into(), scene.to_string().into()]);
    }

    let capture = capture_stdout_with_timeout(
        &project,
        &helper,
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
        }
        let detail = serde_json::from_slice::<FailureReport>(&bytes)
            .ok()
            .filter(|report| report.schema_version == 1 && !report.ok)
            .and_then(|report| report.diagnostics.into_iter().next())
            .map_or_else(String::new, |entry| format!(": {}", entry.message));
        return Err(BudgetError::HelperFailed { status, detail });
    }
    Ok(bytes)
}

fn evaluate(evidence: &mut BudgetEvidence, limits: &BudgetLimits) -> BudgetReport {
    let mut checks = Vec::with_capacity(5);
    let samples = &mut evidence.samples;
    let frame_times = &mut samples.frame_times;
    let frame_sample_count = frame_times.len();
    frame_times.sort_unstable_by(f64::total_cmp);
    let p95 = if frame_sample_count == 0 {
        None
    } else {
        // ceil(0.95 * n) == n - floor(n / 20).
        Some(frame_times[frame_sample_count - frame_sample_count / 20 - 1])
    };
    let vram_mb = samples.vram_bytes.map(|bytes| bytes as f64 / 1_048_576.0);
    add_check(&mut checks, "vram_mb", vram_mb, limits.max_vram_mb);
    add_check(
        &mut checks,
        "steady_gpu_allocs",
        samples.gpu_allocs,
        limits.max_steady_gpu_allocs,
    );
    add_check(&mut checks, "frame_p95_ms", p95, limits.max_frame_p95_ms);
    add_check(
        &mut checks,
        "entities",
        samples.entities,
        limits.max_entities,
    );
    add_check(
        &mut checks,
        "resident_assets",
        samples.resident_assets,
        limits.max_resident_assets,
    );
    BudgetReport {
        ok: checks.iter().all(|check| check.ok),
        snapshot_count: samples.count,
        frame_sample_count,
        checks,
    }
}

fn add_check<T: Copy + PartialOrd + Into<BudgetValue>>(
    checks: &mut Vec<BudgetCheck>,
    metric: &'static str,
    observed: Option<T>,
    limit: Option<T>,
) {
    if let Some(limit) = limit {
        checks.push(BudgetCheck {
            metric,
            observed: observed.map(Into::into),
            limit: limit.into(),
            ok: observed.is_some_and(|observed| observed <= limit),
        });
    }
}
