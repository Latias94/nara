//! Locates the offscreen helper and dispatches scene captures.

#[cfg(feature = "delivery")]
mod capture;
#[cfg(feature = "delivery")]
pub(crate) use capture::preview;
#[cfg(feature = "delivery")]
pub use capture::{
    ArchiveSelection, AuxiliaryMode, AuxiliaryShot, ShotOptions, ShotReport, UiPreviewShotOptions,
    UiPreviewShotReport, budget_capture_report, capture_auxiliary, capture_project,
    capture_ui_preview,
};

use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use nara_cook::cargo::program_path;

use super::diagnostics::Diagnostic;

pub(super) fn find_helper(explicit: Option<&Path>) -> Result<PathBuf, Box<Diagnostic>> {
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
        program_path(OsStr::new(&basename)).map_err(|_| {
            missing_helper(
                "Could not find nara-shot. Set --helper or NARA_SHOT_BIN if installed separately.",
            )
        })?
    };
    if !candidate.is_file() {
        return Err(missing_helper(format!(
            "No nara-shot executable at {}.",
            candidate.display()
        )));
    }
    candidate
        .canonicalize()
        .map_err(|error| missing_helper(error.to_string()))
}

fn missing_helper(message: impl std::fmt::Display) -> Box<Diagnostic> {
    Box::new(Diagnostic::error(
        "nara.shot.helper_missing",
        "shot",
        format!("{message} Build it with `cargo build --locked -p nara_shot --bin nara-shot`."),
    ))
}
