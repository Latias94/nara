use nara_render_core::{
    Extent2d,
    gpu::{PooledTextureDescriptor, ViewPassResources, WgpuRenderError},
};

use super::schedule::texture;
use crate::{Render3dShared, RenderFeature3dView};

pub(crate) const OPAQUE_RADIANCE_HISTORY: &str = "nara.3d.opaque_radiance";
pub(crate) const OPAQUE_DEPTH_HISTORY: &str = "nara.3d.opaque_depth";

/// Texture slots for the last committed opaque color and reverse-Z depth.
pub(crate) fn opaque_history_descriptors(
    extent: Extent2d,
) -> [(&'static str, PooledTextureDescriptor); 2] {
    [
        (
            OPAQUE_RADIANCE_HISTORY,
            PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float),
        ),
        (
            OPAQUE_DEPTH_HISTORY,
            PooledTextureDescriptor::target(extent, wgpu::TextureFormat::R32Float),
        ),
    ]
}

pub(super) const INDIRECT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const NEUTRAL_INDIRECT: wgpu::Color = wgpu::Color {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

/// Read-only storage binding used by the screen-space directional contact mask.
pub fn contact_shadow_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::ReadOnly,
            format: wgpu::TextureFormat::R32Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

/// Neutral one-texel values shared by stock and extension lighting layouts.
pub struct ScreenLightingFallbacks {
    /// RGB irradiance is zero and alpha visibility is one.
    pub indirect: wgpu::TextureView,
    /// An unshadowed directional contact mask.
    pub contact_shadows: wgpu::TextureView,
}

impl ScreenLightingFallbacks {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let make = |label, format, usage, bytes: &[u8]| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: usage | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                texture.as_image_copy(),
                bytes,
                Default::default(),
                texture.size(),
            );
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some(label),
                ..Default::default()
            })
        };
        Self {
            indirect: make(
                "nara_3d_neutral_indirect",
                INDIRECT_FORMAT,
                wgpu::TextureUsages::TEXTURE_BINDING,
                bytemuck::bytes_of(&[0u16, 0, 0, 0x3c00]),
            ),
            contact_shadows: make(
                "nara_3d_neutral_contact",
                wgpu::TextureFormat::R32Float,
                wgpu::TextureUsages::STORAGE_BINDING,
                &1.0f32.to_le_bytes(),
            ),
        }
    }
}

pub(super) fn indirect_key(
    graph: ViewPassResources<'_>,
) -> Option<nara_render_core::gpu::GraphResourceKey> {
    [Render3dShared::SCREEN_INDIRECT, texture::GTAO]
        .into_iter()
        .find(|&key| graph.has_read(key))
}

pub(super) fn feature_inputs<'a>(
    view: &mut RenderFeature3dView<'a>,
    graph: ViewPassResources<'a>,
) -> Result<(), WgpuRenderError> {
    if let Some(key) = indirect_key(graph) {
        let indirect = graph.read(key)?;
        view.screen_indirect_ao = Some(indirect.target.view);
        view.screen_indirect_ao_residency = indirect.allocation_id;
    }
    if graph.has_read(Render3dShared::CONTACT_SHADOWS) {
        let contact = graph.read(Render3dShared::CONTACT_SHADOWS)?;
        view.contact_shadows = Some(contact.target.view);
        view.contact_shadows_residency = contact.allocation_id;
    }
    Ok(())
}
