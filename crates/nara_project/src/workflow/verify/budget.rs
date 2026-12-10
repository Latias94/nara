//! Runtime budget verification over captured data or a trusted project probe.

mod evidence;

use std::{
    ffi::OsString,
    fmt, fs,
    io::{self, Read as _},
    path::{self, Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};

use serde::Serialize;
use thiserror::Error;

use crate::{
    BudgetLimits,
    play::{ProjectTrust, capture_stdout_with_timeout},
    workflow::{ProjectCheckError, read_project_manifest},
};

use evidence::BudgetEvidence;
pub use evidence::BudgetSnapshot;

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
    /// When omitted, `VerifyOptions::helper` supplies the report via stdout and must be trusted.
    /// The helper runs in the project directory with `--budget --json` and optional `--scene`.
    pub report_file: Option<PathBuf>,
    /// Destination for the capture with a budget summary counter appended.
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
    #[error("budget probe exited with {0}")]
    HelperFailed(ExitStatus),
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
            Self::HelperIo(_) | Self::HelperFailed(_) => "nara.verify.budget_helper_failed",
            Self::HelperTimeout => "nara.verify.budget_helper_timeout",
            Self::Interrupted => "nara.verify.interrupted",
            Self::TraceWrite(_) => "nara.verify.budget_trace_write",
        };
        let mut diagnostic = Diagnostic::error(code, "verify", self.to_string());
        diagnostic.path = path.map(|path| path.to_string_lossy().into_owned());
        diagnostic
    }
}

pub(super) fn run(
    project: &Path,
    options: &VerifyOptions,
    report: &mut VerifyReport,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) {
    let Some(budget) = &options.budget else {
        return;
    };
    let defaults = match read_project_manifest(project) {
        Ok(manifest) => manifest.verify.and_then(|verify| verify.budget),
        Err(ProjectCheckError::Read { source, .. })
            if budget.report_file.is_some() && source.kind() == io::ErrorKind::NotFound =>
        {
            None
        }
        Err(error) => {
            report.tool_failure(Diagnostic::from(&error));
            return;
        }
    };
    let limits = match resolve_limits(defaults.unwrap_or_default(), budget) {
        Ok(limits) => limits,
        Err(error) => {
            report.tool_failure(error.diagnostic(budget.config_file.as_deref()));
            return;
        }
    };
    if let Some(path) = &budget.trace_out
        && let Err(error) = validate_trace_destination(project, options, budget, path)
    {
        report.tool_failure(BudgetError::TraceWrite(error).diagnostic(Some(path)));
        return;
    }
    let source_path = budget.report_file.as_deref().or(options.helper.as_deref());
    let evidence = match load_evidence(project, budget, options, stop, output) {
        Ok(evidence) => evidence,
        Err(error) => {
            let path = if matches!(error, BudgetError::Interrupted) {
                None
            } else {
                source_path
            };
            report.tool_failure(error.diagnostic(path));
            return;
        }
    };
    let result = evaluate(&evidence, &limits);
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
    if let Some(path) = &budget.trace_out
        && !stop()
        && let Err(error) = evidence.write_trace(path, &result)
    {
        report.tool_failure(BudgetError::TraceWrite(error).diagnostic(Some(path)));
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
            serde_json::from_slice(&source).map_err(|error| invalid(error.to_string()))
        }
        _ => Err(invalid("expected a .ron or .json budget file".into())),
    }
}

fn read_limited(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("file exceeds {limit} bytes"),
        ));
    }
    Ok(bytes)
}

fn validate_trace_destination(
    project: &Path,
    options: &VerifyOptions,
    budget: &BudgetOptions,
    destination: &Path,
) -> io::Result<()> {
    fn resolved(path: &Path) -> io::Result<PathBuf> {
        match path.canonicalize() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let path = path::absolute(path)?;
                let (Some(parent), Some(file)) = (path.parent(), path.file_name()) else {
                    return Err(error);
                };
                Ok(parent.canonicalize()?.join(file))
            }
            result => result,
        }
    }

    let manifest = project.join("nara.toml");
    let destination = resolved(destination)?;
    for input in [
        Some(manifest.as_path()),
        budget.config_file.as_deref(),
        budget.report_file.as_deref(),
        options.helper.as_deref(),
        options.replay_log.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(input_path) = resolved(input)
            && (destination == input_path
                || (cfg!(windows)
                    && destination
                        .as_os_str()
                        .eq_ignore_ascii_case(input_path.as_os_str())))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "trace output would replace verification input {}",
                    input.display()
                ),
            ));
        }
    }
    Ok(())
}

fn load_evidence(
    project: &Path,
    budget: &BudgetOptions,
    options: &VerifyOptions,
    stop: &mut impl FnMut() -> bool,
    output: &mut impl FnMut(OutputLine),
) -> Result<BudgetEvidence, BudgetError> {
    let bytes = if let Some(path) = &budget.report_file {
        read_limited(path, MAX_REPORT_BYTES).map_err(BudgetError::ReportRead)?
    } else {
        run_probe(project, options, stop, output)?
    };
    BudgetEvidence::parse(&bytes)
}

fn run_probe(
    project: &Path,
    options: &VerifyOptions,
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
    if let Some(scene) = &options.scene {
        arguments.extend(["--scene".into(), scene.into()]);
    }

    let mut interrupted = false;
    let capture = capture_stdout_with_timeout(
        &project,
        &helper,
        &arguments,
        MAX_REPORT_BYTES,
        PROBE_TIMEOUT,
        || {
            interrupted |= stop();
            interrupted
        },
        output,
    );
    if interrupted {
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
        return Err(BudgetError::HelperFailed(status));
    }
    Ok(bytes)
}

fn evaluate(evidence: &BudgetEvidence, limits: &BudgetLimits) -> BudgetReport {
    let mut checks = Vec::with_capacity(5);
    let mut frame_times = evidence.frame_times();
    let frame_sample_count = frame_times.len();
    frame_times.sort_unstable_by(f64::total_cmp);
    let p95 = if frame_sample_count == 0 {
        None
    } else {
        // ceil(0.95 * n) == n - floor(n / 20).
        Some(frame_times[frame_sample_count - frame_sample_count / 20 - 1])
    };
    let vram_mb = evidence
        .peak(|snapshot| snapshot.vram_bytes)
        .map(|bytes| bytes as f64 / 1_048_576.0);
    let allocs = evidence.peak(|snapshot| {
        snapshot
            .gpu_created_buffers?
            .checked_add(snapshot.gpu_created_textures?)
    });
    add_check(&mut checks, "vram_mb", vram_mb, limits.max_vram_mb);
    add_check(
        &mut checks,
        "steady_gpu_allocs",
        allocs,
        limits.max_steady_gpu_allocs,
    );
    add_check(&mut checks, "frame_p95_ms", p95, limits.max_frame_p95_ms);
    add_check(
        &mut checks,
        "entities",
        evidence.peak(|snapshot| snapshot.entity_count),
        limits.max_entities,
    );
    add_check(
        &mut checks,
        "resident_assets",
        evidence.peak(|snapshot| snapshot.resident_asset_count),
        limits.max_resident_assets,
    );
    BudgetReport {
        ok: checks.iter().all(|check| check.ok),
        snapshot_count: evidence.snapshots.len(),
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
