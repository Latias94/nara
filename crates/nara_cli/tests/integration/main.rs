#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(feature = "delivery")]
mod bake_lighting;
mod clean_cli;
mod cli_json;
mod discovery;
#[cfg(feature = "delivery")]
mod heightfield;
mod mcp_cli;
mod mcp_editor_ipc;
mod probe;
mod process;
mod replay_cli;
mod runtime_budget;
mod session_args;
mod ui_compile;
#[cfg(feature = "delivery")]
mod workflow_cli;

use probe::install_probe;

/// Matches the physical path `std::env::current_dir()` returns inside a spawned
/// CLI child process (on Unix `getcwd(3)` resolves symlinks such as macOS
/// `/var` -> `/private/var`, whereas Windows keeps standard drive paths without
/// `\\?\`).
pub(crate) fn canonical_cwd(path: &std::path::Path) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}
