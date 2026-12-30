//! Read-only project resolution and dispatch to the toolchain's offscreen capture helper.

#[path = "evidence.rs"]
mod evidence;
#[path = "ui_preview.rs"]
mod ui_preview;
pub use ui_preview::*;

use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read as _, Seek as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use nara_asset::cooked::NpakArchive;
use nara_cook::{
    delivery::{cook_capture_archive, open_project_archive_interruptible, project_archive},
    process::capture_stdout_with_timeout,
};
use nara_dev_protocol::visual_verification::{
    CaptureEvidence, CaptureOutputPlan, CaptureReport, CaptureSettings, CaptureSeverity,
    CaptureValidationError, open_regular,
};
use serde::Serialize;

use super::find_helper;
use crate::workflow::{
    diagnostics::{
        Diagnostic, DiagnosticSeverity, FailureKind, collect_build_diagnostics, diagnostics_ok,
    },
    inspect::resolve_shot_scene,
    read_manifest_config,
};
use nara_cook::{
    cargo::BuildEvent,
    process::{OutputLine, ProjectTrust},
};

const SCHEMA_VERSION: u32 = 1;
const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;
const EXPECTED_VERSION: &str = concat!("nara-shot ", env!("CARGO_PKG_VERSION"));
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024;
const SNAPSHOT_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub enum ArchiveSelection {
    Existing,
    Explicit(PathBuf),
    Cook(ProjectTrust),
}

#[derive(Debug)]
pub struct ShotOptions {
    pub scene: Option<String>,
    pub out: PathBuf,
    pub archive: ArchiveSelection,
    pub helper: Option<PathBuf>,
    pub settings: CaptureSettings,
    pub timeout: Duration,
}

#[derive(Debug, Serialize)]
pub struct ShotReport {
    pub schema_version: u32,
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    #[serde(flatten)]
    pub evidence: Option<CaptureEvidence>,
    #[serde(skip)]
    pub interrupted: bool,
}

fn helper_diagnostics(
    entries: Vec<nara_dev_protocol::visual_verification::CaptureDiagnostic>,
) -> impl Iterator<Item = Diagnostic> {
    entries.into_iter().map(|entry| {
        let severity = match entry.severity {
            CaptureSeverity::Error => DiagnosticSeverity::Error,
            CaptureSeverity::Warning => DiagnosticSeverity::Warning,
        };
        let mut diagnostic = Diagnostic::new(entry.code, severity, &entry.stage, entry.message);
        diagnostic.asset_id = entry.asset_id.and_then(|id| id.parse().ok());
        diagnostic
    })
}

impl ShotReport {
    fn from_helper(report: CaptureReport, mut diagnostics: Vec<Diagnostic>) -> Self {
        diagnostics.extend(helper_diagnostics(report.diagnostics));
        Self {
            schema_version: SCHEMA_VERSION,
            ok: diagnostics_ok(&diagnostics),
            diagnostics,
            evidence: report.evidence,
            interrupted: false,
        }
    }
}

