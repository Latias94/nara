//! Read-only replay comparison and trusted execution of game-owned replay probes.

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
    process::ExitStatus,
};

use nara_input::replay::{
    NARA_REPLAY_LOG_ENV, NARA_REPLAY_REPORT_ENV, REPLAY_REPORT_SCHEMA_VERSION,
    ReplayDivergenceKind, ReplayLog, ReplayVerificationReport, ReplayVerificationStatus,
};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    CargoPackage,
    diagnostics::{Diagnostic, DiagnosticSeverity, collect_build_diagnostics},
};
use crate::play::{
    BuildEvent, BuildRequest, OutputLine, ProjectTrust, build_interruptible, run_tool_with_env,
};

const MAX_JSON_BYTES: u64 = 64 * 1024 * 1024;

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
            Status::Diverged => ("diverged", "Simulation digest differs"),
            Status::TimeMismatch => ("time_mismatch", "Fixed tick or delta differs"),
            Status::LengthMismatch => ("length_mismatch", "Replay log lengths differ"),
            Status::InvalidLog => ("invalid_log", "Invalid replay log"),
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
        let ok = report.status == Status::Matched
            && diagnostics
                .iter()
                .all(|entry| entry.severity != DiagnosticSeverity::Error);
        Self {
            report,
            ok,
            diagnostics,
            interrupted: false,
        }
    }

    fn failed(
        status: ReplayVerificationStatus,
        expected: Option<&ReplayLog>,
        diagnostics: Vec<Diagnostic>,
        interrupted: bool,
    ) -> Self {
        Self {
            report: ReplayVerificationReport {
                schema_version: REPLAY_REPORT_SCHEMA_VERSION,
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

pub fn compare_logs(expected: &Path, actual: &Path) -> ReplayOutcome {
    let baseline = read_json::<ReplayLog>(expected);
    let observed = read_json::<ReplayLog>(actual);
    match (baseline, observed) {
        (Ok(baseline), Ok(observed)) => {
            ReplayOutcome::from_report(baseline.compare(&observed), Vec::new())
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
        return ReplayOutcome::failed(Status::Incomplete, None, diagnostics, false);
    }
    let expected = match read_json::<ReplayLog>(log_path) {
        Ok(log) => log,
        Err(error) => {
            return ReplayOutcome::failed(
                Status::InvalidLog,
                None,
                vec![invalid_log(log_path, &error)],
                false,
            );
        }
    };
    if expected.validate().is_err() {
        let report = ReplayVerificationReport::invalid_expected(&expected);
        let mut outcome = ReplayOutcome::from_report(report, diagnostics);
        outcome.diagnostics[0].path = Some(log_path.to_string_lossy().into_owned());
        return outcome;
    }
    let result = (|| -> Result<_, Box<Diagnostic>> {
        if stop() {
            return Err(cancelled().into());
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
            &expected,
            &options.arguments,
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
                Some(&expected),
                diagnostics,
                interrupted,
            )
        }
    }
}

fn run_probe(
    project: &Path,
    executable: &Path,
    expected: &ReplayLog,
    arguments: &[OsString],
    mut stop: impl FnMut() -> bool,
    output: impl FnMut(OutputLine),
) -> Result<(ReplayVerificationReport, ExitStatus), Box<Diagnostic>> {
    let io_error = |error: io::Error| {
        Diagnostic::error("nara.replay.probe_failed", "replay", error.to_string())
    };
    let exchange = private_exchange().map_err(io_error)?;
    let log = exchange.path().join("input.json");
    let report_path = exchange.path().join("report.json");
    serde_json::to_writer(create_input(&log).map_err(io_error)?, expected)
        .map_err(|error| io_error(io::Error::other(error)))?;
    let status = run_tool_with_env(
        project,
        executable,
        arguments,
        &[
            (NARA_REPLAY_LOG_ENV, log.as_os_str()),
            (NARA_REPLAY_REPORT_ENV, report_path.as_os_str()),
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
    if !valid_report(&report, expected) {
        return Err(Diagnostic::error(
            "nara.replay.invalid_report",
            "replay",
            "Probe report is incompatible with the expected log or report schema",
        )
        .into());
    }
    Ok((report, status))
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

fn valid_report(report: &ReplayVerificationReport, expected: &ReplayLog) -> bool {
    let total = expected.ticks().len();
    let verified = report.verified_ticks;
    if report.schema_version != REPLAY_REPORT_SCHEMA_VERSION
        || report.expected_tick_count != total
        || &report.expected_metadata != expected.metadata()
        || report.metadata_mismatches != expected.metadata().mismatches(&report.actual_metadata)
        || verified > total
        || verified > report.actual_tick_count
    {
        return false;
    }
    let Some(entry) = &report.divergence else {
        return report.status == ReplayVerificationStatus::Matched
            && verified == total
            && report.actual_tick_count == total;
    };
    if entry.kind.status() != report.status {
        return false;
    }
    if let Some(tick) = expected.ticks().get(verified) {
        if entry.tick != Some(tick.tick)
            || entry.expected_tick != Some(tick.tick)
            || entry.expected_delta_ns != Some(tick.delta.as_nanos())
        {
            return false;
        }
        let expected_digest: String = tick
            .digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if entry.expected_digest.as_deref() != Some(&expected_digest) {
            return false;
        }
        return match entry.kind {
            ReplayDivergenceKind::Digest => {
                report.actual_tick_count == verified + 1
                    && entry.actual_tick == entry.expected_tick
                    && entry.actual_delta_ns == entry.expected_delta_ns
                    && entry.actual_digest.as_ref().is_some_and(|digest| {
                        digest.len() == 64
                            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                            && !digest.eq_ignore_ascii_case(&expected_digest)
                    })
            }
            ReplayDivergenceKind::Tick => {
                report.actual_tick_count == verified + 1
                    && entry.actual_tick.is_some_and(|actual| actual != tick.tick)
                    && entry.actual_delta_ns.is_some_and(valid_delta)
                    && entry.actual_digest.is_none()
            }
            ReplayDivergenceKind::Delta => {
                report.actual_tick_count == verified + 1
                    && entry.actual_tick == entry.expected_tick
                    && entry.actual_delta_ns.is_some_and(|actual| {
                        valid_delta(actual) && actual != tick.delta.as_nanos()
                    })
                    && entry.actual_digest.is_none()
            }
            ReplayDivergenceKind::Incomplete => {
                report.actual_tick_count == verified
                    && entry.actual_tick.is_none()
                    && entry.actual_digest.is_none()
                    && entry.actual_delta_ns.is_none()
            }
            _ => false,
        };
    }
    entry.kind == ReplayDivergenceKind::Exhausted
        && report.actual_tick_count == verified + 1
        && entry.expected_tick.is_none()
        && entry.expected_digest.is_none()
        && entry.expected_delta_ns.is_none()
        && entry.actual_digest.is_none()
        && entry.actual_delta_ns.is_none()
        && entry.actual_tick.is_some()
        && entry.tick == entry.actual_tick
}

fn valid_delta(nanos: u128) -> bool {
    nanos <= std::time::Duration::MAX.as_nanos()
}

fn cancelled() -> Diagnostic {
    Diagnostic::error(
        "nara.replay.interrupted",
        "replay",
        "Replay was interrupted",
    )
}

fn invalid_log(path: &Path, error: &dyn std::fmt::Display) -> Diagnostic {
    Diagnostic::error("nara.replay.invalid_log", "replay", error.to_string())
        .at_path(path.to_string_lossy())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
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
            "expected a regular JSON file",
        ));
    }
    let too_large = || io::Error::new(io::ErrorKind::FileTooLarge, "replay JSON exceeds 64 MiB");
    if metadata.len() > MAX_JSON_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_JSON_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(too_large());
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_input::replay::{ReplayDivergence, ReplayMetadata};

    #[test]
    fn replay_keeps_a_one_shot_cancellation() {
        let fixture = tempfile::tempdir().unwrap();
        let log = fixture.path().join("input.json");
        std::fs::write(
            &log,
            serde_json::to_vec(&serde_json::json!([{
                "tick": 1, "delta": {"secs": 0, "nanos": 16}, "digest": vec![0; 32],
                "actions": {"held": [], "edges": []},
            }]))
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
        let log: ReplayLog = serde_json::from_value(serde_json::json!([{
            "tick": 1, "delta": {"secs": 0, "nanos": 16}, "digest": vec![0; 32],
            "actions": {"held": [], "edges": []},
        }]))
        .unwrap();
        let mut report = ReplayVerificationReport {
            schema_version: REPLAY_REPORT_SCHEMA_VERSION,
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
            }),
            expected_metadata: ReplayMetadata::default(),
            actual_metadata: ReplayMetadata::default(),
            metadata_mismatches: vec![],
        };
        assert!(valid_report(&report, &log));
        report.divergence.as_mut().unwrap().actual_digest = Some("00".repeat(32));
        assert!(!valid_report(&report, &log));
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
        });
        assert!(valid_report(&report, &log));
        report.divergence.as_mut().unwrap().expected_delta_ns = Some(16);
        assert!(!valid_report(&report, &log));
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
    }
}
