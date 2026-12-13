//! Read-only replay comparison and trusted execution of game-owned replay probes.

use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};

use nara_input::replay::{
    MAX_REPLAY_JSON_BYTES, NARA_REPLAY_LOG_ENV, NARA_REPLAY_REPORT_ENV,
    NARA_REPLAY_VERIFICATION_ENV, REPLAY_REPORT_SCHEMA_VERSION, ReplayDivergenceDetail,
    ReplayDivergenceKind, ReplayLog, ReplayVerificationReport, ReplayVerificationStatus,
    ReplayVerificationTier,
};
use serde::{Serialize, de::DeserializeOwned};

pub use nara_input::replay::{ReplayTolerancePolicy, ReplayVerification};

use super::{
    CargoPackage,
    diagnostics::{Diagnostic, DiagnosticSeverity, collect_build_diagnostics, diagnostics_ok},
};
use crate::play::{BuildEvent, BuildRequest, OutputLine, ProjectTrust, build_interruptible};

use nara_cook::{cargo::program_path, process::run_tool_with_env};

const MAX_JSON_BYTES: u64 = MAX_REPLAY_JSON_BYTES as u64;

#[derive(Debug, Serialize)]
pub struct ReplayOutcome {
    #[serde(flatten)]
    pub report: ReplayVerificationReport,
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    #[serde(skip)]
    pub interrupted: bool,
}

impl ReplayOutcome {
    fn from_report(report: ReplayVerificationReport, mut diagnostics: Vec<Diagnostic>) -> Self {
        use ReplayVerificationStatus as Status;
        let (code, message) = match report.status {
            Status::Matched => ("", ""),
            Status::Diverged => (
                "diverged",
                match report.divergence.as_ref().map(|entry| entry.kind) {
                    Some(ReplayDivergenceKind::CausalEvent) => {
                        "Causal event sequence or timing differs"
                    }
                    Some(ReplayDivergenceKind::Quantity) => {
                        "Physical quantity failed its tolerance policy"
                    }
                    Some(ReplayDivergenceKind::MissingSample) => {
                        "Tier 2 requires a structured sample on both logs"
                    }
                    Some(ReplayDivergenceKind::InsufficientObservation) => {
                        "Simulation digests differ and no quantities or causal events were compared"
                    }
                    Some(ReplayDivergenceKind::Input) => "Resolved input differs",
                    _ => "Simulation digest differs",
                },
            ),
            Status::TimeMismatch => (
                "time_mismatch",
                match report
                    .divergence
                    .as_ref()
                    .and_then(|entry| entry.detail.as_ref())
                {
                    Some(ReplayDivergenceDetail::EmptyFrames { .. }) => {
                        "Preceding empty display frames differ"
                    }
                    Some(ReplayDivergenceDetail::FrameGrouping { .. }) => {
                        "Display frame grouping differs"
                    }
                    _ => "Fixed tick or delta differs",
                },
            ),
            Status::LengthMismatch => ("length_mismatch", "Replay log lengths differ"),
            Status::InvalidLog => ("invalid_log", "Invalid replay log"),
            Status::InvalidSample => (
                "invalid_sample",
                "Simulation produced an invalid replay sample",
            ),
            Status::Exhausted => ("exhausted", "Playback continued past the end of the log"),
            Status::Incomplete => ("incomplete", "Playback ended before verifying all ticks"),
        };
        if !code.is_empty() {
            let message = report
                .divergence
                .as_ref()
                .and_then(|entry| entry.tick)
                .map_or_else(
                    || message.to_owned(),
                    |tick| format!("{message} at tick {tick}"),
                );
            diagnostics.push(Diagnostic::new(
                format!("nara.replay.{code}"),
                DiagnosticSeverity::Error,
                "replay",
                message,
            ));
        }
        if !report.metadata_mismatches.is_empty() {
            diagnostics.push(Diagnostic::new(
                "nara.replay.metadata_mismatch",
                DiagnosticSeverity::Warning,
                "replay",
                format!(
                    "Replay provenance differs in {}",
                    report.metadata_mismatches.join(", ")
                ),
            ));
        }
        let ok = diagnostics_ok(&diagnostics);
        Self {
            report,
            ok,
            diagnostics,
            interrupted: false,
        }
    }

