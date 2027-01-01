//! The headless capture contract shared by the command dispatcher and its GPU helper.

mod cli;
mod diff;
mod evidence;
mod output;
mod wire;

pub use cli::*;
pub use diff::{VisualDiffReport, VisualTolerance};
pub use evidence::*;
pub use output::{open_regular, validate_png_output};
pub use wire::*;