pub fn capture_project(
    project: &Path,
    options: &ShotOptions,
    stop_requested: impl FnMut() -> bool,
    mut build_output: impl FnMut(BuildEvent),
    mut helper_stderr: impl FnMut(OutputLine),
) -> ShotReport {
    let mut diagnostics = Vec::new();
    let mut stop = crate::workflow::sticky_cancellation(stop_requested);
    let result = (|| {
        options
            .settings
            .validate_request(Some(options.timeout), Some(&options.out), false)
            .map_err(|error| {
                vec![match error {
                    CaptureValidationError::Output => failure("output_failed", error.to_string())
                        .at_path(options.out.to_string_lossy()),
                    _ => failure("invalid_arguments", error.to_string()),
                }]
            })?;
        let out = absolute(&options.out, "output_failed")?;
        let compare = options
            .settings
            .compare
            .as_deref()
            .map(|path| absolute(path, "invalid_reference"))
            .transpose()?;
        let manifest =
            read_manifest_config(project).map_err(|error| vec![Diagnostic::from(&error)])?;
        let scene = resolve_shot_scene(
            project,
            &manifest,
            options.scene.as_deref(),
            matches!(options.archive, ArchiveSelection::Explicit(_)),
            &mut diagnostics,
        )
        .map_err(|error| error.diagnostics().to_vec())?;
        if !diagnostics_ok(&diagnostics) {
            return Err(Vec::new());
        }
        let (archive, existing_archive) = match &options.archive {
            ArchiveSelection::Existing => {
                let archive = project_archive(project);
                let file = match open_project_archive_interruptible(project, &mut stop) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        return Err(vec![cancelled()]);
                    }
                    Err(error) => {
                        let (code, message) = if error.kind() == io::ErrorKind::NotFound {
                            (
                                "archive_missing",
                                "No cooked archive. Pass --cook or --archive <path.npak>"
                                    .to_owned(),
                            )
                        } else {
                            ("invalid_archive", error.to_string())
                        };
                        return Err(vec![
                            failure(code, message).at_path(archive.to_string_lossy()),
                        ]);
                    }
                };
                let len = validate_snapshot_source(&file, MAX_SNAPSHOT_BYTES)
                    .map_err(|error| vec![invalid_archive(&archive, error)])?;
                (archive, Some((file, len)))
            }
            ArchiveSelection::Explicit(path) => (path.clone(), None),
            ArchiveSelection::Cook(_) => (project_archive(project), None),
        };
        let archive = absolute(&archive, "invalid_archive")?;
        let protected: Vec<_> = std::iter::once(archive.as_path())
            .chain(compare.as_deref())
            .collect();
        let outputs = options
            .settings
            .output_plan(&out, &protected)
            .and_then(|outputs| {
                protect_project_packs(project, &outputs)?;
                Ok(outputs)
            })
            .map_err(|error| {
                vec![failure("output_failed", error.to_string()).at_path(out.to_string_lossy())]
            })?;
        let out = &outputs.views[0].out;
        let deadline = Instant::now() + options.timeout;
        let helper = check_helper(
            options.helper.as_deref(),
            deadline,
            &mut stop,
            &mut helper_stderr,
        )
        .map_err(|error| vec![*error])?;
        let (temporary_archive, archive_hash) =
            if let ArchiveSelection::Cook(trust) = &options.archive {
                let (archive, freshness) =
                    cook_capture_archive(project, manifest, scene, *trust, &mut stop, |event| {
                        if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                            collect_build_diagnostics(diagnostic, &mut diagnostics);
                        }
                        build_output(event);
                    })
                    .map_err(|error| vec![Diagnostic::from(&error)])?;
                diagnostics.extend(freshness);
                let hash = digest_archive(&archive, &mut stop)?;
                (Some(archive), hash)
            } else if let Some((mut source, len)) = existing_archive {
                let mut snapshot = tempfile::Builder::new()
                    .prefix("nara-shot-")
                    .suffix(".npak")
                    .tempfile()
                    .map_err(|error| vec![invalid_archive(&archive, error)])?;
                let hash = copy_snapshot(&mut source, snapshot.as_file_mut(), len, &mut stop)
                    .map_err(|error| vec![archive_read_error(&archive, error)])?;
                (Some(snapshot.into_temp_path()), hash)
            } else {
                (None, digest_archive(&archive, &mut stop)?)
            };
        let archive = temporary_archive.as_deref().unwrap_or(&archive);
        let mut arguments: Vec<OsString> = vec![
            "scene".into(),
            "--json".into(),
            "--archive".into(),
            archive.as_os_str().to_owned(),
            "--scene".into(),
            scene.to_string().into(),
            "--out".into(),
            out.as_os_str().to_owned(),
        ];
        options
            .settings
            .append_arguments(&mut arguments, compare.as_deref());
        let (report, status) =
            run_helper::<CaptureReport>(&helper, &arguments, deadline, &mut stop, helper_stderr)?;
        if report.schema_version != SCHEMA_VERSION
            || report.ok != status.success()
            || !evidence::valid(
                &report,
                &outputs,
                scene,
                compare.as_deref(),
                &options.settings,
            )
        {
            return Err(vec![failure(
                "invalid_helper_report",
                "nara-shot report schema or result disagrees with the helper contract",
            )]);
        }
        evidence::verify_artifacts(&report, &outputs, archive_hash, &mut stop).map_err(
            |error| {
                vec![if error.kind() == io::ErrorKind::Interrupted {
                    cancelled()
                } else {
                    failure("invalid_helper_report", error.to_string())
                }]
            },
        )?;
        Ok((report, status))
    })();
    match result {
        Ok((report, status)) => {
            let mut report = ShotReport::from_helper(report, diagnostics);
            let kind = FailureKind::from_diagnostics(&report.diagnostics);
            let recognized = match status.code() {
                Some(0 | 1) => true,
                Some(2) => kind == Some(FailureKind::Usage),
                Some(3) => kind == Some(FailureKind::Tool),
                _ => false,
            };
            if !recognized {
                report.ok = false;
                report.diagnostics.push(failure(
                    "helper_failed",
                    format!("nara-shot exited with {status}"),
                ));
            }
            report
        }
        Err(mut errors) => {
            let interrupted = stop();
            if interrupted
                && !errors
                    .iter()
                    .any(|error| error.code == "nara.shot.interrupted")
            {
                errors.insert(0, cancelled());
            }
            errors.append(&mut diagnostics);
            let mut unique = Vec::new();
            for error in errors {
                if !unique.contains(&error) {
                    unique.push(error);
                }
            }
            ShotReport {
                schema_version: SCHEMA_VERSION,
                ok: diagnostics_ok(&unique),
                diagnostics: unique,
                evidence: None,
                interrupted,
            }
        }
    }
}

