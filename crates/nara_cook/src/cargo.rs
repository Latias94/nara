use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    num::NonZeroU32,
    path::{self, Path, PathBuf},
    process::ExitStatus,
};

use nara_core::{Diagnostic, DiagnosticSeverity, SourceLoc};
use nara_core::{
    fs::CanonicalPath,
    vfs::{same_path, strip_verbatim_prefix},
};
use serde::{Deserialize, Deserializer};
use thiserror::Error;

use crate::process::{OutputLine, OutputStream, ProjectTrust, SupervisedProcess};

/// Whether Cargo may create or change the workspace lockfile.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LockfilePolicy {
    #[default]
    Locked,
    Unlocked,
}

impl LockfilePolicy {
    fn append_argument(self, arguments: &mut Vec<OsString>) {
        if self == Self::Locked {
            arguments.push("--locked".into());
        }
    }
}

/// Selects one binary from a package for an incremental Cargo build.
#[derive(Debug, Clone, Copy)]
pub struct BuildRequest<'paths> {
    pub project_dir: &'paths Path,
    /// The selected package's manifest within `project_dir`, absolute or relative to that root.
    pub manifest_path: &'paths Path,
    pub package: &'paths str,
    pub binary: &'paths str,
    /// Cargo target. Defaults to `host-tuple` regardless of the project's default build target.
    pub target: Option<&'paths str>,
    pub features: &'paths [&'paths str],
    pub release: bool,
    pub no_default_features: bool,
    pub lockfile: LockfilePolicy,
    /// Optional operation-owned directory for final artifacts. Cargo's build cache stays in place.
    pub artifact_directory: Option<&'paths Path>,
}

impl<'paths> BuildRequest<'paths> {
    pub fn new(project_dir: &'paths Path, package: &'paths str, binary: &'paths str) -> Self {
        Self {
            project_dir,
            manifest_path: Path::new("Cargo.toml"),
            package,
            binary,
            target: None,
            features: &[],
            release: false,
            no_default_features: false,
            lockfile: LockfilePolicy::Unlocked,
            artifact_directory: None,
        }
    }

    pub fn canonical_manifest(&self, directory: &Path) -> Result<PathBuf, BuildError> {
        let directory = CanonicalPath::resolve_existing(directory)?;
        let manifest =
            CanonicalPath::resolve_existing(&directory.join_portable(self.manifest_path))?;
        if !directory.contains(&manifest) {
            return Err(BuildError::ManifestOutsideProject);
        }
        Ok(manifest.into_path_buf())
    }

    pub(crate) fn append_resolution_arguments(&self, arguments: &mut Vec<OsString>) {
        self.lockfile.append_argument(arguments);
        if self.no_default_features {
            arguments.push("--no-default-features".into());
        }
        if !self.features.is_empty() {
            arguments.push(format!("--features={}", self.features.join(",")).into());
        }
    }
}

#[derive(Debug)]
pub enum BuildEvent {
    Output(OutputLine),
    Diagnostic {
        package_id: String,
        diagnostic: BuildDiagnostic,
    },
}

#[derive(Debug, Deserialize)]
pub struct BuildDiagnostic {
    pub level: String,
    pub message: String,
    #[serde(default, deserialize_with = "diagnostic_code")]
    pub code: Option<String>,
    pub rendered: Option<String>,
    pub spans: Vec<DiagnosticSpan>,
    pub children: Vec<BuildDiagnostic>,
}

