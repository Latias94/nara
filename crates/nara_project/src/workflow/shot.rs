//! Read-only project resolution and dispatch to the toolchain's offscreen capture helper.

mod evidence;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read as _, Seek as _},
    path::{Path, PathBuf},
    time::Duration,
};

use nara_asset::cooked::NpakArchive;
use nara_core::visual_verification::{
    CaptureEvidence, CaptureOutputPlan, CaptureReport, CaptureSettings, CaptureSeverity,
};
use serde::Serialize;

use super::{
    delivery::{cook_capture_archive, open_project_archive, project_archive},
    diagnostics::{Diagnostic, DiagnosticSeverity, collect_build_diagnostics, diagnostics_ok},
    inspect::resolve_shot_scene,
    read_manifest_config,
};
use crate::play::{
    BuildEvent, OutputLine, ProjectTrust, capture_stdout_with_timeout, program_path,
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
            read_manifest_config(project).map_err(|error| vec![Diagnostic::from(&error)])?;
        let scene = resolve_shot_scene(
            project,
            &manifest,
            options.scene.as_deref(),
            &mut diagnostics,
        )
        .map_err(|error| error.diagnostics().to_vec())?;
        if !diagnostics_ok(&diagnostics) {
            return Err(Vec::new());
        }
        let (archive, existing_archive) = match &options.archive {
            ArchiveSelection::Existing => {
                let archive = project_archive(project);
                let file = match open_project_archive(project) {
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
        if stop() {
            return Err(vec![cancelled()]);
        }
        let helper = find_helper(options.helper.as_deref()).map_err(|error| vec![*error])?;
        let cwd = helper
            .parent()
            .map_or_else(env::temp_dir, Path::to_path_buf);
        check_helper(&cwd, &helper, &mut stop, &mut helper_stderr).map_err(|error| vec![*error])?;
        let temporary_archive = if let ArchiveSelection::Cook(trust) = &options.archive {
            Some(
                cook_capture_archive(project, manifest, scene, *trust, &mut stop, |event| {
                    if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                        collect_build_diagnostics(diagnostic, &mut diagnostics);
                    }
                    build_output(event);
                })
                .map_err(|error| vec![Diagnostic::from(&error)])?,
            )
        } else if let Some((mut source, len)) = existing_archive {
            let mut snapshot = tempfile::Builder::new()
                .prefix("nara-shot-")
                .suffix(".npak")
                .tempfile()
                .map_err(|error| vec![invalid_archive(&archive, error)])?;
            copy_snapshot(&mut source, snapshot.as_file_mut(), len, &mut stop).map_err(
                |error| {
                    vec![if error.kind() == io::ErrorKind::Interrupted {
                        cancelled()
                    } else {
                        invalid_archive(&archive, error)
                    }]
                },
            )?;
            Some(snapshot.into_temp_path())
        } else {
            None
        };
        let archive = temporary_archive.as_deref().unwrap_or(&archive);
        let mut arguments: Vec<OsString> = vec![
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
        let report: CaptureReport = serde_json::from_slice(&report).map_err(|error| {
            vec![failure(
                "invalid_helper_report",
                format!("nara-shot exited with {status} and returned invalid JSON: {error}"),
            )]
        })?;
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
        Ok(report)
    })();
    match result {
        Ok(report) => {
            diagnostics.extend(report.diagnostics.into_iter().map(|entry| {
                let severity = match entry.severity {
                    CaptureSeverity::Error => DiagnosticSeverity::Error,
                    CaptureSeverity::Warning => DiagnosticSeverity::Warning,
                };
                let mut diagnostic =
                    Diagnostic::new(entry.code, severity, &entry.stage, entry.message);
                diagnostic.asset_id = entry.asset_id.and_then(|id| id.parse().ok());
                diagnostic
            }));
            ShotReport {
                schema_version: SCHEMA_VERSION,
                ok: diagnostics_ok(&diagnostics),
                diagnostics,
                evidence: report.evidence,
                interrupted: false,
            }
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

fn invalid_archive(path: &Path, error: impl std::fmt::Display) -> Diagnostic {
    failure("invalid_archive", error.to_string()).at_path(path.to_string_lossy())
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
) -> io::Result<()> {
    source.rewind()?;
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
        remaining -= count as u64;
    }
    if source.metadata()?.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture archive length changed during snapshot",
        ));
    }
    Ok(())
}