fn run_helper<T: serde::de::DeserializeOwned>(
    helper: &Path,
    args: &[OsString],
    deadline: Instant,
    stop: &mut impl FnMut() -> bool,
    stderr: impl FnMut(OutputLine),
) -> Result<(T, std::process::ExitStatus), Vec<Diagnostic>> {
    let cwd = helper.parent().unwrap_or(Path::new("."));
    let timeout = remaining(deadline).map_err(|e| vec![*e])?;
    let result = capture_stdout_with_timeout(
        cwd,
        helper,
        args,
        MAX_REPORT_BYTES,
        timeout,
        &mut *stop,
        stderr,
    );
    if stop() {
        return Err(vec![cancelled()]);
    }
    let (status, report) = result.map_err(|error| {
        vec![if error.kind() == io::ErrorKind::TimedOut {
            timeout_diagnostic(timeout)
        } else {
            failure("helper_failed", error.to_string())
        }]
    })?;
    let report: T = serde_json::from_slice(&report).map_err(|error| {
        vec![failure(
            "invalid_helper_report",
            format!("nara-shot exited with {status} and returned invalid JSON: {error}"),
        )]
    })?;
    Ok((report, status))
}

#[derive(Debug)]
pub struct AuxiliaryShot {
    pub helper: Option<PathBuf>,
    pub timeout: Duration,
    pub mode: AuxiliaryMode,
}
#[derive(Debug)]
pub enum AuxiliaryMode {
    Diff {
        actual: PathBuf,
        golden: PathBuf,
        out: Option<PathBuf>,
        tolerance: nara_dev_protocol::visual_verification::VisualTolerance,
    },
    Budget {
        project: Option<PathBuf>,
        archive: PathBuf,
        scene: Option<String>,
        profile_out: Option<PathBuf>,
        settings: Box<CaptureSettings>,
    },
}
impl AuxiliaryMode {
    fn arguments(self) -> Vec<OsString> {
        match self {
            Self::Diff {
                actual,
                golden,
                out,
                tolerance: t,
            } => {
                let mut args = vec![
                    "diff".into(),
                    actual.into_os_string(),
                    golden.into_os_string(),
                    "--json".into(),
                ];
                for (flag, value) in [
                    ("--min-ssim", t.min_ssim.to_string()),
                    ("--max-mae", t.max_mae.to_string()),
                    ("--max-mismatch-ratio", t.max_mismatch_ratio.to_string()),
                    ("--channel-tolerance", t.channel_tolerance.to_string()),
                ] {
                    args.push(format!("{flag}={value}").into());
                }
                if let Some(out) = out {
                    args.extend(["--out".into(), out.into_os_string()]);
                }
                args
            }
            Self::Budget {
                project: _,
                archive,
                scene,
                profile_out,
                settings,
            } => {
                let mut args = vec![
                    "budget".into(),
                    "--json".into(),
                    "--archive".into(),
                    archive.into_os_string(),
                ];
                if let Some(scene) = scene {
                    args.extend(["--scene".into(), scene.into()]);
                }
                if let Some(path) = profile_out {
                    args.extend(["--profile-out".into(), path.into_os_string()]);
                }
                settings.append_arguments(&mut args, None);
                args
            }
        }
    }
}
/// Convert a helper series only when its process and diagnostic outcomes agree.
pub fn budget_capture_report(
    wire: nara_dev_protocol::visual_verification::BudgetCaptureReport,
    status: Option<i32>,
) -> Option<crate::workflow::operation::Report> {
    use nara_dev_protocol::visual_verification::BudgetSeverity;
    if wire.schema_version != SCHEMA_VERSION
        || status != Some(i32::from(wire.exit_code))
        || wire.exit_code != u8::from(!wire.ok)
        || wire.failure_kind.as_deref() != (!wire.ok).then_some("domain")
    {
        return None;
    }
    let mut report = crate::workflow::operation::Report::new(serde_json::to_value(&wire).ok()?);
    report.data.as_object_mut()?.remove("diagnostics");
    for entry in wire.diagnostics {
        if let Some(count) = entry.sample_count {
            report.sample_counts.insert(entry.code.clone(), count);
        }
        let severity = match entry.severity {
            BudgetSeverity::Info => DiagnosticSeverity::Info,
            BudgetSeverity::Warning => DiagnosticSeverity::Warning,
            BudgetSeverity::Error => DiagnosticSeverity::Error,
        };
        let mut diagnostic = Diagnostic::new(entry.code, severity, &entry.stage, entry.message);
        diagnostic.asset_id = entry.asset_id.and_then(|id| id.parse().ok());
        report.diagnostics.push(diagnostic);
    }
    report.failure = (!wire.ok).then_some(FailureKind::Domain);
    (diagnostics_ok(&report.diagnostics) == wire.ok).then_some(report)
}