    fn failed(
        status: ReplayVerificationStatus,
        tier: ReplayVerificationTier,
        expected: Option<&ReplayLog>,
        diagnostics: Vec<Diagnostic>,
        interrupted: bool,
    ) -> Self {
        Self {
            report: ReplayVerificationReport {
                schema_version: REPLAY_REPORT_SCHEMA_VERSION,
                tier,
                status,
                verified_ticks: 0,
                expected_tick_count: expected.map_or(0, |log| log.ticks().len()),
                actual_tick_count: 0,
                divergence: None,
                expected_metadata: expected
                    .map(|log| log.metadata().clone())
                    .unwrap_or_default(),
                actual_metadata: Default::default(),
                metadata_mismatches: Vec::new(),
            },
            ok: false,
            diagnostics,
            interrupted,
        }
    }
}

pub fn compare_logs(
    expected: &Path,
    actual: &Path,
    verification: &ReplayVerification,
) -> ReplayOutcome {
    let baseline = read_json::<ReplayLog>(expected);
    let observed = read_json::<ReplayLog>(actual);
    match (baseline, observed) {
        (Ok(baseline), Ok(observed)) => {
            ReplayOutcome::from_report(baseline.compare_with(&observed, verification), Vec::new())
        }
        (baseline, observed) => {
            let diagnostics = [
                (expected, baseline.as_ref().err()),
                (actual, observed.as_ref().err()),
            ]
            .into_iter()
            .filter_map(|(path, error)| Some(invalid_log(path, error?)))
            .collect();
            ReplayOutcome::failed(
                ReplayVerificationStatus::InvalidLog,
                verification.tier(),
                baseline.as_ref().ok(),
                diagnostics,
                false,
            )
        }
    }
}

#[derive(Debug, Default)]
pub struct ReplayRunOptions {
    pub binary: Option<String>,
    pub features: Vec<String>,
    pub release: bool,
    pub arguments: Vec<OsString>,
    pub verification: ReplayVerification,
    /// A prebuilt `wasm32-unknown-unknown` module exporting `nara_replay_run` via wasm-bindgen.
    pub wasm: Option<PathBuf>,
}

struct Baseline {
    bytes: Vec<u8>,
    log: ReplayLog,
}

impl Baseline {
    fn read(path: &Path) -> io::Result<Self> {
        let bytes = read_json_bytes(path)?;
        let log = decode_json(&bytes)?;
        Ok(Self { bytes, log })
    }
}

pub fn run_project(
    project: &Path,
    log_path: &Path,
    options: &ReplayRunOptions,
    trust: ProjectTrust,
    mut stop_requested: impl FnMut() -> bool,
    mut build_output: impl FnMut(BuildEvent),
    game_output: impl FnMut(OutputLine),
) -> ReplayOutcome {
    use ReplayVerificationStatus as Status;
    let tier = options.verification.tier();
    let mut diagnostics = Vec::new();
    let mut interrupted = false;
    let mut stop = || {
        interrupted = interrupted || stop_requested();
        interrupted
    };
    if trust != ProjectTrust::Trusted {
        diagnostics.push(Diagnostic::error(
            "nara.replay.untrusted_project",
            "replay",
            "Replay execution requires --trusted",
        ));
        return ReplayOutcome::failed(Status::Incomplete, tier, None, diagnostics, false);
    }
    let baseline = match Baseline::read(log_path) {
        Ok(baseline) => baseline,
        Err(error) => {
            return ReplayOutcome::failed(
                Status::InvalidLog,
                tier,
                None,
                vec![invalid_log(log_path, &error)],
                false,
            );
        }
    };
    let expected = &baseline.log;
    if expected.validate().is_err() {
        let report = ReplayVerificationReport::invalid_expected(expected, tier);
        let mut outcome = ReplayOutcome::from_report(report, diagnostics);
        outcome.diagnostics[0].path = Some(log_path.to_string_lossy().into_owned());
        return outcome;
    }
    let result = (|| -> Result<_, Box<Diagnostic>> {
        if stop() {
            return Err(cancelled().into());
        }
        if let Some(module) = &options.wasm {
            return run_wasm_probe(
                project,
                module,
                &baseline,
                &options.verification,
                &mut stop,
                game_output,
            );
        }
        let package = CargoPackage::read(project).map_err(|error| Diagnostic::from(&error))?;
        let binary = options
            .binary
            .as_deref()
            .unwrap_or_else(|| package.default_binary());
        let mut features: Vec<_> = package
            .required_features(binary)
            .iter()
            .chain(&options.features)
            .map(String::as_str)
            .collect();
        features.sort_unstable();
        features.dedup();
        let request = BuildRequest {
            features: &features,
            release: options.release,
            ..BuildRequest::new(project, package.name(), binary)
        };
        let executable = build_interruptible(&request, trust, &mut stop, |event| {
            if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                collect_build_diagnostics(diagnostic, &mut diagnostics);
            }
            build_output(event);
        })
        .map_err(|error| Diagnostic::from(&error))?;
        if stop() {
            return Err(cancelled().into());
        }
        run_probe(
            project,
            &executable,
            &baseline,
            &options.arguments,
            &options.verification,
            &mut stop,
            game_output,
        )
    })();
    match result {
        Ok((report, exit)) => {
            if abnormal_exit(report.status, exit) {
                diagnostics.push(Diagnostic::error(
                    "nara.replay.probe_failed",
                    "replay",
                    format!(
                        "Replay probe exited with {exit} after reporting {:?}",
                        report.status
                    ),
                ));
            }
            ReplayOutcome::from_report(report, diagnostics)
        }
        Err(error) => {
            let interrupted = stop();
            if interrupted && error.code != "nara.replay.interrupted" {
                diagnostics.push(cancelled());
            }
            diagnostics.insert(0, *error);
            ReplayOutcome::failed(
                Status::Incomplete,
                tier,
                Some(expected),
                diagnostics,
                interrupted,
            )
        }
    }
}