fn protect_project_packs(project: &Path, outputs: &CaptureOutputPlan) -> io::Result<()> {
    let packs = match project.join(".nara/packs").canonicalize() {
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
        if path.ancestors().any(|parent| {
            parent == packs
                || cfg!(windows)
                    && parent
                        .as_os_str()
                        .as_encoded_bytes()
                        .eq_ignore_ascii_case(packs.as_os_str().as_encoded_bytes())
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capture outputs must be outside the project .nara/packs directory",
            ));
        }
    }
    Ok(())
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
        DiagnosticSeverity::Error,
        "shot",
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::cooked::{NpakCompression, NpakEntryKind, NpakError, NpakInput, write_npak};
    use nara_core::visual_verification::{Aov, CaptureViewOutput};

    fn archive(payload: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        let id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
        write_npak(
            &mut file,
            &[NpakInput::new(
                id,
                NpakEntryKind::Raw,
                payload,
                NpakCompression::None,
            )],
        )
        .unwrap();
        file
    }

    #[test]
    fn rejects_invalid_toc_before_copying_archive() {
        use std::io::{SeekFrom, Write as _};

        let mut source = archive(b"valid payload");
        let budget = source.metadata().unwrap().len();
        // The last byte of the TOC row precedes the four-byte empty path index.
        source.seek(SeekFrom::End(-5)).unwrap();
        source.write_all(&[0xff]).unwrap();
        assert!(matches!(
            validate_snapshot_source(&source, budget),
            Err(NpakError::InvalidEntry { .. })
        ));
    }

    #[test]
    fn rejects_archive_over_snapshot_budget() {
        let source = archive(b"payload");
        let len = source.metadata().unwrap().len();
        assert_eq!(validate_snapshot_source(&source, len).unwrap(), len);
        assert!(
            validate_snapshot_source(&source, len - 1)
                .unwrap_err()
                .to_string()
                .contains("byte limit")
        );
    }

    #[test]
    fn snapshot_copy_can_stop_after_one_chunk() {
        let mut source = archive(&vec![0; SNAPSHOT_CHUNK_BYTES * 2]);
        let len = validate_snapshot_source(&source, MAX_SNAPSHOT_BYTES).unwrap();
        let mut destination = Vec::new();
        let mut calls = 0;
        let error = copy_snapshot(&mut source, &mut destination, len, &mut || {
            calls += 1;
            calls > 1
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(destination.len(), SNAPSHOT_CHUNK_BYTES);
    }

    #[test]
    fn pack_protection_checks_secondary_views_and_aovs() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let packs = root.join(".nara/packs");
        let neighbor = root.join(".nara/packs-preview");
        std::fs::create_dir_all(&packs).unwrap();
        std::fs::create_dir(&neighbor).unwrap();
        let mut outputs = CaptureOutputPlan {
            views: vec![
                CaptureViewOutput {
                    out: root.join("main.png"),
                    aovs: Default::default(),
                },
                CaptureViewOutput {
                    out: neighbor.join("detail.png"),
                    aovs: Default::default(),
                },
            ],
        };
        assert!(protect_project_packs(&root, &outputs).is_ok());
        outputs.views[1]
            .aovs
            .insert(Aov::Depth, packs.join("detail.depth.png"));
        assert!(protect_project_packs(&root, &outputs).is_err());
        outputs.views[1].aovs.clear();
        outputs.views[1].out = packs.join("detail.png");
        assert!(protect_project_packs(&root, &outputs).is_err());
    }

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