pub fn capture_auxiliary(
    mut options: AuxiliaryShot,
    mut stop: impl FnMut() -> bool,
    mut stderr: impl FnMut(OutputLine),
) -> crate::workflow::operation::Report {
    use crate::workflow::operation::Report;
    use serde_json::{Value, json};
    let deadline = Instant::now() + options.timeout;
    let result = (|| {
        let mut diagnostics = Vec::new();
        if let AuxiliaryMode::Budget {
            project: Some(project),
            scene,
            ..
        } = &mut options.mode
        {
            let manifest =
                read_manifest_config(project).map_err(|error| vec![Diagnostic::from(&error)])?;
            let id = resolve_shot_scene(
                project,
                &manifest,
                scene.as_deref(),
                false,
                &mut diagnostics,
            )
            .map_err(|error| error.diagnostics().to_vec())?;
            if !diagnostics_ok(&diagnostics) {
                return Err(diagnostics);
            }
            *scene = Some(id.to_string());
        }
        let budget = matches!(options.mode, AuxiliaryMode::Budget { .. });
        let helper = check_helper(options.helper.as_deref(), deadline, &mut stop, &mut stderr)
            .map_err(|e| vec![*e])?;
        let (mut data, status) = run_helper::<Value>(
            &helper,
            &options.mode.arguments(),
            deadline,
            &mut stop,
            stderr,
        )?;
        let invalid = || {
            vec![failure(
                "invalid_helper_report",
                "Inconsistent nara-shot report",
            )]
        };
        if data["schema_version"] != SCHEMA_VERSION || data["ok"] != status.success() {
            return Err(invalid());
        }
        if budget && (status.success() || data.get("snapshots").is_some()) {
            let wire = serde_json::from_value(data).map_err(|_| invalid())?;
            let mut report = budget_capture_report(wire, status.code()).ok_or_else(invalid)?;
            report.diagnostics.extend(diagnostics);
            return Ok(report);
        }
        let entries = serde_json::from_value(data["diagnostics"].take()).map_err(|_| invalid())?;
        diagnostics.extend(helper_diagnostics(entries));
        if diagnostics_ok(&diagnostics) != status.success() {
            return Err(invalid());
        }
        let mut report = Report::new(data).with(diagnostics);
        report.failure = match status.code() {
            Some(0) => None,
            Some(1) => Some(FailureKind::Domain),
            Some(2) => Some(FailureKind::Usage),
            _ => Some(FailureKind::Tool),
        };
        Ok(report)
    })();
    result.unwrap_or_else(|errors| {
        Report::new(json!({}))
            .with(errors)
            .failed(FailureKind::Tool)
    })
}

