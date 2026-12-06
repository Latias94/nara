use std::{
    collections::{HashMap, VecDeque},
    mem::size_of,
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::io::{self, Write};

use nara_render_core::{
    ExtractedView, MAX_VIEWS_PER_TARGET, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d,
    ViewportRect, shader::builtin::LIGHTING_2D,
};

use crate::lighting::{LightingSnapshot2d, MAX_LIGHT_OCCLUDERS, MAX_LIGHTS, ViewLightingStats2d};

use super::{RenderPassContext, RenderPipelineCache, RenderTargetView, WgpuRenderError};
use nara_render_core::gpu::premultiplied_clear_color;

pub(super) const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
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
    diagnostics_frame: Option<Arc<()>>,
    overflowing_views: HashMap<(RenderTarget, RenderViewId), LightingOverflow>,
}

struct LightingOverflow {
    frame: u64,
    lights: bool,
    occluders: bool,
}

impl LightPass2d {
    /// Starts a submission after the previous one was submitted or discarded.
    /// Call even when the frame has no lighting so idle source bindings can expire.
    pub fn begin_frame(&mut self) {
        let bindings = &mut self.bindings;
        self.diagnostics_frame = None;
        bindings.frame = bindings.frame.saturating_add(1);
        // Bind groups keep backing textures alive even after the pool evicts them.
        bindings.groups.retain(|entry| {
            bindings.frame.saturating_sub(entry.last_used) <= RETAIN_BINDING_FRAMES
        });
    }

    pub(super) fn finish_target(&mut self, target: RenderTarget) {
        self.overflowing_views.retain(|(pending, _), overflow| {
            *pending != target || overflow.frame == self.bindings.frame
        });
    }

    pub(super) fn retire_target(&mut self, target: RenderTarget) {
        self.overflowing_views
            .retain(|(pending, _), _| *pending != target);
    }

    /// Discards uniforms and source bindings used by a rejected submission.
    pub fn abort_frame(&mut self) {
        self.diagnostics_frame = None;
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
        self.execute_layers(context, view, source, None, lighting)
    }