fn run_probe(
    project: &Path,
    executable: &Path,
    baseline: &Baseline,
    arguments: &[OsString],
    verification: &ReplayVerification,
    mut stop: impl FnMut() -> bool,
    output: impl FnMut(OutputLine),
) -> Result<(ReplayVerificationReport, ExitStatus), Box<Diagnostic>> {
    let io_error = |error: io::Error| {
        Diagnostic::error("nara.replay.probe_failed", "replay", error.to_string())
    };
    let exchange = private_exchange().map_err(io_error)?;
    let log = exchange.path().join("input.json");
    let report_path = exchange.path().join("report.json");
    create_input(&log)
        .and_then(|mut file| file.write_all(&baseline.bytes))
        .map_err(io_error)?;
    let rules =
        serde_json::to_string(verification).map_err(|error| io_error(io::Error::other(error)))?;
    let status = run_tool_with_env(
        project,
        executable,
        arguments,
        &[
            (NARA_REPLAY_LOG_ENV, log.as_os_str()),
            (NARA_REPLAY_REPORT_ENV, report_path.as_os_str()),
            (NARA_REPLAY_VERIFICATION_ENV, OsStr::new(&rules)),
        ],
        &mut stop,
        output,
    )
    .map_err(io_error)?;
    if stop() {
        return Err(cancelled().into());
    }
    let report: ReplayVerificationReport = read_json(&report_path).map_err(|error| {
        Diagnostic::error(
            "nara.replay.invalid_report",
            "replay",
            format!(
                "Probe exited with {status} and did not produce a valid replay report: {error}"
            ),
        )
    })?;
    if !valid_report(&report, &baseline.log, verification) {
        return Err(Diagnostic::error(
            "nara.replay.invalid_report",
            "replay",
            "Probe report is incompatible with the expected log or report schema",
        )
        .into());
    }
    Ok((report, status))
}

