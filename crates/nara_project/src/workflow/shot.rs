//! Read-only project resolution and dispatch to the toolchain's offscreen capture helper.

mod evidence;

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use nara_core::visual_verification::{CaptureSettings, validate_png_output};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    delivery::{cook_project_read_only, project_archive},
    diagnostics::{Diagnostic, collect_build_diagnostics},
    inspect::resolve_shot_scene,
    read_project_manifest,
};
use crate::play::{
    BuildEvent, OutputLine, ProjectTrust, capture_stdout_with_timeout, program_path,
};

const SCHEMA_VERSION: u32 = 1;
const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;
const EXPECTED_VERSION: &str = concat!("nara-shot ", env!("CARGO_PKG_VERSION"));
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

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

#[derive(Debug, Serialize, Deserialize)]
pub struct ShotReport {
    pub schema_version: u32,
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    #[serde(flatten)]
    pub metadata: Map<String, Value>,
    #[serde(skip)]
    pub interrupted: bool,
}

pub fn capture_project(
    project: &Path,
    options: &ShotOptions,
    mut stop_requested: impl FnMut() -> bool,
    mut build_output: impl FnMut(BuildEvent),
    mut helper_stderr: impl FnMut(OutputLine),
) -> ShotReport {
    let mut diagnostics = Vec::new();
    let mut interrupted = false;
    let mut stop = || {
        interrupted = interrupted || stop_requested();
        interrupted
    };
    let result = (|| {
        options
            .settings
            .validate()
            .map_err(|error| vec![failure("invalid_arguments", error)])?;
        let out = absolute(&options.out, "output_failed")?;
        let compare = options
            .settings
            .compare
            .as_deref()
            .map(|path| absolute(path, "invalid_reference"))
            .transpose()?;
        let manifest =
            read_project_manifest(project).map_err(|error| vec![Diagnostic::from(&error)])?;
        let scene = resolve_shot_scene(
            project,
            &manifest,
            options.scene.as_deref(),
            &mut diagnostics,
        )
        .map_err(|error| error.diagnostics().to_vec())?;
        let (archive, mut existing_archive) = match &options.archive {
            ArchiveSelection::Existing => {
                let archive = project_archive(project);
                let verified = nara_asset::source::SourceDirectory::open_root(project)
                    .and_then(|root| root.open_dir(".nara"))
                    .and_then(|state| state.open_file("game.npak"));
                let file = match verified {
                    Ok(file) => file,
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
                (archive, Some(file))
            }
            ArchiveSelection::Explicit(path) => (path.clone(), None),
            ArchiveSelection::Cook(_) => (project_archive(project), None),
        };
        let archive = absolute(&archive, "invalid_archive")?;
        let protected: Vec<_> = std::iter::once(archive.as_path())
            .chain(compare.as_deref())
            .collect();
        let out = validate_png_output(&out, &protected).map_err(|error| {
            vec![failure("output_failed", error.to_string()).at_path(out.to_string_lossy())]
        })?;
        if stop() {
            return Err(vec![cancelled()]);
        }
        let helper = find_helper(options.helper.as_deref()).map_err(|error| vec![*error])?;
        let cwd = helper
            .parent()
            .map_or_else(env::temp_dir, Path::to_path_buf);
        check_helper(&cwd, &helper, &mut stop, &mut helper_stderr).map_err(|error| vec![*error])?;
        let _verified_snapshot: Option<tempfile::TempPath>;
        let archive = if let ArchiveSelection::Cook(trust) = &options.archive {
            _verified_snapshot = None;
            let cooked = cook_project_read_only(project, *trust, &mut stop, |event| {
                if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                    collect_build_diagnostics(diagnostic, &mut diagnostics);
                }
                build_output(event);
            })
            .map_err(|error| vec![Diagnostic::from(&error)])?;
            cooked.archive
        } else if let Some(mut source) = existing_archive.take() {
            // Copy from the already-opened verified handle into a private temp snapshot so the
            // helper reads the exact verified file without a path-replacement TOCTOU window.
            let mut snapshot = tempfile::Builder::new()
                .prefix("nara-shot-")
                .suffix(".npak")
                .tempfile()
                .map_err(|error| {
                    vec![
                        failure("invalid_archive", error.to_string())
                            .at_path(archive.to_string_lossy()),
                    ]
                })?;
            io::copy(&mut source, snapshot.as_file_mut()).map_err(|error| {
                vec![
                    failure("invalid_archive", error.to_string())
                        .at_path(archive.to_string_lossy()),
                ]
            })?;
            let path = snapshot.into_temp_path();
            let snapshot_path = path.to_path_buf();
            _verified_snapshot = Some(path);
            snapshot_path
        } else {
            _verified_snapshot = None;
            archive
        };
        let mut arguments: Vec<OsString> = vec![
            "--json".into(),
            "--archive".into(),
            archive.into_os_string(),
            "--scene".into(),
            scene.to_string().into(),
            "--out".into(),
            out.as_os_str().to_owned(),
        ];
        options
            .settings
            .append_arguments(&mut arguments, compare.as_deref());
        let result = capture_stdout_with_timeout(
            &cwd,
            &helper,
            &arguments,
            MAX_REPORT_BYTES,
            options.timeout,
            &mut stop,
            helper_stderr,
        );
        if stop() {
            return Err(vec![cancelled()]);
        }
        let (status, report) = result.map_err(|error| {
            vec![if error.kind() == io::ErrorKind::TimedOut {
                timeout_diagnostic(options.timeout)
            } else {
                failure("helper_failed", error.to_string())
            }]
        })?;
        let report: ShotReport = serde_json::from_slice(&report).map_err(|error| {
            vec![failure(
                "invalid_helper_report",
                format!("nara-shot exited with {status} and returned invalid JSON: {error}"),
            )]
        })?;
        if report.schema_version != SCHEMA_VERSION
            || report.ok != status.success()
            || !evidence::valid(&report, &out, scene, compare.as_deref(), &options.settings)
        {
            return Err(vec![failure(
                "invalid_helper_report",
                "nara-shot report schema or result disagrees with the helper contract",
            )]);
        }
        Ok(report)
    })();
    match result {
        Ok(mut report) => {
            diagnostics.append(&mut report.diagnostics);
            report.diagnostics = diagnostics;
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
                ok: false,
                diagnostics: unique,
                metadata: Map::new(),
                interrupted,
            }
        }
    }
}

