mod compact_asset_reference;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod editor_control;
#[cfg(any(unix, windows))]
mod editor_session;
mod inspector;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod mcp_editor_ipc_e2e;
mod outliner;
#[cfg(any(unix, windows))]
mod project_authoring;
#[cfg(any(unix, windows))]
mod redo_reload;
mod value_draft;
mod viewport2d;
mod viewport3d;
