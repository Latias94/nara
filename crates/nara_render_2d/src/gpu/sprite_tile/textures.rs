use std::{collections::HashMap, sync::OnceLock};

use crate::material::SamplerDescriptor;
use nara_render_core::gpu::{
    RenderPassContext, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};
use nara_render_core::image::{
    ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFormat, PreparedImageSnapshot,
};

const MAX_CACHED_IMAGES: usize = 1024;
const RETAIN_BINDING_FRAMES: u64 = 3;

pub(super) struct SpriteTextureCache {
    pub(super) layout: wgpu::BindGroupLayout,
    bindings: HashMap<Option<ImageContentHash>, ImageBindings>,
}

struct ImageBindings {
    view: wgpu::TextureView,
    bindings: HashMap<SamplerDescriptor, wgpu::BindGroup>,
    last_used: u64,
}

impl SpriteTextureCache {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_scene_texture"),
            entries: &[texture_layout_entry(0), sampler_layout_entry(1)],
        });
        Self {
            layout,
            bindings: HashMap::new(),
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

    /// Missing or pending normal images use the same device image cache as resident images.
    pub(super) fn flat_normal(
        ctx: &mut RenderPassContext<'_>,
        color_space: ImageColorSpace,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        static LINEAR: OnceLock<ImageAsset> = OnceLock::new();
        static SRGB: OnceLock<ImageAsset> = OnceLock::new();
        let asset = match color_space {
            ImageColorSpace::Linear => &LINEAR,
            ImageColorSpace::Srgb => &SRGB,
        }
        .get_or_init(|| {
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                color_space,
                vec![128, 128, 255, 255],
            )
            .expect("a one-pixel flat normal has a valid image extent and payload")
        });
        ctx.sampled_image(asset)
    }

    pub(super) fn normal_view(
        ctx: &mut RenderPassContext<'_>,
        snapshot: Option<&PreparedImageSnapshot>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        let Some(snapshot) = snapshot else {
            return Self::flat_normal(ctx, ImageColorSpace::Linear);
        };
        match Self::view(ctx, snapshot) {
            Err(WgpuRenderError::TargetsBusy) => {
                if let Some(waker) = ctx.gpu_context().callbacks().redraw_waker() {
                    waker.wake_by_ref();
                }
                Self::flat_normal(ctx, snapshot.resource().color_space())
            }
            result => result,
        }
    }

    pub(super) fn bind(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        snapshot: Option<&PreparedImageSnapshot>,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let hash = snapshot.map(|image| image.resource().content_hash());
        let view = match snapshot {
            Some(snapshot) => Self::view(ctx, snapshot)?,
            None => ctx.white_image()?,
        };
        if self.bindings.len() >= MAX_CACHED_IMAGES && !self.bindings.contains_key(&hash) {
            self.bindings
                .retain(|key, image| ctx.resident_image(*key) == Some(&image.view));
        }
        let image = self.bindings.entry(hash).or_insert_with(|| ImageBindings {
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
            ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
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
            })
        });
        Ok(binding.clone())
    }
}
