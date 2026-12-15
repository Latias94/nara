#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(feature = "delivery")]
mod bake_lighting;
mod cli_json;
mod fixture_target;
#[cfg(feature = "delivery")]
mod heightfield;
mod mcp_cli;
mod mcp_editor_ipc;
mod replay_cli;
mod runtime_budget;
mod ui_compile;
#[cfg(feature = "delivery")]
mod workflow_cli;
