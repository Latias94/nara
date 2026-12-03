use std::{collections::VecDeque, mem::size_of};

use bytemuck::{Pod, Zeroable};

use nara_render_core::{
    ExtractedView, MAX_VIEWS_PER_TARGET, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
};

use crate::lighting::{LightingSnapshot2d, MAX_LIGHT_OCCLUDERS, MAX_POINT_LIGHTS};

use super::{RenderPassContext, RenderPipelineCache, RenderTargetView, WgpuRenderError};
use nara_render_core::gpu::premultiplied_clear_color;
use nara_render_core::shader::builtin::LIGHTING_2D;

const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LABEL: &str = "nara_2d_lighting";
const UNIFORM_BYTES: u64 = size_of::<LightingUniform>() as u64;
// Leave room for several full destinations and multiple captures of a view.
const MAX_CACHE_ENTRIES: usize = 4 * MAX_VIEWS_PER_TARGET;
const RETAIN_BINDING_FRAMES: u64 = 2;
const _: () = assert!(MAX_LIGHT_OCCLUDERS <= u32::BITS as usize);

/// Lights and composites one transparent, premultiplied 2D view layer onto the scene raster.
#[derive(Default)]
pub struct LightPass2d {
    pipelines: Option<Pipelines>,
    bindings: Bindings,
}

impl LightPass2d {
    /// Starts a submission after the previous one was submitted or discarded.
    /// Call even when the frame has no lighting so idle source bindings can expire.
    pub fn begin_frame(&mut self) {
        let bindings = &mut self.bindings;
        bindings.frame = bindings.frame.saturating_add(1);
        // Bind groups keep backing textures alive even after the pool evicts them.
        bindings.groups.retain(|entry| {
            bindings.frame.saturating_sub(entry.last_used) <= RETAIN_BINDING_FRAMES
        });
    }

    /// Discards uniforms and source bindings used by a rejected submission.
    pub fn abort_frame(&mut self) {
        let bindings = &mut self.bindings;
        bindings
            .uniforms
            .retain(|entry| entry.last_used != bindings.frame);
        bindings.groups.retain(|entry| {
            entry.last_used != bindings.frame
                && bindings
                    .uniforms
                    .iter()
                    .any(|uniform| uniform.buffer == entry.uniform)
        });
    }

    /// Drops the device-local pipelines, uniforms, and bindings.
    pub fn clear_caches(&mut self) {
        *self = Self::default();
    }

    /// Clears or loads `context.target` as requested and blends the lit layer within `view.viewport`.
    ///
    /// `source` is a distinct, single-sampled `Rgba16Float` texture with the same raster extent.
    /// The host clears it to transparent and draws the view's 2D geometry before calling this pass.
    pub fn execute(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        source: RenderTargetView<'_>,
        lighting: &LightingSnapshot2d,
    ) -> Result<(), WgpuRenderError> {
        let mapping = view.mapping_2d().ok_or(WgpuRenderError::InvalidTarget(
            "2D lighting requires a 2D view",
        ))?;
        let target = context.target;
        if source.format != SOURCE_FORMAT
            || source.extent != target.extent
            || source.view.texture() == target.view.texture()
            || source.view.texture().sample_count() != 1
            || target.view.texture().sample_count() != 1
        {
            return Err(WgpuRenderError::InvalidTarget(
                "2D lighting requires a separate single-sampled HDR layer at the scene extent",
            ));
        }
        let ViewportRect {
            physical_x,
            physical_y,
            physical_width,
            physical_height,
        } = view.viewport;
        if view.viewport.extent().is_empty()
            || u64::from(physical_x) + u64::from(physical_width) > u64::from(target.extent.width)
            || u64::from(physical_y) + u64::from(physical_height) > u64::from(target.extent.height)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "2D lighting viewport is outside its attachment",
            ));
        }
        if self
            .pipelines
            .as_ref()
            .is_some_and(|pipelines| &pipelines.device != context.device)
        {
            self.clear_caches();
        }
        let (pipeline, layout) = self
            .pipelines
            .get_or_insert_with(|| Pipelines::new(context.device))
            .get(target.format)?;
        let data = LightingUniform::capture(view.viewport, mapping, lighting);
        let binding = self
            .bindings
            .bind(context, view.id, data, source.view, &layout)?;
        let load = match view.load {
            ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            ViewLoadOp::Load => wgpu::LoadOp::Load,
        };
        let mut pass = context.begin_color_pass(LABEL, load);
        pass.set_viewport(
            physical_x as f32,
            physical_y as f32,
            physical_width as f32,
            physical_height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(physical_x, physical_y, physical_width, physical_height);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }
}

#[derive(Default)]
struct Bindings {
    uniforms: VecDeque<CachedUniform>,
    groups: VecDeque<CachedBinding>,
    frame: u64,
}

struct CachedUniform {
    view: RenderViewId,
    data: Box<LightingUniform>,
    buffer: wgpu::Buffer,
    last_used: u64,
}

struct CachedBinding {
    view: RenderViewId,
    source: wgpu::TextureView,
    layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    group: wgpu::BindGroup,
    last_used: u64,
}

