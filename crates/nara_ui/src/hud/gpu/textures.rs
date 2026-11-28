use std::collections::HashMap;

use nara_asset::image::{ImageContentHash, SamplerDescriptor};
use nara_render_core::gpu::{
    RenderPassContext, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};

use crate::hud::{
    atlas::{GlyphAtlas, PAGE_SIZE},
    paint::{Geometry, MAX_IMAGES, Texture},
};

const LABEL: &str = "nara_hud_texture";

pub(super) struct Textures {
    pub(super) layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    white: Option<ImageBinding>,
    glyphs: Vec<GlyphTexture>,
    image_bindings: HashMap<ImageContentHash, ImageBinding>,
}

impl Textures {
    pub(super) fn new(ctx: &mut RenderPassContext<'_>) -> Self {
        let layout = ctx
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(LABEL),
                entries: &[texture_layout_entry(0), sampler_layout_entry(1)],
            });
        let sampler = ctx.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        Self {
            layout,
            sampler,
            white: None,
            glyphs: Vec::new(),
            image_bindings: HashMap::new(),
        }
    }

    pub(super) fn clear_glyphs(&mut self) {
        // Encoded draws retain these pages; a reset creates pages with fresh storage.
        self.glyphs.clear();
    }

    pub(super) fn prepare(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        geometry: &Geometry,
        atlas: &mut GlyphAtlas,
    ) -> Result<(), WgpuRenderError> {
        if geometry
            .draws
            .iter()
            .any(|draw| draw.texture == Texture::White)
        {
            let view = ctx.white_image()?;
            if self.white.as_ref().is_none_or(|image| image.view != view) {
                self.white = Some(ImageBinding::new(
                    ctx.device,
                    &self.layout,
                    &self.sampler,
                    view,
                ));
            }
        }

        if geometry.glyph_count != 0 {
            for (index, page) in atlas.pages.iter_mut().enumerate() {
                if let Some(texture) = self.glyphs.get(index) {
                    if let Some(bounds @ [left, top, right, bottom]) = page.dirty.take() {
                        // The atlas adds glyphs in unused space and retains existing glyph bytes.
                        let start = (top * PAGE_SIZE + left) as usize;
                        let end = ((bottom - 1) * PAGE_SIZE + right) as usize;
                        texture.write(ctx, bounds, PAGE_SIZE, &page.pixels[start..end]);
                    }
                } else {
                    let texture = GlyphTexture::new(ctx, &self.layout, &self.sampler)?;
                    texture.write(ctx, [0, 0, PAGE_SIZE, PAGE_SIZE], PAGE_SIZE, &page.pixels);
                    page.dirty = None;
                    self.glyphs.push(texture);
                }
            }
        }

        // Reserve space for every image used by this destination before resolving its bindings.
        let mut spares = MAX_IMAGES.saturating_sub(geometry.images.len());
        self.image_bindings.retain(|hash, image| {
            if geometry.images.contains_key(hash) {
                return true;
            }
            if spares == 0 || ctx.resident_image(Some(*hash)) != Some(&image.view) {
                return false;
            }
            spares -= 1;
            true
        });
        for (hash, image) in &geometry.images {
            let view = ctx.sampled_image(image)?;
            if self
                .image_bindings
                .get(hash)
                .is_none_or(|image| image.view != view)
            {
                self.image_bindings.insert(
                    *hash,
                    ImageBinding::new(ctx.device, &self.layout, &self.sampler, view),
                );
            }
        }
        Ok(())
    }

    pub(super) fn binding(&self, texture: Texture) -> Result<&wgpu::BindGroup, WgpuRenderError> {
        match texture {
            Texture::White => self.white.as_ref().map(|image| &image.binding),
            Texture::Glyph(page) => self.glyphs.get(page).map(|glyph| &glyph.binding),
            Texture::Image(hash) => self.image_bindings.get(&hash).map(|image| &image.binding),
        }
        .ok_or_else(|| WgpuRenderError::Validation("missing HUD texture binding".into()))
    }
}

struct ImageBinding {
    view: wgpu::TextureView,
    binding: wgpu::BindGroup,
}

impl ImageBinding {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        view: wgpu::TextureView,
    ) -> Self {
        let binding = bind(device, layout, sampler, &view);
        Self { view, binding }
    }
}

struct GlyphTexture {
    texture: wgpu::Texture,
    binding: wgpu::BindGroup,
}

impl GlyphTexture {
    fn new(
        ctx: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) -> Result<Self, WgpuRenderError> {
        if PAGE_SIZE > ctx.device.limits().max_texture_dimension_2d {
            return Err(WgpuRenderError::Capacity("HUD texture dimensions"));
        }
        let texture = ctx.create_sampled_texture(
            LABEL,
            extent(PAGE_SIZE, PAGE_SIZE),
            wgpu::TextureFormat::R8Unorm,
        );
        let binding = bind(
            ctx.device,
            layout,
            sampler,
            &texture.create_view(&Default::default()),
        );
        Ok(Self { texture, binding })
    }

    fn write(
        &self,
        ctx: &mut RenderPassContext<'_>,
        [left, top, right, bottom]: [u32; 4],
        stride: u32,
        pixels: &[u8],
    ) {
        ctx.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: left,
                    y: top,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
            extent(right - left, bottom - top),
        );
    }
}

fn bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(LABEL),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}
