#![forbid(unsafe_code)]

//! Native Nara Editor built directly on `fret-host`, `dockspace`, `@fret_ui/studio`,
//! `nara_editor_core`, `nara_editor_gizmo`, and shared-device zero-copy Nara viewports.

pub mod app;
pub mod blueprints;
pub mod docking;
mod icons;
pub mod inspector;
mod package;
pub mod panels;
pub mod verify;
pub mod viewport;
pub mod workspace;
