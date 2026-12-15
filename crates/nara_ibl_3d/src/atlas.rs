use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::cache::{CUBE_LAYERS, CUBE_MIPS, CUBE_SIZE, FORMAT, OUTPUT, SAMPLED, STORAGE, square};

#[derive(Clone)]
pub(crate) struct SpecularAtlas {
    pub(crate) texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
    pub(crate) slots: u32,
}

impl SpecularAtlas {
    pub(crate) fn max_slots(device: &wgpu::Device) -> u32 {
        device.limits().max_texture_array_layers / CUBE_LAYERS
    }

    pub(crate) fn grow(
        context: &mut RenderPassContext<'_>,
        current: Option<&Self>,
        required_slots: u32,
        occupied: impl Iterator<Item = u32>,
    ) -> Result<Self, WgpuRenderError> {
        let maximum = Self::max_slots(context.device);
        if required_slots > maximum {
            return Err(WgpuRenderError::Capacity("3D environment cube array"));
        }
        let slots = required_slots.next_power_of_two().min(maximum);
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_ibl_specular_array"),
            size: square(CUBE_SIZE, slots * CUBE_LAYERS),
            mip_level_count: CUBE_MIPS,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: OUTPUT | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = cube_array_view(&texture);
        let atlas = Self {
            texture,
            view,
            slots,
        };
        if let Some(current) = current {
            for slot in occupied {
                atlas.copy_from(context, current, slot, slot);
            }
        }
        Ok(atlas)
    }

    pub(crate) fn copy_from(
        &self,
        context: &mut RenderPassContext<'_>,
        source: &Self,
        read: u32,
        write: u32,
    ) {
        for mip in 0..CUBE_MIPS {
            context.encoder.copy_texture_to_texture(
                copy_slot(&source.texture, read, mip),
                copy_slot(&self.texture, write, mip),
                square(CUBE_SIZE >> mip, CUBE_LAYERS),
            );
        }
    }
}

pub(crate) fn cube_array_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::CubeArray),
        usage: Some(SAMPLED),
        ..Default::default()
    })
}

pub(crate) fn storage_slot(texture: &wgpu::Texture, slot: u32, mip: u32) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        usage: Some(STORAGE),
        base_mip_level: mip,
        mip_level_count: Some(1),
        base_array_layer: slot * CUBE_LAYERS,
        array_layer_count: Some(CUBE_LAYERS),
        ..Default::default()
    })
}

pub(crate) fn copy_slot(
    texture: &wgpu::Texture,
    slot: u32,
    mip: u32,
) -> wgpu::TexelCopyTextureInfo<'_> {
    wgpu::TexelCopyTextureInfo {
        texture,
        mip_level: mip,
        origin: wgpu::Origin3d {
            x: 0,
            y: 0,
            z: slot * CUBE_LAYERS,
        },
        aspect: wgpu::TextureAspect::All,
    }
}