fn invalid_archive(path: &Path, error: impl std::fmt::Display) -> Diagnostic {
    failure("invalid_archive", error.to_string()).at_path(path.to_string_lossy())
}

fn archive_read_error(path: &Path, error: io::Error) -> Diagnostic {
    if error.kind() == io::ErrorKind::Interrupted {
        cancelled()
    } else {
        invalid_archive(path, error)
    }
}

fn digest_archive(
    path: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<blake3::Hash, Vec<Diagnostic>> {
    open_regular(path)
        .and_then(|file| hash_reader(file, stop))
        .map_err(|error| vec![archive_read_error(path, error)])
}

fn hash_reader(
    mut reader: impl io::Read,
    stop: &mut impl FnMut() -> bool,
) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0; SNAPSHOT_CHUNK_BYTES];
    loop {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(hasher.finalize());
        }
        hasher.update(&buffer[..count]);
    }
}

fn validate_snapshot_source(
    file: &File,
    budget: u64,
) -> Result<u64, nara_asset::cooked::NpakError> {
    let len = file.metadata()?.len();
    if len > budget {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("capture archive exceeds the {budget}-byte limit"),
        )
        .into());
    }
    NpakArchive::from_file(file.try_clone()?)?;
    Ok(len)
}

fn copy_snapshot(
    source: &mut File,
    target: &mut impl io::Write,
    len: u64,
    stop: &mut impl FnMut() -> bool,
) -> io::Result<blake3::Hash> {
    source.rewind()?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0; SNAPSHOT_CHUNK_BYTES];
    let mut remaining = len;
    loop {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if remaining == 0 {
            break;
        }
        let count = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..count])?;
        target.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
    }
    if source.metadata()?.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture archive length changed during snapshot",
        ));
    }
    Ok(hasher.finalize())
}

fn protect_project_packs(project: &Path, outputs: &CaptureOutputPlan) -> io::Result<()> {
    let packs = match nara_core::fs::CanonicalPath::resolve_existing(
        &nara_core::ProjectWorkspaceLayout::new(project).cook_packs_dir(),
    ) {
        Ok(packs) => packs,
        // Every planned output already has an existing, canonical parent.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for path in outputs
        .views
        .iter()
        .flat_map(|view| std::iter::once(&view.out).chain(view.aovs.values()))
    {
        if packs.contains(&nara_core::fs::CanonicalPath::resolve(path)?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "capture outputs must be outside the project {} directory",
                    nara_core::ProjectWorkspaceLayout::COOK_PACKS_REL
                ),
            ));
        }
    }
    Ok(())
}

fn absolute(path: &Path, code: &str) -> Result<PathBuf, Vec<Diagnostic>> {
    std::path::absolute(path)
        .map_err(|error| vec![failure(code, error.to_string()).at_path(path.to_string_lossy())])
}

fn remaining(deadline: Instant) -> Result<Duration, Box<Diagnostic>> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| Box::new(timeout_diagnostic(Duration::ZERO)))
}

