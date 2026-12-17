#[cfg(not(target_family = "wasm"))]
mod renderer;
mod shader_post_process;
#[cfg(not(target_family = "wasm"))]
use nara_render_core as render_core;

#[cfg(not(target_family = "wasm"))]
#[allow(dead_code)]
#[path = "../support/gpu.rs"]
mod gpu;

#[cfg(not(target_family = "wasm"))]
pub(crate) fn write_rgba8_png(
    path: impl AsRef<std::path::Path>,
    width: u32,
    height: u32,
    rgba: &[u8],
) {
    image::save_buffer_with_format(
        path,
        rgba,
        width,
        height,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .unwrap();
}
