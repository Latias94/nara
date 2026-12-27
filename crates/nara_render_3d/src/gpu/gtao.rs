use crate::gpu::screen_lighting::{INDIRECT_FORMAT as FORMAT, NEUTRAL_INDIRECT};
use crate::shader::builtin::GTAO;
use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_render_core::gpu::{GpuAllocationId, ResidencyBindGroupCache};
use nara_render_core::{
    Extent2d, ExtractedView, RenderViewId, ViewportRect,
    gpu::{
        BindGroupKind, GraphTexture, PooledTextureDescriptor, RenderPassContext, RenderTargetView,
        ViewTemporalContext, WgpuRenderError, begin_color_pass, bind_group, buffer_binding,
        texture_binding,
    },
};

use nara_render_data_3d::SsilSettings;
use nara_render_data_3d::{GtaoSettings, view_geometry::ViewJitter3d};

use super::bindings::{PassBindings, buffer_entry, depth_texture_entry};
use nara_render_core::gpu::{RasterPipeline, set_viewport, validate_viewport};
use nara_render_data_3d::view_geometry::CameraGeometry3d as Camera;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

mod feature_surfaces;
pub(super) use feature_surfaces::FeatureSurfaceInputs;
mod history;
pub(super) use history::{OpaqueHistoryInputs, history_descriptors};
pub(super) const NORMAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const EVALUATE: &str = "nara_3d_gtao";
const BLUR: &str = "nara_3d_gtao_blur";
const NORMAL: &str = "nara_3d_view_normal";

pub(super) fn raw_extent(
    viewport: ViewportRect,
    target: Extent2d,
    ao: Option<GtaoSettings>,
) -> Extent2d {
    if ao.is_some_and(|s| s.half_resolution) {
        Extent2d {
            width: viewport.physical_width.div_ceil(2),
            height: viewport.physical_height.div_ceil(2),
        }
    } else {
        target
    }
}

pub(super) const fn descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, FORMAT)
}

