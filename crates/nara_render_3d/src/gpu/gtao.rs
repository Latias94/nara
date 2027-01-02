use crate::gpu::screen_lighting::{INDIRECT_FORMAT as FORMAT, NEUTRAL_INDIRECT};
use crate::gpu::{GpuResult, Required};
use crate::shader::builtin::GTAO;
use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_render_core::gpu::{GpuAllocationId, LayoutEntries};
use nara_render_core::{
    Extent2d, ExtractedView, ViewportRect,
    gpu::{
        BindGroupKind, GraphTexture, PooledTextureDescriptor, RenderPassContext, RenderTargetView,
        ViewTemporalContext, WgpuRenderError, buffer_binding, color_attachment, texture_binding,
    },
};

use nara_render_data_3d::SsilSettings;
use nara_render_data_3d::{GtaoSettings, view_geometry::ViewJitter3d};

use super::bindings::{PassBindings, buffer_entry, depth_texture_entry, fullscreen};
use super::pso_delivery::Auxiliary;
use nara_render_core::gpu::validate_viewport;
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

pub(super) struct Evaluation {
    uniform: wgpu::Buffer,
    uniform_alloc: GpuAllocationId,
    extent: Extent2d,
}

pub(super) struct GtaoPipelines {
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    variants: [Option<RasterVariant>; 2],
    evaluate_groups: PassBindings,
    blur_groups: PassBindings,

    history: Option<history::OpaqueHistory>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SsilHistoryAdmission {
    Disabled,
    Reserved,
    Exhausted,
}

type RasterVariant = (wgpu::RenderPipeline, wgpu::BindGroupLayout);

impl GtaoPipelines {
    fn ensure_history(&mut self, device: &wgpu::Device) -> &mut history::OpaqueHistory {
        self.history.get_or_insert_with(|| {
            history::OpaqueHistory::new(device, self.cache.as_ref(), &self.shader)
        })
    }

    fn ensure_variant(
        &mut self,
        device: &wgpu::Device,
        index: usize,
    ) -> (&mut RasterVariant, &mut PassBindings) {
        let variant = self.variants[index].get_or_insert_with(|| {
            Auxiliary::Gtao(index).build(device, self.cache.as_ref(), &self.shader)
        });
        let groups = if index == 0 {
            &mut self.evaluate_groups
        } else {
            &mut self.blur_groups
        };
        (variant, groups)
    }

    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = crate::gpu::bindings::shader(device, EVALUATE, GTAO());
        Self {
            shader,
            cache: cache.cloned(),
            variants: Default::default(),
            evaluate_groups: PassBindings::rotating(64),
            blur_groups: Default::default(),

            history: None,
        }
    }
    pub(super) fn prewarm(&mut self, device: &wgpu::Device, index: usize) -> bool {
        if index == 2 {
            let hit = self.history.is_some();
            self.ensure_history(device);
            return hit;
        }
        let hit = self.variants[index].is_some();
        self.ensure_variant(device, index);
        hit
    }
    pub(super) fn begin_frame(&mut self) {
        self.evaluate_groups.begin_frame();
        self.blur_groups.begin_frame();
        if let Some(history) = &mut self.history {
            history.begin_frame();
        }
    }