fn run_wasm_probe(
    project: &Path,
    module: &Path,
    baseline: &Baseline,
    verification: &ReplayVerification,
    mut stop: impl FnMut() -> bool,
    mut output: impl FnMut(OutputLine),
) -> Result<(ReplayVerificationReport, ExitStatus), Box<Diagnostic>> {
    let io_error = |error: io::Error| {
        Diagnostic::error(
            "nara.replay.wasm_runner_failed",
            "replay",
            error.to_string(),
        )
    };
    let node = program_path(OsStr::new("node")).map_err(io_error)?;
    let bindgen = program_path(OsStr::new("wasm-bindgen")).map_err(io_error)?;
    let directory = project.canonicalize().map_err(io_error)?;
    let module = open_exchange_input(module).map_err(io_error)?;
    let exchange = private_exchange().map_err(io_error)?;
    let script = exchange.path().join("runner.cjs");
    let bindings = exchange.path().join("guest.cjs");
    let input = exchange.path().join("input.json");
    let staged_module = exchange.path().join("input.wasm");
    let observed = exchange.path().join("observed.json");
    let copied = io::copy(
        &mut module.take(MAX_JSON_BYTES + 1),
        &mut create_input(&staged_module).map_err(io_error)?,
    )
    .map_err(io_error)?;
    if copied > MAX_JSON_BYTES {
        return Err(io_error(exchange_size_error()).into());
    }
    std::fs::write(&script, include_str!("replay/wasm_replay.cjs")).map_err(io_error)?;
    create_input(&input)
        .and_then(|mut file| file.write_all(&baseline.bytes))
        .map_err(io_error)?;
    let start = Instant::now();
    let mut run = |tool: &Path, arguments: &[OsString]| -> Result<ExitStatus, Box<Diagnostic>> {
        let mut expired = false;
        let status = run_tool_with_env(
            &directory,
            tool,
            arguments,
            &[],
            || {
                expired |= start.elapsed() >= Duration::from_secs(120);
                stop() || expired
            },
            &mut output,
        )
        .map_err(io_error)?;
        if stop() {
            return Err(cancelled().into());
        }
        if expired {
            return Err(io_error(io::Error::new(
                io::ErrorKind::TimedOut,
                "Wasm replay exceeded 120 seconds",
            ))
            .into());
        }
        if !status.success() {
            let tool = tool.file_stem().unwrap_or_default().to_string_lossy();
            return Err(io_error(io::Error::other(format!("{tool} exited with {status}"))).into());
        }
        Ok(status)
    };
    run(
        &bindgen,
        &[
            "--target".into(),
            "nodejs".into(),
            "--no-typescript".into(),
            "--out-name".into(),
            "guest".into(),
            "--out-dir".into(),
            exchange.path().as_os_str().to_owned(),
            staged_module.into_os_string(),
        ],
    )?;
    std::fs::rename(exchange.path().join("guest.js"), &bindings).map_err(io_error)?;
    let status = run(
        &node,
        &[
            script.into_os_string(),
            bindings.into_os_string(),
            input.into_os_string(),
            observed.clone().into_os_string(),
        ],
    )?;
    let actual = read_json::<ReplayLog>(&observed).map_err(|error| {
        Diagnostic::error("nara.replay.invalid_report", "replay", error.to_string())
            .at_path(observed.to_string_lossy())
    })?;
    Ok((
        baseline.log.compare_execution(&actual, verification),
        status,
    ))
}

fn abnormal_exit(status: ReplayVerificationStatus, exit: ExitStatus) -> bool {
    !exit.success() && (status == ReplayVerificationStatus::Matched || exit.code() != Some(1))
}

