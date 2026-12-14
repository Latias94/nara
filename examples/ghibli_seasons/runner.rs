//! Headless `--verify`, `--full-matrix`, and `--bench` offscreen qualification runner for
//! *The Mill of Four Winds* (`examples/ghibli_seasons/`).
//!
//! Owned by Wave 21D Track 2.

#![allow(dead_code)]

use std::path::Path;

use nara::render_core::Extent2d;

use crate::{
    DemoResult,
    seasons::{SeasonId, TimeOfDay},
    world_layout::CameraShotKind,
};

pub const WARMUP_FRAMES: u64 = 24;

pub fn run_verify(_out_dir: Option<&Path>) -> DemoResult<()> {
    Ok(())
}

pub fn run_full_matrix(_out_dir: Option<&Path>) -> DemoResult<()> {
    Ok(())
}

pub fn run_bench(
    _extent: Extent2d,
    _frames: u64,
    _season: SeasonId,
    _time: TimeOfDay,
    _shot: CameraShotKind,
    _raw_pbr: bool,
) -> DemoResult<()> {
    Ok(())
}
