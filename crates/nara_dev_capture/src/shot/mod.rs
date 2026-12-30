//! Offline render-graph capture of cooked scenes, including AOVs, probes and budgets.

use nara_dev_protocol::visual_verification::{self as wire, CaptureSettings};
use std::{ops::Deref, path::PathBuf, time::Duration};

mod aov;
pub mod budget;
mod camera;
mod capture;
mod evidence;
mod gi;
mod pixels;
mod preview;
mod probes;
mod readback;
mod scene_meshes;
mod som;

pub use capture::{CaptureError, backends, load_preview, run, run_with_setup};
pub use pixels::{BatchFailure, PixelError, RestoreFailure};
pub use preview::{UiPreviewFailure, UiPreviewRequest, capture_ui_preview};

#[derive(Debug)]
pub struct Options {
    pub archive: PathBuf,
    pub scene: Option<String>,
    pub settings: CaptureSettings,
}

impl Options {
    pub fn fixed_dt(&self) -> Duration {
        Duration::from_nanos(self.fixed_dt_ns())
    }
}

impl Deref for Options {
    type Target = CaptureSettings;

    fn deref(&self) -> &Self::Target {
        &self.settings
    }
}

pub fn diagnostic(
    code: &str,
    severity: wire::CaptureSeverity,
    message: &str,
) -> wire::CaptureDiagnostic {
    wire::CaptureDiagnostic {
        code: code.into(),
        stage: "shot".into(),
        severity,
        message: message.into(),
        asset_id: None,
    }
}

#[test]
fn offline_shaders_keep_the_render_graph_entry_points() {
    use crate::som::builtin::{SHOT_ENTITY_ID, SHOT_READBACK};
    for (shader, entries) in [
        (SHOT_ENTITY_ID, &["vs_id", "fs_id"][..]),
        (
            SHOT_READBACK,
            &["vs_fullscreen", "fs_color", "fs_depth", "fs_normal"][..],
        ),
    ] {
        for entry in entries {
            assert!(shader.contains(&format!("fn {entry}(")), "missing {entry}");
        }
    }
}