fn private_exchange() -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("nara-replay-");
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt};
        builder.permissions(Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn create_input(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn valid_report(
    report: &ReplayVerificationReport,
    expected: &ReplayLog,
    verification: &ReplayVerification,
) -> bool {
    let total = expected.ticks().len();
    let verified = report.verified_ticks;
    if report.schema_version != REPLAY_REPORT_SCHEMA_VERSION
        || report.tier != verification.tier()
        || report.expected_tick_count != total
        || &report.expected_metadata != expected.metadata()
        || report.metadata_mismatches != expected.metadata().mismatches(&report.actual_metadata)
        || verified > total
        || verified > report.actual_tick_count
        || report.actual_tick_count > ReplayLog::MAX_TICKS + 1
    {
        return false;
    }
    let Some(entry) = &report.divergence else {
        return report.status == ReplayVerificationStatus::Matched
            && verified == total
            && report.actual_tick_count == total
            && (matches!(verification, ReplayVerification::BitExact)
                || expected.compare_with(expected, verification).status
                    == ReplayVerificationStatus::Matched);
    };
    use ReplayDivergenceKind as Kind;
    if entry.kind.status() != report.status {
        return false;
    }
    let window = match verification {
        ReplayVerification::BitExact => 0,
        ReplayVerification::CrossIsaTolerance(policy) => policy.event_tick_window(),
    };
    let first = expected.ticks().first().map(|entry| entry.tick);
    let expected_index = entry
        .expected_tick
        .zip(first)
        .and_then(|(tick, first)| tick.checked_sub(first))
        .and_then(|index| usize::try_from(index).ok());
    let tick = expected_index.and_then(|index| expected.ticks().get(index));
    if tick.is_some() != entry.expected_tick.is_some()
        || entry.expected_delta_ns != tick.map(|tick| tick.delta.as_nanos())
        || !same_digest(
            entry.expected_digest.as_deref(),
            tick.map(|tick| digest_hex(tick.digest)).as_deref(),
        )
        || entry
            .actual_digest
            .as_ref()
            .is_some_and(|digest| !valid_digest(digest))
        || entry
            .actual_delta_ns
            .is_some_and(|ns| ns > Duration::MAX.as_nanos())
    {
        return false;
    }
    let next = expected.ticks().get(verified).map(|entry| entry.tick);
    let same_clock = entry.expected_tick == entry.actual_tick
        && entry.expected_delta_ns == entry.actual_delta_ns;
    let has_actual = report.actual_tick_count > verified && entry.actual_digest.is_some();
    let at_next = next.is_some() && entry.tick == next && entry.expected_tick == next;
    match entry.kind {
        Kind::CausalEvent => {
            let Some(ReplayDivergenceDetail::CausalEvent {
                expected_index,
                actual_index,
                expected: baseline,
                actual,
                tick_window,
            }) = &entry.detail
            else {
                return false;
            };
            let expected_event = tick
                .and_then(|tick| tick.sample.as_ref())
                .and_then(|sample| sample.events.get((*expected_index)? as usize));
            let anchor = entry
                .expected_tick
                .into_iter()
                .chain(entry.actual_tick)
                .min();
            *tick_window == window
                && expected_event == baseline.as_ref()
                && expected_index.is_some() == baseline.is_some()
                && actual_index.is_some() == actual.is_some()
                && (baseline != actual
                    || entry
                        .expected_tick
                        .zip(entry.actual_tick)
                        .is_some_and(|(first, second)| first.abs_diff(second) > u64::from(window)))
                && anchor == entry.tick
                && entry.tick == next
                && report.actual_tick_count > verified
                && (window > 0 || same_clock && has_actual)
        }
        Kind::Quantity => {
            let ReplayVerification::CrossIsaTolerance(policy) = verification else {
                return false;
            };
            match &entry.detail {
                Some(
                    detail @ ReplayDivergenceDetail::Quantity {
                        name,
                        expected: quantity,
                        ..
                    },
                ) => {
                    at_next
                        && same_clock
                        && has_actual
                        && tick
                            .and_then(|tick| tick.sample.as_ref())
                            .is_some_and(|sample| {
                                sample
                                    .quantities
                                    .iter()
                                    .find(|quantity| &quantity.name == name)
                                    == quantity.as_ref()
                            })
                        && detail.matches_quantity_difference(policy)
                }
                Some(ReplayDivergenceDetail::RequiredQuantity { .. }) => {
                    verified == total
                        && report.actual_tick_count == total
                        && expected
                            .compare_with(expected, verification)
                            .divergence
                            .as_ref()
                            == Some(entry)
                }
                _ => false,
            }
        }
        Kind::MissingSample => {
            report.tier == ReplayVerificationTier::CrossIsaTolerance
                && at_next
                && same_clock
                && has_actual
                && matches!(entry.detail, Some(ReplayDivergenceDetail::MissingSample { expected_present, actual_present })
                    if expected_present == tick.is_some_and(|tick| tick.sample.is_some())
                        && !(expected_present && actual_present))
        }
        Kind::InvalidSample => {
            at_next
                && same_clock
                && entry.actual_digest.is_none()
                && report.actual_tick_count == verified + 1
                && matches!(&entry.detail, Some(ReplayDivergenceDetail::InvalidSample { reason }) if !reason.is_empty())
        }
        Kind::InvalidLog => {
            entry.detail.is_none()
                && verified == 0
                && entry.expected_tick.is_none()
                && entry.actual_tick.is_none()
        }
        Kind::Delta if entry.detail.is_some() => {
            let Some(tick) = tick.filter(|_| at_next && same_clock && has_actual) else {
                return false;
            };
            match &entry.detail {
                Some(ReplayDivergenceDetail::FrameGrouping {
                    expected_continuation,
                    actual_continuation,
                }) => {
                    *expected_continuation == tick.same_frame_continuation
                        && expected_continuation != actual_continuation
                        && (!actual_continuation || tick.tick > 1)
                }
                Some(ReplayDivergenceDetail::EmptyFrames {
                    index,
                    expected_count,
                    actual_count,
                    expected,
                    actual,
                }) => {
                    !tick.same_frame_continuation
                        && *expected_count == tick.preceding_empty_frames.len()
                        && *actual_count <= ReplayLog::MAX_EMPTY_FRAMES
                        && index <= expected_count.min(actual_count)
                        && *expected == tick.preceding_empty_frames.get(*index).copied()
                        && actual.is_some() == (index < actual_count)
                        && expected != actual
                }
                _ => false,
            }
        }
        _ if entry.detail.is_some() => false,
        Kind::Exhausted => {
            next.is_none()
                && entry.expected_tick.is_none()
                && entry.actual_tick.is_some()
                && entry.tick == entry.actual_tick
                && entry.actual_digest.is_none()
                && entry.actual_delta_ns.is_none()
                && report.actual_tick_count == verified + 1
        }
        Kind::Length => {
            report.actual_tick_count != total
                && verified == total.min(report.actual_tick_count)
                && entry.expected_tick == next
                && entry.tick == entry.expected_tick.or(entry.actual_tick)
        }
        _ if !at_next => false,
        Kind::Digest => {
            report.tier == ReplayVerificationTier::BitExact
                && same_clock
                && has_actual
                && !same_digest(
                    entry.actual_digest.as_deref(),
                    entry.expected_digest.as_deref(),
                )
        }
        Kind::InsufficientObservation => {
            let ReplayVerification::CrossIsaTolerance(policy) = verification else {
                return false;
            };
            !policy.allows_empty_observations()
                && same_clock
                && has_actual
                && report.actual_tick_count == total
                && !same_digest(
                    entry.actual_digest.as_deref(),
                    entry.expected_digest.as_deref(),
                )
                && expected.ticks().iter().all(|tick| {
                    tick.sample.as_ref().is_some_and(|sample| {
                        sample.quantities.is_empty() && sample.events.is_empty()
                    })
                })
                && expected.compare_with(expected, verification).status
                    == ReplayVerificationStatus::Matched
        }
        // A native report does not carry the resolved input snapshots used for this check.
        Kind::Input => false,
        Kind::Tick => {
            report.actual_tick_count > verified
                && entry.actual_tick.is_some()
                && entry.actual_tick != next
                && entry.actual_delta_ns.is_some()
        }
        Kind::Delta => {
            report.actual_tick_count > verified
                && entry.actual_tick == next
                && entry.actual_delta_ns.is_some()
                && entry.actual_delta_ns != entry.expected_delta_ns
        }
        Kind::Incomplete => {
            report.actual_tick_count == verified
                && entry.actual_tick.is_none()
                && entry.actual_digest.is_none()
                && entry.actual_delta_ns.is_none()
        }
    }
}

fn digest_hex(digest: [u8; 32]) -> String {
    use std::fmt::Write as _;
    digest
        .into_iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("writing to a string succeeds");
            hex
        })
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn same_digest(first: Option<&str>, second: Option<&str>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => first.eq_ignore_ascii_case(second),
        (None, None) => true,
        _ => false,
    }
}

