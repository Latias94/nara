//! Cargo profile selection, target probing and external Web tool execution.

use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use super::{DeliveryError, TARGET, check_export_stop, read_text};
use crate::{
    cargo::{
        BuildDiagnostic, BuildEvent, BuildRequest, cargo_executable, program_path, rustc_executable,
    },
    process::capture_stdout,
};

const WASM_PROFILE: &str = "wasm-release";

pub(super) fn web_cargo_profile(manifest: &toml::Value) -> Option<&'static str> {
    manifest
        .get("profile")?
        .get(WASM_PROFILE)
        .map(|_| WASM_PROFILE)
}

pub(super) fn build_profile(
    workspace: &Path,
    package: &str,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<Option<&'static str>, DeliveryError> {
    let manifest_path = workspace.join("Cargo.toml");
    let manifest: toml::Value = toml::from_str(&read_text(
        &manifest_path,
        nara_manifest::MANIFEST_BYTE_LIMIT as usize,
    )?)
    .map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", manifest_path.display()),
        )
    })?;
    let profile = web_cargo_profile(&manifest);
    if profile.is_none() {
        emit(BuildEvent::Diagnostic {
            package_id: package.to_owned(),
            diagnostic: BuildDiagnostic {
                level: "warning".into(),
                message: "The Cargo workspace has no [profile.wasm-release]. Using the release profile for web export.".into(),
                code: Some("wasm_release_profile_missing".into()),
                rendered: None,
                spans: Vec::new(),
                children: Vec::new(),
            },
        });
    }
    Ok(profile)
}

pub(in crate::delivery) fn preflight(
    request: &BuildRequest<'_>,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<PathBuf, DeliveryError> {
    check_target(request.project_dir, stop, emit)?;
    let required = dependency_version(request, stop, emit)?;
    find_bindgen(request.project_dir, required, stop, emit)
}

fn check_target(
    project: &Path,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<(), DeliveryError> {
    let rustc = rustc_executable().map_err(|source| DeliveryError::WebToolIo {
        tool: "rustc",
        source,
    })?;
    let output = capture_tool(
        "rustc",
        project,
        &rustc,
        &[
            "--print=target-libdir".into(),
            format!("--target={TARGET}").into(),
        ],
        stop,
        emit,
    )?;
    let libdir = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(&output);
    #[cfg(unix)]
    let libdir = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(libdir);
    #[cfg(not(unix))]
    let libdir = std::str::from_utf8(libdir).map_err(|error| DeliveryError::WebToolIo {
        tool: "rustc",
        source: io::Error::new(io::ErrorKind::InvalidData, error),
    })?;
    if !has_standard_library(Path::new(libdir)).map_err(|source| DeliveryError::WebToolIo {
        tool: "rustc",
        source,
    })? {
        return Err(DeliveryError::MissingWebTarget);
    }
    Ok(())
}

fn has_standard_library(libdir: &Path) -> io::Result<bool> {
    let entries = match fs::read_dir(libdir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut candidates = Vec::new();
    let mut read_error = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                read_error.get_or_insert(error);
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.starts_with(b"libstd-") && name.ends_with(b".rlib") {
            candidates.push(entry.path());
        }
    }
    candidates.sort_unstable();
    let mut candidate_error = None;
    for path in candidates {
        match path.metadata() {
            Ok(meta) if meta.is_file() => return Ok(true),
            Ok(_) => {}
            Err(error) => {
                candidate_error.get_or_insert(error);
            }
        }
    }
    candidate_error.or(read_error).map_or(Ok(false), Err)
}

fn dependency_version(
    request: &BuildRequest<'_>,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<String, DeliveryError> {
    let project = request.project_dir;
    let manifest = request.canonical_manifest(project)?;
    let cargo = cargo_executable().map_err(|source| DeliveryError::WebToolIo {
        tool: "cargo tree",
        source,
    })?;
    let mut arguments = [
        "tree",
        "--edges=normal,no-proc-macro",
        "--prefix=none",
        "--format={p}",
        "--color=never",
        "--manifest-path",
    ]
    .map(OsString::from)
    .to_vec();
    arguments.push(
        nara_core::vfs::strip_verbatim_prefix(&manifest)
            .as_os_str()
            .to_owned(),
    );
    arguments.push(format!("--package={}", request.package).into());
    arguments.push(format!("--target={TARGET}").into());
    request.append_resolution_arguments(&mut arguments);
    let output = capture_tool("cargo tree", project, &cargo, &arguments, stop, emit)?;
    resolved_bindgen_version(&String::from_utf8_lossy(&output)).map(str::to_owned)
}

pub(super) fn resolved_bindgen_version(output: &str) -> Result<&str, DeliveryError> {
    let versions: BTreeSet<_> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            if fields.next()? != "wasm-bindgen" {
                return None;
            }
            fields.next()?.strip_prefix('v')
        })
        .collect();
    if let Some(&version) = versions.first()
        && versions.len() == 1
    {
        return Ok(version);
    }
    let found = if versions.is_empty() {
        "none".to_owned()
    } else {
        versions.into_iter().collect::<Vec<_>>().join(", ")
    };
    Err(DeliveryError::WasmBindgenDependency { found })
}