pub(super) const fn normal_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, NORMAL_FORMAT)
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct GtaoEvalKey {
    uniform: wgpu::Buffer,
    depth: wgpu::TextureView,
    history: [wgpu::TextureView; 3],
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct GtaoBlurKey {
    uniform: wgpu::Buffer,
    depth: wgpu::TextureView,
    raw: wgpu::TextureView,
}

pub(super) struct GtaoPipelines {
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    variants: [Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>; 2],
    evaluate_groups: ResidencyBindGroupCache<GtaoEvalKey>,
    blur_groups: ResidencyBindGroupCache<GtaoBlurKey>,
    pending: Option<(RenderViewId, wgpu::Buffer, GpuAllocationId, Extent2d)>,
    history: Option<history::OpaqueHistory>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SsilHistoryAdmission {
    Disabled,
    Reserved,
    Exhausted,
}

impl GtaoPipelines {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(EVALUATE),
            source: wgpu::ShaderSource::Wgsl(GTAO().into()),
        });
        Self {
            shader,
            cache: cache.cloned(),
            variants: Default::default(),
            evaluate_groups: Default::default(),
            blur_groups: Default::default(),
            pending: None,
            history: None,
        }
    }
    pub(super) fn prewarm(&mut self, device: &wgpu::Device, index: usize) -> bool {
        if index == 2 {
            let hit = self.history.is_some();
            self.history.get_or_insert_with(|| {
                history::OpaqueHistory::new(device, self.cache.as_ref(), &self.shader)
            });
            return hit;
        }
        let hit = self.variants[index].is_some();
        self.variants[index].get_or_insert_with(|| {
            let (label, entry) = [(EVALUATE, "fs_gtao"), (BLUR, "fs_gtao_blur")][index];
            let pipeline = create_pipeline(
                device,
                self.cache.as_ref(),
                &self.shader,
                label,
                entry,
                &[Some(FORMAT.into())],
            );
            let layout = pipeline.get_bind_group_layout(0);
            (pipeline, layout)
        });
        hit
    }
    pub(super) fn begin_frame(&mut self) {
        self.evaluate_groups.begin_frame();
        self.blur_groups.begin_frame();
        if let Some(history) = &mut self.history {
            history.begin_frame();
        }
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Estimates ambient visibility from single-sample reverse-Z depth.
    pub(super) fn evaluate(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter, temporal): (&ExtractedView, ViewJitter3d, ViewTemporalContext),
        (ao, ssil): (Option<GtaoSettings>, Option<SsilSettings>),
        (depth, depth_alloc, raw): (
            RenderTargetView<'_>,
            Option<GpuAllocationId>,
            RenderTargetView<'_>,
        ),
        neutral: &wgpu::TextureView,
    ) -> Result<SsilHistoryAdmission, WgpuRenderError> {
        self.clear_pending();
        let extent = raw_extent(view.viewport, depth.extent, ao);
        validate_viewport(view.viewport, depth.extent)?;
        if raw.extent != extent || raw.format != FORMAT || depth.format != DEPTH_FORMAT {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid GTAO evaluation target",
            ));
        }
        let half = ao.is_some_and(|s| s.half_resolution);
        let mut uniform = GtaoView::for_reconstruction(
            view,
            ao.map_or(0.0, |ao| ao.radius),
            ao.map_or(0.0, |ao| ao.intensity),
            jitter,
        )
        .ok_or(WgpuRenderError::InvalidTarget(
            "3D screen-space lighting requires a valid camera",
        ))?;
        uniform.half_resolution = u32::from(half);
        let history = if ssil.is_some() {
            history::OpaqueHistory::previous(context, view, temporal, neutral)?
        } else {
            None
        };
        if let (Some(settings), Some(history)) = (ssil, &history)
            && history.valid
        {
            let previous = Mat4::from_translation(jitter.previous_ndc.extend(0.0))
                * temporal.prev_relative_world_to_clip;
            let delta = (Vec3::from_array(uniform.origin).as_dvec3()
                - temporal.prev_origin.as_dvec3())
            .as_vec3();
            uniform.relative_to_prev =
                (previous * Mat4::from_translation(delta)).to_cols_array_2d();
            uniform.prev_clip_to_relative = previous.inverse().to_cols_array_2d();
            uniform.ssil = [
                settings.radius,
                settings.intensity,
                settings.max_radiance,
                settings.temporal_blend,
            ];
            uniform.bounce_limit = settings.bounce_limit / settings.intensity.max(1.0);
        }
        let admission = match (ssil, &history) {
            (None, _) => SsilHistoryAdmission::Disabled,
            (Some(_), Some(_)) => SsilHistoryAdmission::Reserved,
            (Some(_), None) => SsilHistoryAdmission::Exhausted,
        };
        let (history, history_residencies) = history.map_or_else(
            || (std::array::from_fn(|_| neutral.clone()), [None; 3]),
            |history| (history.views, history.residencies),
        );
        let (uniform, uniform_alloc) = context.upload_buffer_with_allocation(
            "nara_3d_gtao_view",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        self.prewarm(context.device, 0);
        let (pipeline, layout) = self.variants[0].as_ref().expect("prepared GTAO pipeline");
        let key = GtaoEvalKey {
            uniform: uniform.clone(),
            depth: depth.view.clone(),
            history: history.clone(),
        };
        let binding = self.evaluate_groups.optional(
            key,
            [
                Some(uniform_alloc),
                depth_alloc,
                history_residencies[0],
                history_residencies[1],
                history_residencies[2],
            ],
            || {
                let entries = [
                    buffer_binding(0, &uniform, 0, VIEW_SIZE),
                    texture_binding(1, depth.view),
                    texture_binding(3, &history[0]),
                    texture_binding(4, &history[1]),
                    texture_binding(5, &history[2]),
                ];
                bind_group(context.device, EVALUATE, layout, &entries)
            },
        );
        record_bound(
            context,
            (pipeline, EVALUATE, wgpu::LoadOp::Clear(NEUTRAL_INDIRECT)),
            if half {
                ViewportRect::from_extent(extent).expect("nonempty GTAO extent")
            } else {
                view.viewport
            },
            &binding,
            raw,
        );
        // The graph records evaluate and then blur before advancing to the next view.
        self.pending = Some((view.id, uniform, uniform_alloc, extent));
        Ok(admission)
    }

    /// Filters visibility against the same depth, writing the input for indirect PBR lighting.
    pub(super) fn blur(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        (depth, depth_alloc): (RenderTargetView<'_>, Option<GpuAllocationId>),
        (raw, raw_alloc): (RenderTargetView<'_>, Option<GpuAllocationId>),
        filtered: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, uniform, uniform_alloc, extent) = self
            .pending
            .take()
            .filter(|(id, ..)| *id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D GTAO blur requires evaluation of the same view",
            ))?;
        validate_attachments(view.viewport, depth, raw, extent, filtered)?;
        self.prewarm(context.device, 1);
        let (pipeline, layout) = self.variants[1].as_ref().expect("prepared GTAO pipeline");
        let key = GtaoBlurKey {
            uniform: uniform.clone(),
            depth: depth.view.clone(),
            raw: raw.view.clone(),
        };
        let binding =
            self.blur_groups
                .optional(key, [Some(uniform_alloc), depth_alloc, raw_alloc], || {
                    let entries = [
                        buffer_binding(0, &uniform, 0, VIEW_SIZE),
                        texture_binding(1, depth.view),
                        texture_binding(2, raw.view),
                    ];
                    bind_group(context.device, BLUR, layout, &entries)
                });
        record_bound(
            context,
            (pipeline, BLUR, wgpu::LoadOp::Clear(NEUTRAL_INDIRECT)),
            view.viewport,
            &binding,
            filtered,
        );
        Ok(())
    }

    pub(super) fn capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        inputs: history::OpaqueHistoryInputs<'_>,
        exposure: f32,
        neutral: &wgpu::TextureView,
    ) -> Result<(), WgpuRenderError> {
        self.prewarm(context.device, 2);
        self.history
            .as_mut()
            .expect("prepared history")
            .capture(context, view, inputs, exposure, neutral)
    }
}

