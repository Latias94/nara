mod gpu;
mod window_chrome;
mod workspace;
use nara_editor::workspace::Workspace;
#[path = "../support/projects.rs"]
mod projects;

fn copy_relay_project(root: &std::path::Path) -> anyhow::Result<tempfile::TempDir> {
    nara_editor::verify::copy_relay_project(root)
}
mod animation;
mod mcp_editor_ipc_e2e;
mod panels;
mod viewport;
mod workbench;