    /// Estimates ambient visibility from single-sample reverse-Z depth.
    pub(super) fn evaluate(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter, temporal, camera_position): (
            &ExtractedView,
            ViewJitter3d,
            ViewTemporalContext,
            Option<Vec3>,
        ),
        (ao, ssil): (Option<GtaoSettings>, Option<SsilSettings>),
        (depth, depth_alloc, raw): (
            RenderTargetView<'_>,
            Option<GpuAllocationId>,
            RenderTargetView<'_>,
        ),
        neutral: &wgpu::TextureView,
    ) -> GpuResult<(SsilHistoryAdmission, Evaluation)> {
        let active = raw_extent(view.viewport, depth.extent, ao);
        let extent = raw_extent(
            ViewportRect::from_extent(depth.extent).required("invalid GTAO capacity")?,
            depth.extent,
            ao,
        );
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
            temporal.prev_origin,
            camera_position,
        )
        .required("3D screen-space lighting requires a valid camera")?;
        uniform.half_resolution = u32::from(half);
        let sampling = context
            .view_plan(view.id)
            .required("missing GTAO view plan")?
            .sampling;
        let previous = sampling.previous.unwrap_or(sampling.current).resolution;
        uniform.previous =
            nara_render_core::gpu::RegionUniform::try_from(nara_render_core::ImageRegion {
                active: previous.render_rect,
                allocation: previous.render_allocation,
            })
            .map_err(|_| WgpuRenderError::InvalidTarget("invalid SSIL history region"))?;
        uniform.raw =
            nara_render_core::gpu::RegionUniform::try_from(nara_render_core::ImageRegion {
                active: if half {
                    ViewportRect::from_extent(active).required("invalid GTAO grid")?
                } else {
                    view.viewport
                },
                allocation: extent,
            })
            .map_err(|_| WgpuRenderError::InvalidTarget("invalid GTAO region"))?;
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
            uniform.set_history(previous, settings);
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
        let (uniform, uniform_alloc) =
            crate::gpu::bindings::uniform(context, "nara_3d_gtao_view", &uniform)?;
        let ((pipeline, layout), groups) = self.ensure_variant(context.device, 0);
        let entries = [
            buffer_binding(0, &uniform, 0, VIEW_SIZE),
            texture_binding(1, depth.view),
            texture_binding(3, &history[0]),
            texture_binding(4, &history[1]),
            texture_binding(5, &history[2]),
        ];
        let binding = groups.group(
            context.device,
            layout,
            (BindGroupKind::Other, EVALUATE, &entries),
            [
                Some(uniform_alloc),
                depth_alloc,
                history_residencies[0],
                history_residencies[1],
                history_residencies[2],
            ],
        );
        record_bound(
            context,
            (pipeline, EVALUATE, wgpu::LoadOp::Clear(NEUTRAL_INDIRECT)),
            if half {
                ViewportRect::from_extent(active).expect("nonempty GTAO extent")
            } else {
                view.viewport
            },
            &binding,
            raw,
        );
        Ok((
            admission,
            Evaluation {
                uniform,
                uniform_alloc,
                extent,
            },
        ))
    }

    /// Filters visibility against the same depth, writing the input for indirect PBR lighting.
    pub(super) fn blur(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        (depth, depth_alloc): (RenderTargetView<'_>, Option<GpuAllocationId>),
        (raw, raw_alloc): (RenderTargetView<'_>, Option<GpuAllocationId>),
        filtered: RenderTargetView<'_>,
        Evaluation {
            uniform,
            uniform_alloc,
            extent,
        }: Evaluation,
    ) -> GpuResult {
        validate_attachments(view.viewport, depth, raw, extent, filtered)?;
        let ((pipeline, layout), groups) = self.ensure_variant(context.device, 1);
        let entries = [
            buffer_binding(0, &uniform, 0, VIEW_SIZE),
            texture_binding(1, depth.view),
            texture_binding(2, raw.view),
        ];
        let binding = groups.group(
            context.device,
            layout,
            (BindGroupKind::Other, BLUR, &entries),
            [Some(uniform_alloc), depth_alloc, raw_alloc],
        );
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
    ) -> GpuResult {
        self.ensure_history(context.device)
            .capture(context, view, inputs, exposure, neutral)
    }
}

#[derive(Default)]
pub(super) struct NormalPipelines {
    pipeline: Option<RasterVariant>,
    groups: PassBindings,
    feature: [Option<RasterVariant>; 3],
}

impl NormalPipelines {
    pub(super) fn prewarm(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> bool {
        let hit = self.pipeline.is_some();
        self.ensure_normal(device, cache);
        hit
    }

    fn ensure_normal(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> (&mut RasterVariant, &mut PassBindings) {
        let variant = self.pipeline.get_or_insert_with(|| {
            let shader = crate::gpu::bindings::shader(device, NORMAL, GTAO());
            Auxiliary::Normal.build(device, cache, &shader)
        });
        (variant, &mut self.groups)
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
    ) -> GpuResult {
        let (uniform, residency) = normal_uniform(context, view, jitter)?;
        let ((pipeline, layout), groups) =
            self.ensure_normal(context.device, context.pipeline_cache());
        let entries = [
            buffer_binding(0, &uniform, 0, VIEW_SIZE),
            texture_binding(1, depth.target.view),
        ];
        let binding = groups.group(
            context.device,
            layout,
            (BindGroupKind::PostProcess, NORMAL, &entries),
            [Some(residency), depth.allocation_id],
        );
        record_bound(
            context,
            (pipeline, NORMAL, normal_load(preserve)),
            view.viewport,
            &binding,
            normal,
        );
        Ok(())
    }
}

fn normal_uniform(
    context: &mut RenderPassContext<'_>,
    view: &ExtractedView,
    jitter: ViewJitter3d,
) -> GpuResult<(wgpu::Buffer, GpuAllocationId)> {
    let settings = GtaoView::for_reconstruction(
        view,
        0.0,
        0.0,
        jitter,
        Vec3::ZERO,
        context
            .view_frame_context_3d(view.id)
            .map(|v| v.camera_position),
    )
    .required("3D normal reconstruction requires a valid camera")?;
    crate::gpu::bindings::uniform(context, NORMAL, &settings)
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
    origin_delta: [f32; 3],
    bounce_limit: f32,
    previous: nara_render_core::gpu::RegionUniform,
    raw: nara_render_core::gpu::RegionUniform,
}

const VIEW_SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(size_of::<GtaoView>() as u64);

impl GtaoView {
    fn set_history(&mut self, previous: Mat4, settings: SsilSettings) {
        let delta = Vec3::from_array(self.origin_delta);
        let relative_to_prev = super::scene::rebase_clip(previous, delta, Vec3::ZERO);
        let Some(prev_inv) = previous.try_inverse() else {
            return;
        };
        if !relative_to_prev.is_finite() || !prev_inv.is_finite() {
            return;
        }
        self.relative_to_prev = relative_to_prev.to_cols_array_2d();
        self.prev_clip_to_relative = prev_inv.to_cols_array_2d();
        self.ssil = [
            settings.radius,
            settings.intensity,
            settings.max_radiance,
            settings.temporal_blend,
        ];
        self.bounce_limit = settings.bounce_limit / settings.intensity.max(1.0);
    }

    fn for_reconstruction(
        view: &ExtractedView,
        radius: f32,
        intensity: f32,
        jitter: ViewJitter3d,
        prev_origin: Vec3,
        camera_position: Option<Vec3>,
    ) -> Option<Self> {
        let camera = Camera::new(view.mapping_3d()?)?;
        let origin = camera.relative_origin(camera_position);
        let inverse = camera.relative_clip(origin).try_inverse()?;
        // Keep the orthographic near-plane anchor without forming an absolute f32 point.
        let (anchor, orthographic_view) = if camera.eye.w == 0.0 {
            (inverse.project_point3(Vec3::Z), -camera.forward)
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };
        let clip_to_relative =
            jitter.raster_clip_inverse(Mat4::from_translation(-anchor) * inverse);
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
            origin_delta: (origin.as_dvec3() - prev_origin.as_dvec3() + anchor.as_dvec3())
                .as_vec3()
                .to_array(),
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
) -> GpuResult {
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
    let color = color_attachment(output.view, load, None);
    fullscreen(context, label, viewport, pipeline, binding, &[color]);
}

pub(super) fn layout_entries(fragment: &str) -> Vec<wgpu::BindGroupLayoutEntry> {
    let stage = wgpu::ShaderStages::FRAGMENT;
    let uniform = wgpu::BufferBindingType::Uniform;
    let depth = depth_texture_entry(1, wgpu::TextureViewDimension::D2);
    let texture = |binding| {
        LayoutEntries(stage).at(
            binding,
            LayoutEntries::sampled(
                wgpu::TextureSampleType::Float { filterable: false },
                wgpu::TextureViewDimension::D2,
                false,
            ),
        )
    };
    let view = buffer_entry::<GtaoView>(0, stage, uniform);
    match fragment {
        "fs_gtao" => vec![view, depth, texture(3), texture(4), texture(5)],
        "fs_gtao_blur" => vec![view, depth, texture(2)],
        "fs_view_normal" => vec![view, depth],
        "fs_opaque_history" => vec![
            view,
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
pub(in crate::gpu) mod tests;