fn check_helper(
    explicit: Option<&Path>,
    deadline: Instant,
    mut stop: impl FnMut() -> bool,
    stderr: impl FnMut(OutputLine),
) -> Result<PathBuf, Box<Diagnostic>> {
    if stop() {
        return Err(cancelled().into());
    }
    let helper = find_helper(explicit)?;
    let cwd = helper.parent().unwrap_or(Path::new("."));
    let timeout = remaining(deadline)?.min(HANDSHAKE_TIMEOUT);
    let result = capture_stdout_with_timeout(
        cwd,
        &helper,
        &["--version".into()],
        4096,
        timeout,
        &mut stop,
        stderr,
    );
    if stop() {
        return Err(cancelled().into());
    }
    let (status, output) = result.map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            timeout_diagnostic(timeout)
        } else if error.kind() == io::ErrorKind::FileTooLarge {
            failure(
                "helper_version_mismatch",
                format!(
                    "Expected {EXPECTED_VERSION:?}; helper produced an oversized version response"
                ),
            )
        } else {
            failure(
                "helper_missing",
                format!("Could not execute {}: {error}", helper.display()),
            )
        }
    })?;
    let version = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(&output);
    if !status.success() || version != EXPECTED_VERSION.as_bytes() {
        return Err(failure(
            "helper_version_mismatch",
            format!(
                "Expected {EXPECTED_VERSION:?} from {}, received {:?} ({status})",
                helper.display(),
                String::from_utf8_lossy(version)
            ),
        )
        .into());
    }
    Ok(helper)
}

fn timeout_diagnostic(duration: Duration) -> Diagnostic {
    failure(
        "helper_timeout",
        format!(
            "nara-shot exceeded its remaining time budget ({:.3}s)",
            duration.as_secs_f64()
        ),
    )
}

fn cancelled() -> Diagnostic {
    failure("interrupted", "Capture was interrupted")
}

fn failure(code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(
        format!("nara.shot.{code}"),
        DiagnosticSeverity::Error,
        "shot",
        message,
    )
}

#[cfg(test)]
#[path = "../../../tests/unit/capture.rs"]
mod tests;

