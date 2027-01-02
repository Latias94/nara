use std::collections::HashMap;

use super::super::frame_cache::FrameCache;
use crate::gpu::lighting::SurfaceMap;
use crate::material::SamplerDescriptor;
use crate::sprite_render::batching::{NormalMapState, PreparedTexture2d};
use crate::sprite_render::surface::CapturedSurface2d;
use nara_render_core::gpu::{
    GpuAllocationId, LayoutEntries, PhysicalImageRevision, RenderPassContext, WgpuRenderError,
    texture_layout_entry,
};
use nara_render_core::image::{ImageColorSpace, PreparedImageResource};

const RETAIN_IMAGES: usize = 1_024;
const MAX_CACHED_IMAGES: usize = 16_384;
const RETAIN_BINDING_FRAMES: u64 = 3;

pub(super) struct SpriteTextureCache {
    pub(super) layout: wgpu::BindGroupLayout,
    bindings: FrameCache<
        (wgpu::TextureView, PhysicalImageRevision),
        CachedViewBindings,
        RETAIN_IMAGES,
        MAX_CACHED_IMAGES,
    >,
    dynamic_masks: FrameCache<
        (wgpu::TextureView, PhysicalImageRevision),
        (Option<GpuAllocationId>, wgpu::BindGroup),
        RETAIN_IMAGES,
        MAX_CACHED_IMAGES,
    >,
    flat_normal_linear: wgpu::TextureView,
    flat_normal_srgb: wgpu::TextureView,
    black_specular_linear: wgpu::TextureView,
}

struct CachedViewBindings {
    allocation_id: Option<GpuAllocationId>,
    samplers: HashMap<SamplerDescriptor, wgpu::BindGroup>,
}