#[derive(Default)]
pub(super) struct NormalPipelines {
    pipeline: Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    groups: PassBindings,
    feature: [Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>; 3],
}

impl NormalPipelines {
    pub(super) fn prewarm(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> bool {
        let hit = self.pipeline.is_some();
        self.pipeline.get_or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(NORMAL),
                source: wgpu::ShaderSource::Wgsl(GTAO().into()),
            });
            let pipeline = create_pipeline(
                device,
                cache,
                &shader,
                NORMAL,
                "fs_view_normal",
                &[Some(NORMAL_FORMAT.into())],
            );
            let layout = pipeline.get_bind_group_layout(0);
            (pipeline, layout)
        });
        hit
    }

    pub(super) fn begin_frame(&mut self) {
        self.groups.begin_frame();
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter): (&ExtractedView, ViewJitter3d),
        (depth, normal): (GraphTexture<'_>, RenderTargetView<'_>),
        preserve: bool,
    ) -> Result<(), WgpuRenderError> {
        let settings = GtaoView::for_reconstruction(view, 0.0, 0.0, jitter).ok_or(
            WgpuRenderError::InvalidTarget("3D normal reconstruction requires a valid camera"),
        )?;
        let (uniform, residency) = context.upload_buffer_with_allocation(
            NORMAL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&settings),
        )?;
        self.prewarm(context.device, context.pipeline_cache());
        let (pipeline, layout) = self.pipeline.as_ref().unwrap();
        let entries = [
            buffer_binding(0, &uniform, 0, VIEW_SIZE),
            texture_binding(1, depth.target.view),
        ];
        let binding = self.groups.group(
            context.device,
            layout,
            (BindGroupKind::PostProcess, NORMAL, &entries),
            [Some(residency), depth.allocation_id],
        );
        let mut raster =
            begin_color_pass(context.encoder, normal.view, NORMAL, normal_load(preserve));
        set_viewport(&mut raster, view.viewport);
        raster.set_pipeline(pipeline);
        raster.set_bind_group(0, &binding, &[]);
        raster.draw(0..3, 0..1);
        drop(raster);
        context.record_draw_calls(1);
        Ok(())
    }
}