    pub(super) fn execute_layers(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        source: RenderTargetView<'_>,
        unlit: Option<RenderTargetView<'_>>,
        lighting: &LightingSnapshot2d,
    ) -> Result<(), WgpuRenderError> {
        let mapping = view.mapping_2d().ok_or(WgpuRenderError::InvalidTarget(
            "2D lighting requires a 2D view",
        ))?;
        let target = context.target;
        let valid_source = |source: RenderTargetView<'_>| {
            source.format == SOURCE_FORMAT
                && source.extent == target.extent
                && source.view.texture() != target.view.texture()
                && source.view.texture().sample_count() == 1
        };
        if !valid_source(source)
            || unlit.is_some_and(|unlit| {
                !valid_source(unlit) || unlit.view.texture() == source.view.texture()
            })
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
            .get(target.format, unlit.is_some())?;
        let data = LightingUniform::capture(view.viewport, mapping, lighting);
        let binding = self.bindings.bind(
            context,
            view.id,
            data,
            source.view,
            unlit.map(|target| target.view),
            &layout,
        )?;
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
        self.record_budget(view.id, context.frame.target().logical_id(), lighting);
        Ok(())
    }

    fn record_budget(
        &mut self,
        view: RenderViewId,
        target: RenderTarget,
        lighting: &LightingSnapshot2d,
    ) {
        let counts = lighting.stats();
        let stats = ViewLightingStats2d {
            view,
            target,
            counts,
        };
        if let Some(diagnostics) = lighting.diagnostics() {
            diagnostics.record(self.diagnostics_frame.get_or_insert_default(), stats);
        }
        if self.should_warn(stats) {
            let message = format!(
                "warning[nara.2d.lighting.overflow] 2D lighting budget exceeded for view \
                 {view:?} on {target:?}. Applied {} of {} point lights ({} dropped), {} of {} \
                 spot lights ({} dropped), and {} of {} occluders ({} dropped). The shared \
                 light limit is {MAX_LIGHTS} and the occluder limit is {MAX_LIGHT_OCCLUDERS}.",
                counts.point_lights.applied,
                counts.point_lights.submitted,
                counts.point_lights.dropped(),
                counts.spot_lights.applied,
                counts.spot_lights.submitted,
                counts.spot_lights.dropped(),
                counts.occluders.applied,
                counts.occluders.submitted,
                counts.occluders.dropped(),
            );
            #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
            {
                use wgpu::web_sys::{
                    js_sys::{Function, Reflect, global},
                    wasm_bindgen::{JsCast, JsValue},
                };

                // Standalone render_2d builds do not enable web-sys's console feature.
                if let Ok(console) = Reflect::get(&global(), &JsValue::from_str("console"))
                    && let Ok(warn) = Reflect::get(&console, &JsValue::from_str("warn"))
                    && let Some(warn) = warn.dyn_ref::<Function>()
                {
                    let _ = warn.call1(&console, &JsValue::from_str(&message));
                }
            }
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            let _ = writeln!(io::stderr().lock(), "{message}");
        }
    }

    fn should_warn(&mut self, stats: ViewLightingStats2d) -> bool {
        let key = (stats.target, stats.view);
        let lights =
            stats.counts.point_lights.dropped() != 0 || stats.counts.spot_lights.dropped() != 0;
        let occluders = stats.counts.occluders.dropped() != 0;
        if !lights && !occluders {
            self.overflowing_views.remove(&key);
            return false;
        }
        self.overflowing_views
            .insert(
                key,
                LightingOverflow {
                    frame: self.bindings.frame,
                    lights,
                    occluders,
                },
            )
            .is_none_or(|previous| {
                (lights && !previous.lights) || (occluders && !previous.occluders)
            })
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
    unlit: Option<wgpu::TextureView>,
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
        unlit: Option<&wgpu::TextureView>,
        layout: &wgpu::BindGroupLayout,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let Some(uniform) = self.uniform(context, view, data)? else {
            let uniform = context.upload_buffer(
                LABEL,
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&data),
            )?;
            return Ok(create_binding(
                context.device,
                source,
                unlit,
                layout,
                &uniform,
            ));
        };
        let previous = self
            .groups
            .iter()
            .rposition(|entry| {
                entry.view == view
                    && entry.source == *source
                    && entry.unlit.as_ref() == unlit
                    && entry.layout == *layout
                    && entry.uniform == uniform
            })
            .and_then(|index| self.groups.remove(index));
        let mut entry = previous.unwrap_or_else(|| {
            if self.groups.len() == MAX_CACHE_ENTRIES {
                self.groups.pop_front();
            }
            let group = create_binding(context.device, source, unlit, layout, &uniform);
            CachedBinding {
                view,
                source: source.clone(),
                unlit: unlit.cloned(),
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
    unlit: Option<&wgpu::TextureView>,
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
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(unlit.unwrap_or(source)),
            },
        ][..2 + usize::from(unlit.is_some())],
    })
}

struct Pipelines {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    cache: RenderPipelineCache<(wgpu::TextureFormat, bool), wgpu::BindGroupLayout>,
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
        mixed: bool,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), WgpuRenderError> {
        self.use_index = self.use_index.saturating_add(1);
        self.cache
            .get_or_try_create((format, mixed), self.use_index, |device| {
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
                        entry_point: Some(if mixed { "fs_mixed" } else { "fs_main" }),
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
struct LightUniform {
    position: [f32; 2],
    radius: f32,
    occluder_mask: u32,
    radiance: [f32; 3],
    _padding: f32,
    cone: [f32; 4],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LightingUniform {
    clip_to_world: [[f32; 4]; 3],
    viewport: [f32; 4],
    ambient: [f32; 3],
    light_count: u32,
    lights: [LightUniform; MAX_LIGHTS],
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
            light_count: (lighting.point_lights().len() + lighting.spot_lights().len()) as u32,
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
        let point_lights = lighting
            .point_lights()
            .iter()
            .map(|&light| (light, [0.0; 4]));
        let spot_lights = lighting.spot_lights().iter().map(|spot| {
            let cone = [
                spot.direction.x,
                spot.direction.y,
                spot.inner_cos,
                spot.outer_cos,
            ];
            (spot.light, cone)
        });
        for (entry, (light, cone)) in data.lights.iter_mut().zip(point_lights.chain(spot_lights)) {
            let mut occluder_mask = 0;
            for (index, &occluder) in lighting.occluders().iter().enumerate() {
                if occluder.overlaps_light(light) {
                    occluder_mask |= 1 << index;
                }
            }
            *entry = LightUniform {
                position: light.position.to_array(),
                radius: light.radius,
                occluder_mask,
                radiance: light.radiance.to_array(),
                _padding: 0.0,
                cone,
            };
        }
        data
    }
}

#[cfg(test)]
mod tests;