#[cfg(test)]
#[test]
fn strict_gi_forwards_the_flag_and_preserves_failed_capture_evidence() {
    use serde_json::json;

    let mut settings = CaptureSettings::default();
    settings.width = 16;
    settings.height = 16;
    let mut arguments = Vec::new();
    settings.append_arguments(&mut arguments, None);
    assert!(!arguments.iter().any(|arg| arg == "--require-gi"));
    settings
        .parse_option("--require-gi", &mut std::iter::empty())
        .unwrap();
    arguments.clear();
    settings.append_arguments(&mut arguments, None);
    assert_eq!(
        arguments
            .iter()
            .filter(|arg| *arg == "--require-gi")
            .count(),
        1
    );

    let directory = tempfile::tempdir().unwrap();
    let outputs = settings
        .output_plan(&directory.path().join("shot.png"), &[])
        .unwrap();
    let scene = "0193f300-657f-7000-8000-000000000001".parse().unwrap();
    let matrix = [0; 16];
    let mut image = json!({
        "out": outputs.views[0].out.to_string_lossy(), "image_blake3": "1".repeat(64),
        "camera": {"source": "authored", "order": 0, "dimension": "3d",
            "viewport": {"x": 0, "y": 0, "width": 16, "height": 16},
            "eye": [0, 0, 1], "target": [0, 0, 0], "forward": [0, 0, -1],
            "world_from_camera": matrix, "world_to_clip": matrix, "clip_from_camera": matrix,
            "projection": {"kind": "perspective", "fov_deg": 60, "near": 0.1},
            "aspect_ratio": 1, "msaa": "Off"},
        "pixel_summary": {"non_black_pixels": 10, "non_transparent_pixels": 10}
    });
    let gi = json!({"ssil": false, "sscs": false, "ddgi": true, "ambient_cubes": 0,
        "issues": ["ssil_history_exhausted"]});
    let atlas = json!({"lightmap": false, "admitted_sources": 0, "resident_bytes": 0,
        "dropped": {"missing_baked_irradiance": 0, "omit_baked_contribution": 0, "unmodulated_light": 0},
        "unresolved_lightmaps": 1});
    let mut view = image.clone();
    view["index"] = json!(1);
    view["draw_calls"] = json!(1);
    view["gi_status"] = gi.clone();
    image.as_object_mut().unwrap().extend(json!({
        "schema_version": 1, "ok": false, "diagnostics": [{"code": "render3d.gi.ssil_history_exhausted",
            "stage": "shot", "severity": "error", "message": "SSIL history pool exhausted."}],
        "scene_id": scene, "scene_path": "sample.nscn", "archive_blake3": "0".repeat(64),
        "width": 16, "height": 16, "steps": 1, "frames": 1, "fixed_dt_ns": 16666667,
        "color_conversion": "srgb-straight", "default_light_applied": false,
        "adapter": {"name": "Fixture", "backend": "vulkan", "device_type": "DiscreteGpu",
            "vendor_id": 0, "device_id": 0, "driver": "", "driver_info": ""},
        "skipped_components": [], "views": [view], "light_atlas": atlas,
        "frame_metrics": [{"frame_index": 1, "draw_calls": 1, "view_draw_calls": [1],
            "world_instances": 1, "graph_passes": 1, "render_ns": 100}]
    }).as_object().unwrap().clone());
    let report: CaptureReport = serde_json::from_value(image).unwrap();
    assert!(evidence::valid(&report, &outputs, scene, None, &settings));

    let mut contradictory = report.clone();
    contradictory.ok = true;
    contradictory.diagnostics.clear();
    let capture = contradictory.evidence.as_mut().unwrap();
    capture.light_atlas.as_mut().unwrap().unresolved_lightmaps = Some(0);
    assert!(!evidence::valid(
        &contradictory,
        &outputs,
        scene,
        None,
        &settings
    ));

    let capture = contradictory.evidence.as_mut().unwrap();
    capture.views[0].gi_status.as_mut().unwrap().issues.clear();
    capture.light_atlas.as_mut().unwrap().unresolved_lightmaps = Some(1);
    assert!(!evidence::valid(
        &contradictory,
        &outputs,
        scene,
        None,
        &settings
    ));

    let atlas_evidence = contradictory
        .evidence
        .as_mut()
        .unwrap()
        .light_atlas
        .as_mut()
        .unwrap();
    atlas_evidence.unresolved_lightmaps = Some(0);
    atlas_evidence.dropped.omit_baked_contribution = 1;
    assert!(!evidence::valid(
        &contradictory,
        &outputs,
        scene,
        None,
        &settings
    ));

    let atlas_evidence = contradictory
        .evidence
        .as_mut()
        .unwrap()
        .light_atlas
        .as_mut()
        .unwrap();
    atlas_evidence.dropped.omit_baked_contribution = 0;
    atlas_evidence.dropped.unmodulated_light = 1;
    assert!(evidence::valid(
        &contradictory,
        &outputs,
        scene,
        None,
        &settings
    ));

    let report = serde_json::to_value(ShotReport::from_helper(report, Vec::new())).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["views"][0]["gi_status"], gi);
    assert_eq!(report["light_atlas"], atlas);
}

#[cfg(all(test, windows))]
#[test]
fn capture_protects_nested_packs_under_a_verbatim_project_root() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    assert!(root.to_string_lossy().starts_with(r"\\?\"));
    let packs = nara_core::ProjectWorkspaceLayout::new(&root)
        .cook_packs_dir()
        .join("nested");
    std::fs::create_dir_all(&packs).unwrap();
    let settings = CaptureSettings::default();
    let inside = settings.output_plan(&packs.join("shot.png"), &[]).unwrap();
    let outside = settings.output_plan(&root.join("shot.png"), &[]).unwrap();
    assert_eq!(
        protect_project_packs(&root, &inside).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    protect_project_packs(&root, &outside).unwrap();
}