fn find_bindgen(
    project: &Path,
    required: String,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<PathBuf, DeliveryError> {
    let bindgen = match program_path(OsStr::new("wasm-bindgen")) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(DeliveryError::MissingWasmBindgen { required });
        }
        Err(source) => {
            return Err(DeliveryError::WebToolIo {
                tool: "wasm-bindgen",
                source,
            });
        }
    };
    let output = capture_tool(
        "wasm-bindgen --version",
        project,
        &bindgen,
        &["--version".into()],
        stop,
        emit,
    )?;
    let installed = String::from_utf8_lossy(&output);
    let installed = installed.trim();
    if installed.strip_prefix("wasm-bindgen ") != Some(required.as_str()) {
        return Err(DeliveryError::WasmBindgenVersion {
            required,
            installed: installed.to_owned(),
        });
    }
    Ok(bindgen)
}

pub(super) fn capture_tool(
    tool: &'static str,
    project: &Path,
    executable: &Path,
    arguments: &[OsString],
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<Vec<u8>, DeliveryError> {
    wait_for_tool(tool, stop, |stop| {
        capture_stdout(
            project,
            executable,
            arguments,
            8 * 1024 * 1024,
            stop,
            |line| {
                emit(BuildEvent::Output(line));
            },
        )
    })
}

pub(super) fn wait_for_tool<T>(
    tool: &'static str,
    stop: &mut dyn FnMut() -> bool,
    wait: impl FnOnce(&mut dyn FnMut() -> bool) -> io::Result<(ExitStatus, T)>,
) -> Result<T, DeliveryError> {
    check_export_stop(stop)?;
    let mut interrupted = false;
    let result = wait(&mut || {
        interrupted = interrupted || stop();
        interrupted
    });
    if interrupted || stop() {
        return Err(DeliveryError::ExportInterrupted);
    }
    let (status, output) = result.map_err(|source| DeliveryError::WebToolIo { tool, source })?;
    if !status.success() {
        return Err(DeliveryError::WebToolFailed { tool, status });
    }
    Ok(output)
}

#[test]
fn target_probe_distinguishes_missing_libraries_from_io_errors() {
    let root = tempfile::tempdir().unwrap();
    let lib = root.path().join("libstd-fixture.rlib");
    assert!(!has_standard_library(&lib).unwrap());
    fs::create_dir(&lib).unwrap();
    assert!(!has_standard_library(root.path()).unwrap());
    fs::remove_dir(&lib).unwrap();
    fs::write(&lib, b"fixture").unwrap();
    assert!(has_standard_library(root.path()).unwrap());
    assert!(has_standard_library(&lib).is_err());
}

#[cfg(unix)]
#[test]
fn target_probe_prefers_valid_library_to_broken_siblings() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    symlink("libstd-1.rlib", dir.join("libstd-1.rlib")).unwrap();
    symlink("missing", dir.join("libstd-0.rlib")).unwrap();
    assert_eq!(
        has_standard_library(dir).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    fs::write(dir.join("libstd-2.rlib"), b"fixture").unwrap();
    assert!(has_standard_library(dir).unwrap());
}