impl Bindings {
    fn bind(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: RenderViewId,
        data: LightingUniform,
        source: &wgpu::TextureView,
        layout: &wgpu::BindGroupLayout,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let Some(uniform) = self.uniform(context, view, data)? else {
            let uniform = context.upload_buffer(
                LABEL,
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&data),
            )?;
            return Ok(create_binding(context.device, source, layout, &uniform));
        };
        let previous = self
            .groups
            .iter()
            .rposition(|entry| {
                entry.view == view
                    && entry.source == *source
                    && entry.layout == *layout
                    && entry.uniform == uniform
            })
            .and_then(|index| self.groups.remove(index));
        let mut entry = previous.unwrap_or_else(|| {
            if self.groups.len() == MAX_CACHE_ENTRIES {
                self.groups.pop_front();
            }
            let group = create_binding(context.device, source, layout, &uniform);
            CachedBinding {
                view,
                source: source.clone(),
                layout: layout.clone(),
                uniform,
                group,
                last_used: self.frame,
            }
        });
        entry.last_used = self.frame;
        let group = entry.group.clone();
        self.groups.push_back(entry);
        Ok(group)
    }

    fn uniform(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: RenderViewId,
        data: LightingUniform,
    ) -> Result<Option<wgpu::Buffer>, WgpuRenderError> {
        let bytes = bytemuck::bytes_of(&data);
        let exact = self
            .uniforms
            .iter()
            .rposition(|entry| entry.view == view && bytemuck::bytes_of(&*entry.data) == bytes);
        // Queue writes run before the next submission's draws. Preserve slots that a draw has
        // already referenced in the current submission.
        let available = exact.or_else(|| {
            self.uniforms
                .iter()
                .position(|entry| entry.view == view && entry.last_used != self.frame)
                .or_else(|| {
                    if self.uniforms.len() == MAX_CACHE_ENTRIES {
                        self.uniforms
                            .iter()
                            .position(|entry| entry.last_used != self.frame)
                    } else {
                        None
                    }
                })
        });
        let mut entry = if let Some(entry) = available.and_then(|index| self.uniforms.remove(index))
        {
            entry
        } else {
            if self.uniforms.len() == MAX_CACHE_ENTRIES {
                return Ok(None);
            }
            if UNIFORM_BYTES > context.device.limits().max_buffer_size {
                return Err(WgpuRenderError::Capacity(LABEL));
            }
            let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size: UNIFORM_BYTES,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            CachedUniform {
                view,
                data: Box::new(data),
                buffer,
                last_used: self.frame,
            }
        };
        if exact.is_none() {
            if entry.view != view {
                self.groups.retain(|group| group.uniform != entry.buffer);
                entry.view = view;
            }
            context.write_buffer(&entry.buffer, 0, bytes);
            *entry.data = data;
        }
        entry.last_used = self.frame;
        let buffer = entry.buffer.clone();
        self.uniforms.push_back(entry);
        Ok(Some(buffer))
    }
}

fn create_binding(
    device: &wgpu::Device,
    source: &wgpu::TextureView,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(LABEL),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(source),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: uniform,
                    offset: 0,
                    size: wgpu::BufferSize::new(UNIFORM_BYTES),
                }),
            },
        ],
    })
}

struct Pipelines {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    cache: RenderPipelineCache<wgpu::TextureFormat, wgpu::BindGroupLayout>,
    use_index: u64,
}

impl Pipelines {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(LABEL),
                source: wgpu::ShaderSource::Wgsl(LIGHTING_2D.into()),
            }),
            cache: RenderPipelineCache::new(device, 8),
            use_index: 0,
        }
    }

    fn get(
        &mut self,
        format: wgpu::TextureFormat,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), WgpuRenderError> {
        self.use_index = self.use_index.saturating_add(1);
        self.cache
            .get_or_try_create(format, self.use_index, |device| {
                let shader = &self.shader;
                let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(LABEL),
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: shader,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: shader,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                });
                let layout = pipeline.get_bind_group_layout(0);
                Ok((pipeline, layout))
            })
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PointLightUniform {
    position: [f32; 2],
    radius: f32,
    occluder_mask: u32,
    radiance: [f32; 3],
    _padding: f32,
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LightingUniform {
    clip_to_world: [[f32; 4]; 3],
    viewport: [f32; 4],
    ambient: [f32; 3],
    light_count: u32,
    point_lights: [PointLightUniform; MAX_POINT_LIGHTS],
    occluders: [[f32; 4]; MAX_LIGHT_OCCLUDERS],
}

impl LightingUniform {
    fn capture(
        viewport: ViewportRect,
        mapping: ViewMapping2d,
        lighting: &LightingSnapshot2d,
    ) -> Self {
        let mut data = Self {
            clip_to_world: mapping
                .clip_to_world_matrix()
                .to_cols_array_2d()
                .map(|[x, y, z]| [x, y, z, 0.0]),
            viewport: [
                viewport.physical_x as f32,
                viewport.physical_y as f32,
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            ambient: lighting.ambient().to_array(),
            light_count: lighting.point_lights().len() as u32,
            ..Self::zeroed()
        };
        for (entry, &occluder) in data.occluders.iter_mut().zip(lighting.occluders()) {
            *entry = [
                occluder.min.x,
                occluder.min.y,
                occluder.max.x,
                occluder.max.y,
            ];
        }
        for (entry, &light) in data.point_lights.iter_mut().zip(lighting.point_lights()) {
            let mut occluder_mask = 0;
            for (index, &occluder) in lighting.occluders().iter().enumerate() {
                if occluder.overlaps_light(light) {
                    occluder_mask |= 1 << index;
                }
            }
            *entry = PointLightUniform {
                position: light.position.to_array(),
                radius: light.radius,
                occluder_mask,
                radiance: light.radiance.to_array(),
                _padding: 0.0,
            };
        }
        data
    }
}

#[cfg(test)]
mod tests;