fn normal_load(preserve: bool) -> wgpu::LoadOp<wgpu::Color> {
    if preserve {
        wgpu::LoadOp::Load
    } else {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GtaoView {
    clip_to_relative: [[f32; 4]; 4],
    viewport: [u32; 4],
    orthographic_view_intensity: [f32; 4],
    radius: f32,
    half_resolution: u32,
    padding: [f32; 2],
    world_to_view_normal: [[f32; 4]; 3],
    relative_to_prev: [[f32; 4]; 4],
    prev_clip_to_relative: [[f32; 4]; 4],
    ssil: [f32; 4],
    origin: [f32; 3],
    bounce_limit: f32,
}

const VIEW_SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(size_of::<GtaoView>() as u64);

impl GtaoView {
    fn for_reconstruction(
        view: &ExtractedView,
        radius: f32,
        intensity: f32,
        jitter: ViewJitter3d,
    ) -> Option<Self> {
        let camera = Camera::new(view.mapping_3d()?)?;
        let (origin, orthographic_view) = if camera.eye.w == 0.0 {
            (camera.near_center, -camera.forward)
        } else {
            (camera.eye.truncate(), Vec3::ZERO)
        };
        let clip_to_relative = jitter.raster_clip_inverse(
            Mat4::from_translation(-origin) * camera.mapping.clip_to_world_matrix(),
        );
        if !clip_to_relative.is_finite() {
            return None;
        }
        let world_to_view_normal = camera.world_to_view_normal();
        let viewport = view.viewport;
        Some(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            orthographic_view_intensity: orthographic_view.extend(intensity).to_array(),
            radius,
            padding: [0.0; 2],
            world_to_view_normal: [
                world_to_view_normal.x_axis.extend(0.0).to_array(),
                world_to_view_normal.y_axis.extend(0.0).to_array(),
                world_to_view_normal.z_axis.extend(0.0).to_array(),
            ],
            origin: origin.to_array(),
            ..Self::zeroed()
        })
    }
}

fn validate_attachments(
    viewport: ViewportRect,
    depth: RenderTargetView<'_>,
    raw: RenderTargetView<'_>,
    extent: Extent2d,
    output: RenderTargetView<'_>,
) -> Result<(), WgpuRenderError> {
    validate_viewport(viewport, output.extent)?;
    if output.format != FORMAT
        || depth.format != DEPTH_FORMAT
        || depth.extent != output.extent
        || raw.format != FORMAT
        || raw.extent != extent
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid 3D GTAO attachments",
        ));
    }
    Ok(())
}

fn record_bound(
    context: &mut RenderPassContext<'_>,
    (pipeline, label, load): (&wgpu::RenderPipeline, &str, wgpu::LoadOp<wgpu::Color>),
    viewport: ViewportRect,
    binding: &wgpu::BindGroup,
    output: RenderTargetView<'_>,
) {
    {
        let mut pass = begin_color_pass(context.encoder, output.view, label, load);
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, binding, &[]);
        pass.draw(0..3, 0..1);
    }
    context.record_draw_calls(1);
}

fn create_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    shader: &wgpu::ShaderModule,
    label: &str,
    fragment: &str,
    targets: &[Option<wgpu::ColorTargetState>],
) -> wgpu::RenderPipeline {
    let group = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &layout_entries(fragment),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&group)],
        immediate_size: 0,
    });
    RasterPipeline {
        layout: Some(&layout),
        cache,
        ..RasterPipeline::fullscreen(label, shader, fragment, targets)
    }
    .create(device)
}

fn layout_entries(fragment: &str) -> Vec<wgpu::BindGroupLayoutEntry> {
    let stage = wgpu::ShaderStages::FRAGMENT;
    let uniform = wgpu::BufferBindingType::Uniform;
    let depth = depth_texture_entry(1, wgpu::TextureViewDimension::D2);
    let texture = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: stage,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let view = buffer_entry::<GtaoView>(0, stage, uniform);
    match fragment {
        "fs_gtao" => vec![view, depth, texture(3), texture(4), texture(5)],
        "fs_gtao_blur" => vec![view, depth, texture(2)],
        "fs_view_normal" => vec![view, depth],
        "fs_opaque_history" => vec![
            depth,
            texture(2),
            texture(6),
            buffer_entry::<[f32; 4]>(7, stage, uniform),
        ],
        _ => unreachable!("unknown screen lighting entry {fragment}"),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/passes/gtao.rs"]
mod tests;
