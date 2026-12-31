use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::GzEncoder};
use nara_core::fs::SafeDir;
#[cfg(test)]
use std::fs::File;

use crate::{
    cargo::{BuildEvent, program_path},
    process::run_tool,
};

use super::{
    DeliveryError, GAME_WASM, capture_tool, check_export_stop, validate_startup, wait_for_tool,
};
use crate::delivery::{PrecompressedWasm, WebWasmReport};

pub(super) const BROTLI_WASM: &str = "game_bg.wasm.br";
pub(super) const GZIP_WASM: &str = "game_bg.wasm.gz";
const WASM_OPT: &str = "wasm-opt";
const OPTIMIZER_ENV: &str = "NARA_WASM_OPT";
const BUFFER_SIZE: usize = 64 * 1024;
const BROTLI_QUALITY: u32 = 9;
const BROTLI_WINDOW: u32 = 22;

pub(in crate::delivery) struct StagedWasm {
    bytes: u64,
    optimizer_version: Option<String>,
    brotli: u64,
    gzip: u64,
}

impl StagedWasm {
    pub(in crate::delivery) fn report(&self, output: &Path) -> WebWasmReport {
        WebWasmReport {
            bytes: self.bytes,
            optimized: self.optimizer_version.is_some(),
            wasm_opt_version: self.optimizer_version.clone(),
            brotli: PrecompressedWasm {
                path: output.join(BROTLI_WASM),
                bytes: self.brotli,
            },
            gzip: PrecompressedWasm {
                path: output.join(GZIP_WASM),
                bytes: self.gzip,
            },
        }
    }
}

pub(super) fn resolve_optimizer() -> Result<Option<PathBuf>, DeliveryError> {
    find_optimizer(env::var_os(OPTIMIZER_ENV))
}

pub(super) fn bindgen_arguments(
    input: &Path,
    staging: &Path,
    has_optimizer: bool,
) -> Vec<OsString> {
    let mut args = vec!["--target".into(), "web".into(), "--no-typescript".into()];
    if !has_optimizer {
        args.extend(["--remove-name-section", "--remove-producers-section"].map(OsString::from));
    }
    args.extend([
        "--out-dir".into(),
        nara_core::vfs::strip_verbatim_prefix(staging)
            .as_os_str()
            .to_owned(),
        "--out-name".into(),
        "game".into(),
        nara_core::vfs::strip_verbatim_prefix(input)
            .as_os_str()
            .to_owned(),
    ]);
    args
}

