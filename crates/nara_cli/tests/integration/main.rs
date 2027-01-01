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