impl BuildDiagnostic {
    /// Projects Cargo's diagnostic onto the common diagnostics record.
    #[must_use]
    pub fn diagnostic(&self) -> Diagnostic {
        let severity = match self.level.as_str() {
            "error" | "failure-note" | "error: internal compiler error" => {
                DiagnosticSeverity::Error
            }
            "warning" => DiagnosticSeverity::Warning,
            _ => DiagnosticSeverity::Info,
        };
        let location = self
            .spans
            .iter()
            .find(|span| span.is_primary)
            .map(|span| SourceLoc {
                path: span.file_name.clone(),
                line_column: u32::try_from(span.line_start)
                    .ok()
                    .and_then(NonZeroU32::new)
                    .zip(
                        u32::try_from(span.column_start)
                            .ok()
                            .and_then(NonZeroU32::new),
                    ),
            });
        Diagnostic {
            severity,
            code: self.code.clone(),
            message: self.message.clone(),
            location,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DiagnosticSpan {
    /// The Rust compiler's path, which may be relative to the Cargo workspace.
    pub file_name: PathBuf,
    pub line_start: usize,
    pub line_end: usize,
    pub column_start: usize,
    pub column_end: usize,
    pub is_primary: bool,
    pub label: Option<String>,
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("running Cargo requires a trusted project")]
    UntrustedProject,
    #[error("the Cargo manifest must be in the selected project directory")]
    ManifestOutsideProject,
    #[error("could not run the Cargo build: {0}")]
    Io(#[from] io::Error),
    #[error("Cargo build failed ({0})")]
    Failed(ExitStatus),
    #[error("the Cargo build was interrupted")]
    Interrupted,
    #[error("Cargo exited successfully without reporting a successful build completion")]
    Incomplete,
    #[error("Cargo did not report an executable for binary {0:?}")]
    MissingExecutable(String),
    #[error("Cargo reported multiple executable paths for binary {0:?}")]
    AmbiguousExecutable(String),
    #[error("Cargo reported a relative executable path: {0}")]
    RelativeExecutable(PathBuf),
    #[error("Cargo metadata failed ({0})")]
    MetadataFailed(ExitStatus),
    #[error("could not read Cargo build directory: {0}")]
    Metadata(#[from] serde_json::Error),
    #[error("could not get the Rust toolchain version ({0})")]
    RustcVersionFailed(ExitStatus),
    #[error("Cargo produced an executable outside the operation's artifact directory: {0}")]
    ArtifactOutsideDirectory(PathBuf),
}

/// Runs Cargo in the project directory and delivers diagnostics and text as they arrive. Returns
/// the executable reported for the selected package and binary after a successful build.
pub fn build(
    request: &BuildRequest<'_>,
    trust: ProjectTrust,
    emit: impl FnMut(BuildEvent),
) -> Result<PathBuf, BuildError> {
    build_interruptible(request, trust, || false, emit)
}

/// Runs Cargo like [`build`] and shuts down its process tree when `stop` requests cancellation.
pub fn build_interruptible(
    request: &BuildRequest<'_>,
    trust: ProjectTrust,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<PathBuf, BuildError> {
    build_interruptible_in_profile(request, None, &[], trust, stop, emit)
        .map(|artifact| artifact.executable)
}

pub(crate) struct BuildArtifact {
    pub(crate) executable: PathBuf,
    #[cfg(feature = "web-export")]
    pub(crate) opt_level: Option<String>,
    #[cfg(feature = "delivery")]
    pub(crate) features: Vec<String>,
}

pub(crate) fn build_interruptible_in_profile(
    request: &BuildRequest<'_>,
    profile: Option<&str>,
    rustc_args: &[&str],
    trust: ProjectTrust,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<BuildArtifact, BuildError> {
    if trust != ProjectTrust::Trusted {
        return Err(BuildError::UntrustedProject);
    }
    if stop() {
        return Err(BuildError::Interrupted);
    }
    let directory = request.project_dir.canonicalize()?;
    let manifest = request.canonical_manifest(&directory)?;
    let cargo = cargo_executable()?;
    let target = request.target.unwrap_or("host-tuple");
    let subcommand = if rustc_args.is_empty() {
        "build"
    } else {
        "rustc"
    };
    let mut arguments: Vec<OsString> = vec![
        subcommand.into(),
        "--message-format=json".into(),
        format!("--target={target}").into(),
        "--manifest-path".into(),
        strip_verbatim_prefix(&manifest).as_os_str().to_owned(),
        format!("--package={}", request.package).into(),
        format!("--bin={}", request.binary).into(),
    ];
    if let Some(profile) = profile {
        arguments.extend(["--profile".into(), profile.into()]);
    } else if request.release {
        arguments.push("--release".into());
    }
    request.append_resolution_arguments(&mut arguments);
    let artifact_directory = request
        .artifact_directory
        .map(CanonicalPath::resolve_existing)
        .transpose()?;
    if let Some(artifacts) = &artifact_directory {
        let metadata = workspace_metadata(
            &directory,
            &manifest,
            &cargo,
            request.lockfile,
            &mut stop,
            &mut emit,
        )?;
        let build_dir = metadata
            .build_directory
            .unwrap_or(metadata.target_directory);
        let build_dir = strip_verbatim_prefix(&build_dir);
        let build_dir = build_dir.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Cargo build directory is not UTF-8",
            )
        })?;
        let setting = toml::Value::String(build_dir.to_owned());
        arguments.push(format!("--config=build.build-dir={setting}").into());
        arguments.extend([
            OsString::from("--target-dir"),
            artifacts.for_external_tool().as_os_str().to_owned(),
        ]);
    }
    if !rustc_args.is_empty() {
        arguments.push("--".into());
        arguments.extend(rustc_args.iter().map(OsString::from));
    }

    let mut messages = BuildMessages::new(&manifest, request.binary);
    let mut interrupted = false;
    let status = SupervisedProcess::spawn(&directory, &cargo, &arguments)?.wait(
        || {
            interrupted = interrupted || stop();
            interrupted
        },
        &mut |line| messages.push(line, &mut emit),
    )?;
    if interrupted {
        return Err(BuildError::Interrupted);
    }
    #[cfg(feature = "web-export")]
    let opt_level = messages.opt_level.take();
    #[cfg(feature = "delivery")]
    let features = std::mem::take(&mut messages.features);
    let executable = messages.finish(status)?;
    if let Some(artifacts) = artifact_directory
        && !artifacts.contains(&CanonicalPath::resolve_existing(&executable)?)
    {
        return Err(BuildError::ArtifactOutsideDirectory(executable));
    }
    Ok(BuildArtifact {
        executable,
        #[cfg(feature = "web-export")]
        opt_level,
        #[cfg(feature = "delivery")]
        features,
    })
}

#[derive(Deserialize)]
pub(crate) struct CargoWorkspace {
    pub(crate) build_directory: Option<PathBuf>,
    pub(crate) target_directory: PathBuf,
    #[cfg(feature = "delivery")]
    pub(crate) workspace_root: PathBuf,
}

pub(crate) fn workspace_metadata(
    directory: &Path,
    manifest: &Path,
    cargo: &Path,
    lockfile: LockfilePolicy,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<CargoWorkspace, BuildError> {
    let mut arguments = [
        "metadata",
        "--format-version=1",
        "--no-deps",
        "--manifest-path",
    ]
    .map(OsString::from)
    .to_vec();
    arguments.push(strip_verbatim_prefix(manifest).as_os_str().to_owned());
    lockfile.append_argument(&mut arguments);
    let mut interrupted = false;
    let (status, output) = crate::process::capture_stdout(
        directory,
        cargo,
        &arguments,
        8 * 1024 * 1024,
        || {
            interrupted = interrupted || stop();
            interrupted
        },
        |line| emit(BuildEvent::Output(line)),
    )?;
    if interrupted || stop() {
        return Err(BuildError::Interrupted);
    }
    if !status.success() {
        return Err(BuildError::MetadataFailed(status));
    }
    Ok(serde_json::from_slice(&output)?)
}

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum CargoMessage {
    CompilerArtifact {
        manifest_path: PathBuf,
        target: CargoTarget,
        executable: Option<PathBuf>,
        #[cfg(feature = "web-export")]
        profile: Option<CargoArtifactProfile>,
        #[cfg(feature = "delivery")]
        #[serde(default)]
        features: Vec<String>,
    },
    CompilerMessage {
        package_id: String,
        message: BuildDiagnostic,
    },
    BuildFinished {
        success: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
}

#[cfg(feature = "web-export")]
#[derive(Deserialize)]
struct CargoArtifactProfile {
    opt_level: String,
}

struct BuildMessages<'selection> {
    manifest: &'selection Path,
    binary: &'selection str,
    executable: Option<PathBuf>,
    #[cfg(feature = "web-export")]
    opt_level: Option<String>,
    #[cfg(feature = "delivery")]
    features: Vec<String>,
    ambiguous: bool,
    successful: bool,
}

impl<'selection> BuildMessages<'selection> {
    fn new(manifest: &'selection Path, binary: &'selection str) -> Self {
        Self {
            manifest,
            binary,
            executable: None,
            #[cfg(feature = "web-export")]
            opt_level: None,
            #[cfg(feature = "delivery")]
            features: Vec::new(),
            ambiguous: false,
            successful: false,
        }
    }

    fn push(&mut self, line: OutputLine, emit: &mut impl FnMut(BuildEvent)) {
        if line.stream == OutputStream::Stderr {
            emit(BuildEvent::Output(line));
            return;
        }
        match serde_json::from_str::<CargoMessage>(&line.text) {
            Ok(CargoMessage::CompilerArtifact {
                manifest_path,
                target,
                executable: Some(executable),
                #[cfg(feature = "web-export")]
                profile,
                #[cfg(feature = "delivery")]
                mut features,
            }) if target.name == self.binary
                && target.kind.iter().any(|kind| kind == "bin")
                && CanonicalPath::resolve_existing(&manifest_path)
                    .is_ok_and(|path| same_path(&path, self.manifest)) =>
            {
                if let Some(previous) = &self.executable {
                    self.ambiguous |= !same_path(previous, &executable);
                } else {
                    self.executable = Some(executable);
                    #[cfg(feature = "web-export")]
                    {
                        self.opt_level = profile.map(|profile| profile.opt_level);
                    }
                    #[cfg(feature = "delivery")]
                    {
                        features.sort_unstable();
                        self.features = features;
                    }
                }
            }
            Ok(CargoMessage::CompilerMessage {
                package_id,
                message,
            }) => {
                emit(BuildEvent::Diagnostic {
                    package_id,
                    diagnostic: message,
                });
            }
            Ok(CargoMessage::BuildFinished { success }) => self.successful = success,
            Ok(_) => {}
            Err(_) => emit(BuildEvent::Output(line)),
        }
    }

    fn finish(self, status: ExitStatus) -> Result<PathBuf, BuildError> {
        if !status.success() {
            return Err(BuildError::Failed(status));
        }
        if !self.successful {
            return Err(BuildError::Incomplete);
        }
        if self.ambiguous {
            return Err(BuildError::AmbiguousExecutable(self.binary.to_owned()));
        }
        let executable = self
            .executable
            .ok_or_else(|| BuildError::MissingExecutable(self.binary.to_owned()))?;
        if !executable.is_absolute() {
            return Err(BuildError::RelativeExecutable(executable));
        }
        Ok(executable)
    }
}

fn diagnostic_code<'input, D: Deserializer<'input>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    struct Code {
        code: String,
    }
    Ok(Option::<Code>::deserialize(deserializer)?.map(|code| code.code))
}

pub fn cargo_executable() -> io::Result<PathBuf> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    program_path(&cargo)
}

#[cfg(feature = "delivery")]
pub(crate) fn rustc_executable() -> io::Result<PathBuf> {
    if let Some(rustc) = env::var_os("RUSTC").or_else(|| env::var_os("CARGO_BUILD_RUSTC")) {
        return program_path(&rustc);
    }
    let sibling = cargo_executable()
        .ok()
        .map(|cargo| cargo.with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" }));
    sibling
        .filter(|path| path.is_file())
        .map_or_else(|| program_path(OsStr::new("rustc")), Ok)
}

#[cfg(feature = "delivery")]
pub(crate) fn rustc_version(
    project: &Path,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<String, BuildError> {
    let mut interrupted = false;
    let (status, output) = crate::process::capture_stdout(
        project,
        &rustc_executable()?,
        &["--version".into()],
        4096,
        || {
            interrupted = interrupted || stop();
            interrupted
        },
        |line| emit(BuildEvent::Output(line)),
    )?;
    if interrupted || stop() {
        return Err(BuildError::Interrupted);
    }
    if !status.success() {
        return Err(BuildError::RustcVersionFailed(status));
    }
    let version = String::from_utf8_lossy(&output);
    let version = version.trim();
    if version.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "rustc returned no version").into());
    }
    Ok(version.into())
}

pub fn program_path(program: &OsStr) -> io::Result<PathBuf> {
    let path = Path::new(program);
    if path.file_name() != Some(program) {
        return path::absolute(path);
    }
    let mut name = path.to_path_buf();
    if cfg!(windows) && name.extension().is_none() {
        name.set_extension(env::consts::EXE_EXTENSION);
    }
    let search = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&search)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(&name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("could not find {name:?} on PATH"),
            )
        })
}

#[cfg(test)]
mod tests;
