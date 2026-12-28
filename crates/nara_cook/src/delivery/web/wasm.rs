use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::GzEncoder};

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
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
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
        optimize(project, &wasm, executable, stop, emit)?;
        Some(version)
    } else {
        None
    };
    let validated = validate_startup(staging)?;
    let bytes = validated.len() as u64;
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
    fs::write(page, html.replacen("{wasm_bytes}", &bytes.to_string(), 1))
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
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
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
    let metadata = fs::symlink_metadata(path)
        .ok()
        .filter(|m| !nara_core::fs::is_link(m) && m.is_file() && m.len() > 0);
    if metadata.as_ref().is_some_and(|m| m.len() > limit as u64) {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("{} exceeds {limit} bytes", path.display()),
        )
        .into());
    }
    metadata
        .map(|metadata| metadata.len())
        .ok_or_else(|| DeliveryError::IncompleteWebBundle(path.to_owned()))
}

fn compress(
    mut encoder: impl Read,
    path: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<u64, DeliveryError> {
    check_export_stop(stop)?;
    let mut output = File::create_new(path)?;
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut bytes = 0;
    loop {
        check_export_stop(stop)?;
        let count = encoder.read(&mut buffer)?;
        if count == 0 {
            return Ok(bytes);
        }
        output.write_all(&buffer[..count])?;
        bytes += count as u64;
    }
}

#[cfg(test)]
mod tests;
