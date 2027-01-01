//! The headless capture contract shared by the command dispatcher and its GPU helper.

mod camera;
mod cli;
mod diff;
mod evidence;
mod output;
mod wire;

pub use camera::{CameraOverride, CameraTarget, viewport_height};
pub use cli::*;
pub use diff::{VisualDiffReport, VisualTolerance};
pub use evidence::*;
pub use output::{OutputValidationError, open_regular, validate_png_output};
pub use wire::*;
