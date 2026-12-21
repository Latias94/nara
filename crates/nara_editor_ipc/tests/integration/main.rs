#![cfg(all(
    feature = "server",
    any(target_os = "linux", target_os = "macos", windows)
))]

mod editor_control;
mod mcp_editor_ipc_e2e;
mod paired_redo;
