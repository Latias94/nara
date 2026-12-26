use std::collections::HashMap;

use super::super::frame_cache::FrameCache;
use crate::material::SamplerDescriptor;
use crate::sprite_render::batching::{NormalMapState, PreparedTexture2d};
use crate::sprite_render::surface::CapturedSurface2d;
use nara_render_core::gpu::{
    RenderPassContext, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};
use nara_render_core::image::{ImageColorSpace, PreparedImageResource, PreparedImageSnapshot};

const RETAIN_IMAGES: usize = 1_024;
const MAX_CACHED_IMAGES: usize = 16_384;
const RETAIN_BINDING_FRAMES: u64 = 3;

pub(super) struct SpriteTextureCache {
    pub(super) layout: wgpu::BindGroupLayout,
    bindings: FrameCache<wgpu::TextureView, ImageBindings, RETAIN_IMAGES, MAX_CACHED_IMAGES>,
    flat_normal_linear: wgpu::TextureView,
    flat_normal_srgb: wgpu::TextureView,
    black_specular_linear: wgpu::TextureView,
}

// Physical view identity also distinguishes simultaneous versions of a render target.
type ImageBindings = HashMap<SamplerDescriptor, wgpu::BindGroup>;

impl SpriteTextureCache {
    pub(super) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara.2d.sprite_texture"),
            entries: &sprite_entries(),
        });
        Self {
            layout,
            bindings: FrameCache::default(),
            flat_normal_linear: create_flat_normal(device, queue, wgpu::TextureFormat::Rgba8Unorm),
            flat_normal_srgb: create_flat_normal(
                device,
                queue,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            ),
            black_specular_linear: create_black_specular(device, queue),
        }
    }

    pub(super) fn prune(&mut self, frame: u64) {
        self.bindings.prune(frame, RETAIN_BINDING_FRAMES);
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn len(&self) -> usize {
        self.bindings.len()
    }

    pub(super) fn view(
        ctx: &mut RenderPassContext<'_>,
        snapshot: &PreparedImageSnapshot,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        ctx.sampled_prepared_image(snapshot.resource())
    }

    pub(super) fn flat_normal(&self, color_space: ImageColorSpace) -> &wgpu::TextureView {
        match color_space {
            ImageColorSpace::Linear => &self.flat_normal_linear,
            ImageColorSpace::Srgb => &self.flat_normal_srgb,
        }
    }

    pub(super) fn normal_view(
        &self,
        ctx: &mut RenderPassContext<'_>,
        state: &NormalMapState,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        let NormalMapState::Ready(snapshot) = state else {
            return Ok(self.flat_normal_linear.clone());
        };
        match ctx.sampled_prepared_image(snapshot) {
            Err(error @ (WgpuRenderError::TargetsBusy | WgpuRenderError::Capacity(_))) => {
                if matches!(error, WgpuRenderError::TargetsBusy)
                    && let Some(waker) = ctx.gpu_context().callbacks().redraw_waker()
                {
                    waker.wake_by_ref();
                }
                Ok(self.flat_normal(snapshot.color_space()).clone())
            }
            result => result,
        }
    }

    pub(super) fn surface_views(
        &self,
        ctx: &mut RenderPassContext<'_>,
        normal: &NormalMapState,
        surface: &CapturedSurface2d,
    ) -> Result<[wgpu::TextureView; 3], WgpuRenderError> {
        let normal = self.normal_view(ctx, normal)?;
        let mut map = |image: Option<&PreparedImageResource>,
                       fallback: Option<&wgpu::TextureView>| {
            if let Some(image) = image {
                match ctx.sampled_prepared_image(image) {
                    Ok(view) => return Ok(view),
                    Err(WgpuRenderError::TargetsBusy) => {
                        if let Some(waker) = ctx.gpu_context().callbacks().redraw_waker() {
                            waker.wake_by_ref();
                        }
                        if let Some(fallback) = fallback {
                            return Ok(fallback.clone());
                        }
                    }
                    Err(WgpuRenderError::Capacity(_)) => {
                        if let Some(fallback) = fallback {
                            return Ok(fallback.clone());
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            ctx.white_image()
        };
        Ok([
            normal,
            map(
                surface.specular_map.as_ref(),
                Some(&self.black_specular_linear),
            )?,
            map(surface.mask_map.as_ref(), None)?,
        ])
    }

    pub(super) fn bind(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        snapshot: Option<&PreparedImageResource>,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = match snapshot {
            Some(snapshot) => ctx.sampled_prepared_image(snapshot)?,
            None => ctx.white_image()?,
        };
        Ok(self.bind_view(ctx, view, sampler, frame))
    }

    pub(super) fn texture_view(
        ctx: &mut RenderPassContext<'_>,
        texture: &PreparedTexture2d,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        match texture {
            PreparedTexture2d::Image(image) | PreparedTexture2d::Product(_, image) => {
                Self::view(ctx, image)
            }
            PreparedTexture2d::Inline(image) => ctx.sampled_prepared_image(image),
            PreparedTexture2d::RenderTarget(target) => {
                ctx.frame_image(*target)
                    .cloned()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "2D material image was not produced in the frame",
                    ))
            }
        }
    }

    pub(super) fn bind_texture(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        texture: Option<&PreparedTexture2d>,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = match texture {
            None => ctx.white_image()?,
            Some(texture) => Self::texture_view(ctx, texture)?,
        };
        Ok(self.bind_view(ctx, view, sampler, frame))
    }

    pub(super) fn bind_view(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: wgpu::TextureView,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> wgpu::BindGroup {
        let mut create = || {
            let sampler = ctx.image_sampler(sampler);
            nara_render_core::gpu::GpuContext::create_bind_group(
                ctx.device,
                &wgpu::BindGroupDescriptor {
                    label: Some("nara.2d.sprite_texture"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&sampler),
                        },
                    ],
                },
            )
        };
        if let Some(bindings) = self.bindings.get_mut(&view, frame) {
            return bindings.entry(sampler).or_insert_with(create).clone();
        }
        let group = create();
        if self.bindings.has_room(frame) {
            self.bindings
                .insert(view, HashMap::from([(sampler, group.clone())]), frame);
        }
        group
    }
}

fn create_solid_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    view_label: &str,
    format: wgpu::TextureFormat,
    rgba: [u8; 4],
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: 1,
        height: 1,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // The device fallback is available regardless of the asset upload budget.
    queue.write_texture(
        texture.as_image_copy(),
        &rgba,
        wgpu::TexelCopyBufferLayout::default(),
        size,
    );
    texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some(view_label),
        ..Default::default()
    })
}

fn create_flat_normal(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
) -> wgpu::TextureView {
    create_solid_texture(
        device,
        queue,
        "nara_2d_flat_normal",
        "nara_2d_flat_normal_view",
        format,
        [128, 128, 255, 255],
    )
}

fn create_black_specular(device: &wgpu::Device, queue: &wgpu::Queue) -> wgpu::TextureView {
    create_solid_texture(
        device,
        queue,
        "nara_2d_black_specular",
        "nara_2d_black_specular_view",
        wgpu::TextureFormat::Rgba8Unorm,
        [0, 0, 0, 255],
    )
}

pub(super) fn sprite_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    [texture_layout_entry(0), sampler_layout_entry(1)].map(|mut entry| {
        entry.visibility = wgpu::ShaderStages::VERTEX_FRAGMENT;
        entry
    })
}