impl SpriteTextureCache {
    pub(super) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara.2d.sprite_texture"),
            entries: &sprite_entries(),
        });
        Self {
            layout,
            bindings: FrameCache::default(),
            dynamic_masks: FrameCache::default(),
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
        self.dynamic_masks.prune(frame, RETAIN_BINDING_FRAMES);
        // Immediately drop cached bind groups whose backing sampled texture retired after a
        // committed mip migration so old GPU views are not retained for extra TTL frames.
        self.bindings
            .retain(|_, entry, _| entry.allocation_id.is_none_or(GpuAllocationId::is_live));
        self.dynamic_masks
            .retain(|_, (id, _), _| id.is_none_or(GpuAllocationId::is_live));
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn len(&self) -> usize {
        self.bindings.len()
    }

    pub(super) fn flat_normal(&self, color_space: ImageColorSpace) -> &wgpu::TextureView {
        match color_space {
            ImageColorSpace::Linear => &self.flat_normal_linear,
            ImageColorSpace::Srgb => &self.flat_normal_srgb,
        }
    }

    pub(super) fn surface_views(
        &self,
        ctx: &mut RenderPassContext<'_>,
        normal: &NormalMapState,
        surface: &CapturedSurface2d,
    ) -> Result<[SurfaceMap; 3], WgpuRenderError> {
        let mut map = |image: Option<&PreparedImageResource>,
                       error_fallback: Option<&wgpu::TextureView>| {
            if let Some(image) = image {
                match ctx.sampled_prepared_image_with_residency(image) {
                    Ok((view, id, revision)) => {
                        return Ok(SurfaceMap {
                            view,
                            allocation: Some(id),
                            revision,
                        });
                    }
                    Err(WgpuRenderError::TargetsBusy) => {
                        if let Some(waker) = ctx.gpu_context().callbacks().redraw_waker() {
                            waker.wake_by_ref();
                        }
                        if let Some(view) = error_fallback {
                            return Ok(SurfaceMap {
                                view: view.clone(),
                                allocation: None,
                                revision: PhysicalImageRevision::ZERO,
                            });
                        }
                    }
                    Err(WgpuRenderError::Capacity(_)) => {
                        if let Some(view) = error_fallback {
                            return Ok(SurfaceMap {
                                view: view.clone(),
                                allocation: None,
                                revision: PhysicalImageRevision::ZERO,
                            });
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(SurfaceMap {
                view: ctx.white_image()?,
                allocation: None,
                revision: PhysicalImageRevision::ZERO,
            })
        };
        let normal = match normal {
            NormalMapState::Ready(image) => {
                map(Some(image), Some(self.flat_normal(image.color_space())))?
            }
            _ => SurfaceMap {
                view: self.flat_normal_linear.clone(),
                allocation: None,
                revision: PhysicalImageRevision::ZERO,
            },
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
        let (view, allocation_id, revision) = match snapshot {
            Some(snapshot) => {
                let (view, id, rev) = ctx.sampled_prepared_image_with_residency(snapshot)?;
                (view, Some(id), rev)
            }
            None => (ctx.white_image()?, None, PhysicalImageRevision::ZERO),
        };
        Ok(self.bind_view_with_residency(ctx, view, allocation_id, revision, sampler, frame))
    }

    pub(super) fn texture_view(
        ctx: &mut RenderPassContext<'_>,
        binding: u32,
        texture: &PreparedTexture2d,
    ) -> Result<super::pipeline::TextureBinding, WgpuRenderError> {
        let (view, allocation, revision) = Self::texture_view_with_residency(ctx, texture)?;
        Ok(super::pipeline::TextureBinding {
            binding,
            view,
            allocation,
            revision,
        })
    }

    fn texture_view_with_residency(
        ctx: &mut RenderPassContext<'_>,
        texture: &PreparedTexture2d,
    ) -> Result<
        (
            wgpu::TextureView,
            Option<GpuAllocationId>,
            PhysicalImageRevision,
        ),
        WgpuRenderError,
    > {
        match texture {
            PreparedTexture2d::Image(image) | PreparedTexture2d::Product(_, image) => {
                let (view, id, rev) =
                    ctx.sampled_prepared_image_with_residency(image.resource())?;
                Ok((view, Some(id), rev))
            }
            PreparedTexture2d::Inline(image) => {
                let (view, id, rev) = ctx.sampled_prepared_image_with_residency(image)?;
                Ok((view, Some(id), rev))
            }
            PreparedTexture2d::RenderTarget(target) => {
                let output =
                    ctx.frame_image_output(*target)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "2D material image was not produced in the frame",
                        ))?;
                let view = output
                    .native_view()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "2D material image was not produced in the frame",
                    ))?
                    .clone();
                Ok((
                    view,
                    Some(output.allocation_id()),
                    PhysicalImageRevision::ZERO,
                ))
            }
        }
    }

    pub(super) fn bind_dynamic_mask(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        texture: Option<&PreparedTexture2d>,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let (view, allocation_id, revision) = match texture {
            None => (ctx.white_image()?, None, PhysicalImageRevision::ZERO),
            Some(texture) => Self::texture_view_with_residency(ctx, texture)?,
        };
        let key = (view, revision);
        if let Some((cached_id, group)) = self.dynamic_masks.get_mut(&key, frame) {
            *cached_id = allocation_id;
            return Ok(group.clone());
        }
        let group = nara_render_core::gpu::GpuContext::create_bind_group(
            ctx.device,
            &wgpu::BindGroupDescriptor {
                label: Some("nara.2d.dynamic_mask"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&key.0),
                }],
            },
        );
        if self.dynamic_masks.has_room(frame) {
            self.dynamic_masks
                .insert(key, (allocation_id, group.clone()), frame);
        }
        Ok(group)
    }

    pub(super) fn bind_texture(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        texture: Option<&PreparedTexture2d>,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let (view, allocation_id, revision) = match texture {
            None => (ctx.white_image()?, None, PhysicalImageRevision::ZERO),
            Some(texture) => Self::texture_view_with_residency(ctx, texture)?,
        };
        Ok(self.bind_view_with_residency(ctx, view, allocation_id, revision, sampler, frame))
    }

    pub(super) fn bind_view(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: nara_render_core::gpu::GraphTexture<'_>,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> wgpu::BindGroup {
        self.bind_view_with_residency(
            ctx,
            view.target.view.clone(),
            view.allocation_id,
            PhysicalImageRevision::ZERO,
            sampler,
            frame,
        )
    }

    fn bind_view_with_residency(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: wgpu::TextureView,
        allocation_id: Option<GpuAllocationId>,
        revision: PhysicalImageRevision,
        sampler: SamplerDescriptor,
        frame: u64,
    ) -> wgpu::BindGroup {
        let key = (view, revision);
        let layout = &self.layout;
        let create = |ctx: &mut RenderPassContext<'_>, view: &wgpu::TextureView| {
            let sampler = ctx.image_sampler(sampler);
            nara_render_core::gpu::GpuContext::create_bind_group(
                ctx.device,
                &wgpu::BindGroupDescriptor {
                    label: Some("nara.2d.sprite_texture"),
                    layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&sampler),
                        },
                    ],
                },
            )
        };
        if let Some(entry) = self.bindings.get_mut(&key, frame) {
            entry.allocation_id = allocation_id;
            return entry
                .samplers
                .entry(sampler)
                .or_insert_with(|| create(ctx, &key.0))
                .clone();
        }
        let group = create(ctx, &key.0);
        if self.bindings.has_room(frame) {
            self.bindings.insert(
                key,
                CachedViewBindings {
                    allocation_id,
                    samplers: HashMap::from([(sampler, group.clone())]),
                },
                frame,
            );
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
        texture_binding_view_dimension: None,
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
    LayoutEntries(wgpu::ShaderStages::VERTEX_FRAGMENT)
        .sequential([texture_layout_entry(0).ty, LayoutEntries::FILTERING])
}

pub(super) fn dynamic_mask_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [LayoutEntries(wgpu::ShaderStages::FRAGMENT).at(0, texture_layout_entry(0).ty)]
}
