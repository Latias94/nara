#[cfg(all(feature = "offscreen", not(target_family = "wasm")))]
mod offscreen_runner;

#[cfg(all(feature = "offscreen", not(target_family = "wasm")))]
use nara_render_core as render_core;

#[cfg(all(feature = "offscreen", not(target_family = "wasm")))]
#[allow(dead_code)]
#[path = "../support/gpu.rs"]
mod gpu;
