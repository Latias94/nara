use super::pipeline::DEPTH_FORMAT;
use nara_render_core::gpu::PooledTextureDescriptor;
pub(super) use nara_render_data_3d::local_shadows::{
    AtlasLayout, LocalShadows, MAX_TILES, TileData,
};
pub(super) fn descriptor(layout: AtlasLayout) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        ..PooledTextureDescriptor::target(layout.extent(), DEPTH_FORMAT)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/local_shadows/inline_tests.rs"]
mod tests;
