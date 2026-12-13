use nara_render_3d::{Gpu3dPass, MsaaSamples};
use nara_render_core::{
    Extent2d,
    gpu::{GpuContext, WgpuImageOutput, readback_rgba8},
};
use nara_vfx_3d::install_vfx_3d;

pub(crate) fn pass_with_vfx() -> Gpu3dPass {
    let mut pass = Gpu3dPass::default();
    install_vfx_3d(&mut pass);
    pass
}

pub(crate) fn read_image(gpu: &GpuContext, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
    readback_rgba8(gpu, output.native_texture().unwrap())
        .unwrap()
        .chunks_exact(4)
        .map(|pixel| pixel.try_into().unwrap())
        .collect()
}

pub(crate) fn capture_pixels(
    name: &str,
    samples: MsaaSamples,
    extent: Extent2d,
    pixels: &[[u8; 4]],
) {
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let path = std::path::PathBuf::from(directory).join(format!(
            "{name}-{samples:?}-{}x{}.rgba",
            extent.width, extent.height
        ));
        std::fs::write(path, bytemuck::cast_slice(pixels)).unwrap();
    }
}
