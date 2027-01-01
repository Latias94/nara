//! Project creation, data checks, Schema discovery, and standalone delivery.

#[cfg(feature = "replay")]
pub mod asset;
#[cfg(feature = "replay")]
pub mod clean;
mod external_tools;
#[cfg(feature = "replay")]
pub mod operation;
#[cfg(feature = "replay")]
pub mod session;
pub use external_tools::external_importers;
pub mod inspect;
#[cfg(feature = "replay")]
pub mod mcp;
pub mod project_tools;
pub mod replay;
#[cfg(feature = "replay")]
pub mod shot;
mod starter;
#[cfg(feature = "replay")]
pub mod verify;

pub use crate::dev_session::{
    DevAudioMode, DevLaunchConfig, DevLaunchMode, DevSafeAreaInsets, DevSession, DevSessionError,
    DevSessionSpec, DevSessionStop, MAX_STEP_FIXED_TICKS, SessionReadiness, catalog, codegen,
    events, ops, probe,
};

use nara_cook::project::read_manifest_config;
pub use nara_cook::{
    asset_ops,
    check::{CheckOptions, check_project, check_project_with_options},
    diagnostics,
    process::ProjectTrust,
    project::{
        AuthoringSession, CargoPackage, GAME_BINARY, ProjectCheckError, read_project_manifest,
        read_project_paths,
    },
    schema::{
        SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, builtin_subsystem_schemas,
        read_schema_cache, refresh_schema, refresh_schema_interruptible,
    },
};
pub use starter::{
    DESKTOP_FEATURE, StarterError, StarterTemplate, create_project, create_project_with_template,
};

#[cfg(feature = "delivery")]
pub use nara_cook::{
    delivery::{
        CookOptions, ExportOptions, ExportTarget, SharedDdcConfig, SharedDdcMode,
        export_project_for_target as export_project, export_project_with_shared_ddc,
    },
    project::resolve_export_profile,
};
#[cfg(feature = "delivery")]
pub use nara_manifest::ResolvedExportProfile;

/// Call after signalling cancellation and releasing any resources the worker needs.
/// A timeout leaves resource ownership on the exiting worker.
pub(crate) fn join_until<T>(
    worker: std::thread::JoinHandle<T>,
    deadline: std::time::Instant,
) -> std::io::Result<T> {
    while !worker.is_finished() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(2)));
    }
    worker
        .join()
        .map_err(|_| std::io::Error::other("workflow worker panicked"))
}

#[cfg(feature = "replay")]
fn sticky_cancellation(mut requested: impl FnMut() -> bool) -> impl FnMut() -> bool {
    let mut interrupted = false;
    move || {
        interrupted = interrupted || requested();
        interrupted
    }
}

#[cfg(all(test, feature = "replay"))]
#[test]
fn cancellation_latches_without_polling_the_source_again() {
    let mut polls = [false, true].into_iter();
    let mut stop = sticky_cancellation(|| polls.next().unwrap());
    assert!(!stop());
    assert!(stop());
    assert!(stop());
}