fn cancelled() -> Diagnostic {
    Diagnostic::error(
        "nara.replay.interrupted",
        "replay",
        "Replay was interrupted",
    )
}

fn invalid_log(path: &Path, error: &io::Error) -> Diagnostic {
    let code = match error.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::InvalidData
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::FileTooLarge => "nara.replay.invalid_log",
        _ => "nara.replay.log_read",
    };
    Diagnostic::error(code, "replay", error.to_string()).at_path(path.to_string_lossy())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    decode_json(&read_json_bytes(path)?)
}

fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn exchange_size_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        "replay exchange input exceeds 64 MiB",
    )
}

fn open_exchange_input(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular replay exchange file",
        ));
    }
    if metadata.len() > MAX_JSON_BYTES {
        return Err(exchange_size_error());
    }
    Ok(file)
}

fn read_json_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_exchange_input(path)?
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(exchange_size_error());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_input::replay::{
        RecordedActions, ReplayDivergence, ReplayMetadata, ReplayObservation, ReplayQuantity,
        ReplayQuantityMismatch, ReplayQuantityValue, ReplaySample,
    };

    fn journal(sample: Option<ReplaySample>, digest: u8) -> ReplayLog {
        let mut log = ReplayLog::default();
        log.push_tick(
            1,
            Duration::from_nanos(16),
            RecordedActions::default(),
            ReplayObservation {
                digest: [digest; 32],
                sample,
            },
        )
        .unwrap();
        log
    }

    #[test]
    fn matched_native_tolerance_reports_require_sample_and_policy_coverage() {
        let quantity = |unit| ReplaySample {
            events: Vec::new(),
            quantities: vec![ReplayQuantity::new("position", unit, 0.0)],
        };
        let mut policy = ReplayTolerancePolicy::default();
        policy
            .add_quantity("position".into(), Some("m".into()), 0.1)
            .unwrap();
        let verification = ReplayVerification::CrossIsaTolerance(policy);
        for (sample, valid) in [
            (None, false),
            (Some(ReplaySample::default()), false),
            (Some(quantity("px")), false),
            (Some(quantity("m")), true),
        ] {
            let log = journal(sample, 0xab);
            let mut report = log.compare(&log);
            report.tier = verification.tier();
            assert_eq!(valid_report(&report, &log, &verification), valid);
            if !valid {
                assert!(valid_report(
                    &log.compare_with(&log, &verification),
                    &log,
                    &verification
                ));
            }
        }
    }

    #[test]
    fn native_reports_validate_quantity_arithmetic_and_compare_hex_as_bytes() {
        let log = |value, digest| {
            journal(
                Some(ReplaySample {
                    events: Vec::new(),
                    quantities: vec![ReplayQuantity::new(
                        "position",
                        "m",
                        ReplayQuantityValue::Vec2([0.0, value]),
                    )],
                }),
                digest,
            )
        };
        let expected = log(0.0, 0xab);
        let actual = log(0.5, 0xcd);
        let mut policy = ReplayTolerancePolicy::default();
        policy.set_default(0.25).unwrap();
        let verification = ReplayVerification::CrossIsaTolerance(policy);
        let mut report = expected.compare_with(&actual, &verification);
        let entry = report.divergence.as_mut().unwrap();
        entry.expected_digest = Some("AB".repeat(32));
        entry.actual_digest = Some("CD".repeat(32));
        assert!(valid_report(&report, &expected, &verification));
        for index in 0..4 {
            let mut forged = report.clone();
            let Some(ReplayDivergenceDetail::Quantity {
                reason,
                component,
                absolute_error,
                actual,
                ..
            }) = &mut forged.divergence.as_mut().unwrap().detail
            else {
                panic!("missing quantity divergence");
            };
            match index {
                0 => *reason = ReplayQuantityMismatch::Shape,
                1 => *component = Some(0),
                2 => *absolute_error = Some(0.75),
                _ => actual.as_mut().unwrap().value = ReplayQuantityValue::Vec2([0.0, 0.125]),
            }
            assert!(!valid_report(&forged, &expected, &verification));
        }
        let mut exact = expected.compare(&actual);
        exact.divergence.as_mut().unwrap().expected_digest = Some("AB".repeat(32));
        assert!(valid_report(
            &exact,
            &expected,
            &ReplayVerification::BitExact
        ));
        exact.divergence.as_mut().unwrap().actual_digest = Some("ab".repeat(32));
        assert!(!valid_report(
            &exact,
            &expected,
            &ReplayVerification::BitExact
        ));
    }

    #[test]
    fn native_tolerance_reports_accept_insufficient_observation_evidence() {
        let expected = journal(Some(ReplaySample::default()), 1);
        let actual = journal(Some(ReplaySample::default()), 2);
        let mut policy = ReplayTolerancePolicy::default();
        policy.set_default(0.1).unwrap();
        let verification = ReplayVerification::CrossIsaTolerance(policy);
        let report = expected.compare_with(&actual, &verification);
        assert_eq!(
            report.divergence.as_ref().unwrap().kind,
            ReplayDivergenceKind::InsufficientObservation
        );
        assert!(valid_report(&report, &expected, &verification));
    }

    #[test]
    fn replay_keeps_a_one_shot_cancellation() {
        let fixture = tempfile::tempdir().unwrap();
        let log = fixture.path().join("input.json");
        std::fs::write(
            &log,
            serde_json::to_vec(&serde_json::json!({"ticks": [{
                "tick": 1, "delta": {"secs": 0, "nanos": 16}, "digest": vec![0; 32],
                "actions": {"held": [], "edges": []},
            }]}))
            .unwrap(),
        )
        .unwrap();
        let mut requested = Some(true);
        let report = run_project(
            fixture.path(),
            &log,
            &ReplayRunOptions::default(),
            ProjectTrust::Trusted,
            || requested.take().unwrap_or(false),
            |_| panic!("project built after cancellation"),
            |_| {},
        );
        assert!(report.interrupted);
        assert_eq!(report.diagnostics[0].code, "nara.replay.interrupted");
    }

    #[test]
    fn validation_rejects_contradictory_incomplete_and_exhausted_reports() {
        let log: ReplayLog = serde_json::from_value(serde_json::json!({"ticks": [{
            "tick": 1, "delta": {"secs": 0, "nanos": 16}, "digest": vec![0; 32],
            "actions": {"held": [], "edges": []},
        }]}))
        .unwrap();
        let mut report = ReplayVerificationReport {
            schema_version: REPLAY_REPORT_SCHEMA_VERSION,
            tier: ReplayVerificationTier::BitExact,
            status: ReplayVerificationStatus::Incomplete,
            verified_ticks: 0,
            expected_tick_count: 1,
            actual_tick_count: 0,
            divergence: Some(ReplayDivergence {
                kind: ReplayDivergenceKind::Incomplete,
                tick: Some(1),
                expected_tick: Some(1),
                actual_tick: None,
                expected_digest: Some("00".repeat(32)),
                actual_digest: None,
                expected_delta_ns: Some(16),
                actual_delta_ns: None,
                detail: None,
            }),
            expected_metadata: ReplayMetadata::default(),
            actual_metadata: ReplayMetadata::default(),
            metadata_mismatches: vec![],
        };
        assert!(valid_report(&report, &log, &ReplayVerification::BitExact));
        report.divergence.as_mut().unwrap().actual_digest = Some("00".repeat(32));
        assert!(!valid_report(&report, &log, &ReplayVerification::BitExact));
        report.status = ReplayVerificationStatus::Exhausted;
        report.verified_ticks = 1;
        report.actual_tick_count = 2;
        report.divergence = Some(ReplayDivergence {
            kind: ReplayDivergenceKind::Exhausted,
            tick: Some(2),
            expected_tick: None,
            actual_tick: Some(2),
            expected_digest: None,
            actual_digest: None,
            expected_delta_ns: None,
            actual_delta_ns: None,
            detail: None,
        });
        assert!(valid_report(&report, &log, &ReplayVerification::BitExact));
        report.divergence.as_mut().unwrap().expected_delta_ns = Some(16);
        assert!(!valid_report(&report, &log, &ReplayVerification::BitExact));
    }

    #[test]
    fn native_reports_validate_empty_frame_divergence_against_the_baseline() {
        let expected = journal(None, 0);
        let mut actual = serde_json::to_value(&expected).unwrap();
        actual["ticks"][0]["preceding_empty_frames"] = serde_json::json!(["active"]);
        let actual: ReplayLog = serde_json::from_value(actual).unwrap();
        let verification = ReplayVerification::BitExact;
        let mut report = expected.compare_execution(&actual, &verification);
        assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
        assert!(valid_report(&report, &expected, &verification));
        let Some(ReplayDivergenceDetail::EmptyFrames { actual_count, .. }) =
            report.divergence.as_mut().unwrap().detail.as_mut()
        else {
            panic!("expected an empty-frame mismatch");
        };
        *actual_count = 0;
        assert!(!valid_report(&report, &expected, &verification));
    }

    #[cfg(unix)]
    #[test]
    fn exchange_is_private_and_fifo_logs_are_rejected() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::PermissionsExt},
        };

        let exchange = private_exchange().unwrap();
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(exchange.path()), 0o700);
        let input = exchange.path().join("input.json");
        create_input(&input).unwrap();
        assert_eq!(mode(&input), 0o600);
        assert_eq!(
            create_input(&input).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let fifo = exchange.path().join("input.fifo");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_json::<ReplayLog>(&fifo).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            nara_input::replay::read_replay_json(&fifo)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
