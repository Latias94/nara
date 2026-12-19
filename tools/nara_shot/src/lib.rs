//! Offline image assertions for captured frames.
#![cfg(any(unix, windows))]

pub mod diff;
pub use diff::{
    VisualDiffError, VisualDiffReport, VisualTolerance, assert_png_matches, compare_rgba8,
};
