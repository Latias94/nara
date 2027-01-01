use crate::shot::pixels::PixelError;
use nara_app::{AddPluginsError, AppRunError, PluginError, TimeSettingsError};
use nara_asset::{AssetError, AssetLoadError, cooked::NpakError};
use nara_render_3d::ModelSceneError;
use nara_render_core::RenderFramePacketError;
use nara_render_core::gpu::WgpuRenderError;
use nara_scene::{SceneError, cooked::CookedSceneError};
use std::io;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error(transparent)]
    InvalidRequest(#[from] crate::shot::wire::CaptureValidationError),
    #[error("could not read archive: {0}")]
    ArchiveIo(#[from] io::Error),
    #[error("could not write profile JSON: {0}")]
    ProfileOutput(io::Error),
    #[error(transparent)]
    Archive(#[from] NpakError),
    #[error("{0}. Available scene IDs: {1}")]
    SceneSelection(String, String),
    #[error("view {0} has no active camera. Select a visible camera or provide a camera override")]
    NoCamera(usize),
    #[error("{0}")]
    InvalidCamera(String),
    #[error(transparent)]
    Reference(PixelError),
    #[error("strict PNG validation failed: {0}")]
    Strict(PixelError),
    #[error("view {0} has no visible content: {1}")]
    EmptyView(usize, PixelError),
    #[error("could not publish output PNG: {0}")]
    Output(PixelError),
    #[error(transparent)]
    ScenePayload(#[from] CookedSceneError),
    #[error(transparent)]
    Scene(#[from] Box<SceneError>),
    #[error(transparent)]
    Model(#[from] ModelSceneError),
    #[error(transparent)]
    Assets(#[from] AssetLoadError),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Plugin(#[from] PluginError),
    #[error(transparent)]
    PluginSetup(#[from] AddPluginsError),
    #[error(transparent)]
    App(#[from] AppRunError),
    #[error(transparent)]
    Time(#[from] TimeSettingsError),
    #[error(transparent)]
    Frame(#[from] RenderFramePacketError),
    #[error(transparent)]
    Gpu(#[from] WgpuRenderError),
    #[error("an offscreen frame requires valid dimensions and a frame source")]
    IncompleteTarget,
    #[error("GPU capture did not return its offscreen image")]
    MissingOutput,
    #[error("the preview scene ran {actual} fixed steps, expected {expected}")]
    FixedSteps { actual: u64, expected: u32 },
    #[error("{0}")]
    SceneBudget(String),
}

impl From<crate::shot::wire::OutputValidationError> for CaptureError {
    fn from(error: crate::shot::wire::OutputValidationError) -> Self {
        use crate::shot::wire::OutputValidationError::*;
        match error {
            InvalidRequest(error) => Self::InvalidRequest(error),
            Io(error) => Self::Output(error.into()),
        }
    }
}

impl CaptureError {
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::InvalidRequest(_) => 2,
            Self::Output(_)
            | Self::ProfileOutput(_)
            | Self::ArchiveIo(_)
            | Self::Gpu(_)
            | Self::MissingOutput => 3,
            _ => 1,
        }
    }

    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "nara.shot.invalid_arguments",
            Self::SceneSelection(..) => "nara.shot.scene_selection",
            Self::NoCamera(_) => "nara.shot.no_camera",
            Self::InvalidCamera(_) => "nara.shot.invalid_camera",
            Self::Reference(_) => "nara.shot.invalid_reference",
            Self::EmptyView(..) => "nara.shot.empty_view",
            Self::Strict(_) => "nara.shot.strict_png_failed",
            Self::ProfileOutput(_) => "nara.shot.profile_output_failed",
            Self::Output(_) => "nara.shot.output_failed",
            Self::Archive(_) | Self::ArchiveIo(_) => "nara.shot.invalid_archive",
            Self::SceneBudget(_) => "nara.shot.scene_budget_exceeded",
            Self::Scene(_) | Self::ScenePayload(_) | Self::Assets(_) | Self::Model(_) => {
                "nara.shot.scene_load_failed"
            }
            Self::Gpu(_) | Self::MissingOutput => "nara.shot.gpu_failed",
            _ => "nara.shot.capture_failed",
        }
    }
}