fn absolute(path: &Path, code: &str) -> Result<PathBuf, Vec<Diagnostic>> {
    std::path::absolute(path)
        .map_err(|error| vec![failure(code, error.to_string()).at_path(path.to_string_lossy())])
}

fn find_helper(explicit: Option<&Path>) -> Result<PathBuf, Box<Diagnostic>> {
    let from_environment = env::var_os("NARA_SHOT_BIN").map(PathBuf::from);
    let basename = format!("nara-shot{}", env::consts::EXE_SUFFIX);
    let candidate = if let Some(path) = explicit.or(from_environment.as_deref()) {
        path.to_path_buf()
    } else if let Some(path) = env::current_exe()
        .ok()
        .map(|path| path.with_file_name(&basename))
        .filter(|path| path.is_file())
    {
        path
    } else {
        program_path(OsStr::new(&basename)).map_err(|_| failure("helper_missing", "Could not find nara-shot. Set --helper or NARA_SHOT_BIN to a matching toolchain binary"))?
    };
    if candidate.is_file() {
        return candidate
            .canonicalize()
            .map_err(|error| failure("helper_missing", error.to_string()).into());
    }
    Err(failure(
        "helper_missing",
        format!("No nara-shot executable at {}", candidate.display()),
    )
    .into())
}

fn check_helper(
    cwd: &Path,
    helper: &Path,
    mut stop: impl FnMut() -> bool,
    stderr: impl FnMut(OutputLine),
) -> Result<(), Box<Diagnostic>> {
    let result = capture_stdout_with_timeout(
        cwd,
        helper,
        &["--version".into()],
        4096,
        HANDSHAKE_TIMEOUT,
        &mut stop,
        stderr,
    );
    if stop() {
        return Err(cancelled().into());
    }
    let (status, output) = result.map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            timeout_diagnostic(HANDSHAKE_TIMEOUT)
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
    Ok(())
}

fn timeout_diagnostic(duration: Duration) -> Diagnostic {
    failure(
        "helper_timeout",
        format!(
            "nara-shot exceeded its {} second time limit",
            duration.as_secs()
        ),
    )
}

fn cancelled() -> Diagnostic {
    failure("interrupted", "Capture was interrupted")
}

fn failure(code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(
        format!("nara.shot.{code}"),
        super::diagnostics::DiagnosticSeverity::Error,
        "shot",
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_keeps_a_one_shot_cancellation() {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::write(fixture.path().join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n").unwrap();
        let options = ShotOptions {
            scene: None,
            out: fixture.path().join("shot.png"),
            archive: ArchiveSelection::Explicit(fixture.path().join("game.npak")),
            helper: None,
            settings: CaptureSettings::default(),
            timeout: Duration::from_secs(1),
        };
        let mut requested = Some(true);
        let report = capture_project(
            fixture.path(),
            &options,
            || requested.take().unwrap_or(false),
            |_| panic!("project built after cancellation"),
            |_| {},
        );
        assert!(report.interrupted);
        assert_eq!(report.diagnostics[0].code, "nara.shot.interrupted");
    }
}
