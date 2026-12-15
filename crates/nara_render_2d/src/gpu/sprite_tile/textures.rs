use std::collections::HashMap;

use crate::material::SamplerDescriptor;
use crate::sprite_render::batching::{NormalMapState, PreparedTexture2d};
use nara_asset::Handle;
use nara_render_core::RenderImage2d;
use nara_render_core::gpu::{
    RenderPassContext, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};
use nara_render_core::image::{
    ImageColorSpace, ImageContentHash, PreparedImageResource, PreparedImageSnapshot,
};

const MAX_CACHED_IMAGES: usize = 1024;
const RETAIN_BINDING_FRAMES: u64 = 3;

pub(super) struct SpriteTextureCache {
    pub(super) layout: wgpu::BindGroupLayout,
    bindings: HashMap<TextureKey, ImageBindings>,
    flat_normal_linear: wgpu::TextureView,
    flat_normal_srgb: wgpu::TextureView,
}

struct ImageBindings {
    view: wgpu::TextureView,
    bindings: HashMap<SamplerDescriptor, wgpu::BindGroup>,
    last_used: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TextureKey {
    Image(Option<ImageContentHash>),
    RenderTarget(Handle<RenderImage2d>),
}

impl SpriteTextureCache {
    pub(super) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_scene_texture"),
            entries: &[texture_layout_entry(0), sampler_layout_entry(1)],
        });
        Self {
            layout,
            bindings: HashMap::new(),
            flat_normal_linear: create_flat_normal(device, queue, wgpu::TextureFormat::Rgba8Unorm),
            flat_normal_srgb: create_flat_normal(
                device,
                queue,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            ),
        }
    }

    pub(super) fn prune(&mut self, frame: u64) {
        self.bindings
            .retain(|_, image| frame.saturating_sub(image.last_used) <= RETAIN_BINDING_FRAMES);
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

    pub(super) fn bind(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        snapshot: Option<&PreparedImageResource>,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let hash = snapshot.map(PreparedImageResource::content_hash);
        let view = match snapshot {
            Some(snapshot) => ctx.sampled_prepared_image(snapshot)?,
            None => ctx.white_image()?,
        };
        Ok(self.bind_view(ctx, TextureKey::Image(hash), view, sampler, frame))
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
        let (key, view) = match texture {
            None => return self.bind(ctx, None, sampler, frame),
            Some(PreparedTexture2d::Image(image) | PreparedTexture2d::Product(_, image)) => {
                return self.bind(ctx, Some(image.resource()), sampler, frame);
            }
            Some(PreparedTexture2d::Inline(image)) => (
                TextureKey::Image(Some(image.content_hash())),
                ctx.sampled_prepared_image(image)?,
            ),
            Some(texture @ PreparedTexture2d::RenderTarget(target)) => (
                TextureKey::RenderTarget(*target),
                Self::texture_view(ctx, texture)?,
            ),
        };
        Ok(self.bind_view(ctx, key, view, sampler, frame))
    }

    fn bind_view(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        key: TextureKey,
        view: wgpu::TextureView,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> wgpu::BindGroup {
        if self.bindings.len() >= MAX_CACHED_IMAGES && !self.bindings.contains_key(&key) {
            self.bindings.retain(|key, image| match key {
                TextureKey::Image(hash) => ctx.resident_image(*hash) == Some(&image.view),
                TextureKey::RenderTarget(_) => image.last_used == frame,
            });
        }
        let image = self.bindings.entry(key).or_insert_with(|| ImageBindings {
            view: view.clone(),
            bindings: HashMap::new(),
            last_used: frame,
        });
        image.last_used = frame;
        if image.view != view {
            image.view = view;
            image.bindings.clear();
        }
        let binding = image.bindings.entry(sampler).or_insert_with(|| {
            let sampler = ctx.image_sampler(sampler);
            nara_render_core::gpu::GpuContext::create_bind_group(
                ctx.device,
                &wgpu::BindGroupDescriptor {
                    label: Some("nara_scene_texture"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&image.view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&sampler),
                        },
                    ],
                },
            )
        });
        binding.clone()
    }
}

fn create_flat_normal(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: 1,
        height: 1,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_2d_flat_normal"),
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
        &[128, 128, 255, 255],
        wgpu::TexelCopyBufferLayout::default(),
        size,
    );
    texture.create_view(&Default::default())
}