pub(super) fn stage(
    project: &Path,
    staging: &Path,
    optimizer: Option<&Path>,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<StagedWasm, DeliveryError> {
    let wasm = staging.join(GAME_WASM);
    let optimizer_version = if let Some(executable) = optimizer {
        let version = capture_tool(
            WASM_OPT,
            project,
            executable,
            &["--version".into()],
            stop,
            emit,
        )?;
        let version = String::from_utf8_lossy(&version).trim().to_owned();
        if version.is_empty() {
            return Err(DeliveryError::WebToolIo {
                tool: WASM_OPT,
                source: io::Error::new(io::ErrorKind::InvalidData, "wasm-opt returned no version"),
            });
        }
        super::super::archive_io::preflight(
            staging,
            super::allocation(artifact_size(&wasm)?)
                .saturating_mul(3)
                .saturating_add(super::MAX_HTML_BYTES as u64),
        )?;
        optimize(project, &wasm, executable, stop, emit)?;
        Some(version)
    } else {
        None
    };
    let validated = validate_startup(staging)?;
    let bytes = validated.len() as u64;
    // Both compressed variants coexist with the input and the atomic page rewrite.
    super::super::archive_io::preflight(
        staging,
        super::allocation(bytes)
            .saturating_mul(3)
            .saturating_add(super::MAX_HTML_BYTES as u64),
    )?;
    record_wasm_size(staging, bytes)?;
    Ok(StagedWasm {
        bytes,
        optimizer_version,
        brotli: compress(
            brotli::CompressorReader::new(
                validated.as_slice(),
                BUFFER_SIZE,
                BROTLI_QUALITY,
                BROTLI_WINDOW,
            ),
            &staging.join(BROTLI_WASM),
            stop,
        )?,
        gzip: compress(
            GzEncoder::new(validated.as_slice(), Compression::best()),
            &staging.join(GZIP_WASM),
            stop,
        )?,
    })
}

// The template puts the size before any user-supplied title or boot module.
fn record_wasm_size(staging: &Path, bytes: u64) -> io::Result<()> {
    let page = staging.join("index.html");
    let html = super::read_text(&page, super::MAX_HTML_BYTES)?;
    let html = html.replacen("{wasm_bytes}", &bytes.to_string(), 1);
    SafeDir::open_root(staging)?.write_atomic("index.html", html.as_bytes(), true)
}

fn find_optimizer(override_path: Option<OsString>) -> Result<Option<PathBuf>, DeliveryError> {
    let program = override_path.as_deref().unwrap_or(OsStr::new(WASM_OPT));
    match program_path(program) {
        Ok(executable) => Ok(Some(executable)),
        Err(error) if override_path.is_none() && error.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(source) => Err(DeliveryError::WebToolIo {
            tool: WASM_OPT,
            source,
        }),
    }
}

fn optimize(
    project: &Path,
    wasm: &Path,
    executable: &Path,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<(), DeliveryError> {
    let parent = wasm
        .parent()
        .ok_or_else(|| io::Error::other("Wasm output has no parent"))?;
    let temporary = tempfile::tempdir_in(parent)?;
    let optimized = temporary.path().join(GAME_WASM);
    let mut arguments: Vec<OsString> = vec![
        nara_core::vfs::strip_verbatim_prefix(wasm)
            .as_os_str()
            .into(),
        "-o".into(),
        nara_core::vfs::strip_verbatim_prefix(&optimized)
            .as_os_str()
            .into(),
    ];
    // Keep the final size pass identical for standalone projects and gallery examples.
    arguments.extend(
        include_str!("wasm-opt.txt")
            .split_whitespace()
            .map(OsString::from),
    );
    wait_for_tool(WASM_OPT, stop, |stop| {
        let status = run_tool(project, executable, &arguments, stop, |line| {
            emit(BuildEvent::Output(line));
        })?;
        Ok((status, ()))
    })?;
    artifact_size(&optimized)?;
    fs::rename(optimized, wasm)?;
    Ok(())
}

pub(super) fn artifact_size(path: &Path) -> Result<u64, DeliveryError> {
    let limit = if path.ends_with(super::GAME_JS) {
        super::MAX_JS_BYTES
    } else {
        super::MAX_WASM_BYTES
    };
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(DeliveryError::IncompleteWebBundle(path.to_owned()));
        }
        Err(error) => return Err(error.into()),
    };
    if nara_core::fs::is_link(&metadata) || !metadata.is_file() || metadata.len() == 0 {
        return Err(DeliveryError::IncompleteWebBundle(path.to_owned()));
    }
    if metadata.len() > limit as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("{} exceeds {limit} bytes", path.display()),
        )
        .into());
    }
    Ok(metadata.len())
}

fn compress(
    mut encoder: impl Read,
    path: &Path,
    stop: &mut dyn FnMut() -> bool,
) -> Result<u64, DeliveryError> {
    compress_stream(&mut encoder, path, stop)
}

fn compress_stream(
    encoder: &mut dyn Read,
    path: &Path,
    stop: &mut dyn FnMut() -> bool,
) -> Result<u64, DeliveryError> {
    check_export_stop(stop)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing compression directory"))?;
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::other("missing compression filename"))?;
    let directory = SafeDir::open_root(parent)?;
    let mut output = directory.stage_file(true)?;
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut bytes = 0;
    loop {
        check_export_stop(stop)?;
        let count = encoder.read(&mut buffer)?;
        if count == 0 {
            check_export_stop(stop)?;
            output.publish(name, false)?;
            return Ok(bytes);
        }
        output.file().write_all(&buffer[..count])?;
        bytes += count as u64;
    }
}

#[test]
fn cancelled_compression_leaves_no_partial_variant_or_staging_file() {
    let root = tempfile::tempdir().unwrap();
    let mut polls = 0;
    let result = compress(&b"wasm"[..], &root.path().join(GZIP_WASM), &mut || {
        polls += 1;
        polls == 3
    });
    assert!(matches!(result, Err(DeliveryError::ExportInterrupted)));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn size_rewrite_rejects_a_linked_page() {
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, "{wasm_bytes}").unwrap();
    std::os::unix::fs::symlink(&outside, root.path().join("index.html")).unwrap();
    assert!(record_wasm_size(root.path(), 42).is_err());
    assert_eq!(fs::read_to_string(outside).unwrap(), "{wasm_bytes}");
}

#[cfg(test)]
mod tests;
