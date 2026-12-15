use super::{
    schedule::texture,
    screen_lighting::{INDIRECT_FORMAT as FORMAT, NEUTRAL_INDIRECT},
};
use crate::shader::builtin::GTAO;
use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_render_core::gpu::ViewStepId;
use nara_render_core::{
    Extent2d, ExtractedView, RenderViewId, ViewportRect,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, RenderTargetView, ViewPassResources,
        ViewTemporalContext, WgpuRenderError, begin_color_pass, bind_group, buffer_binding,
        texture_binding,
    },
};

use crate::{GtaoSettings, Render3dShared, ViewJitter3d};
use nara_render_data::SsilSettings;

use super::{
    motion::MotionBindings,
    pipeline::{DEPTH_FORMAT, RasterPipeline, buffer_entry, depth_texture_entry},
    scene::Camera,
    schedule, set_viewport, validate_viewport,
};

mod history;
pub(super) use history::history_descriptors;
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

pub(super) struct GtaoPipelines {
    evaluate: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    pending: Option<(RenderViewId, wgpu::Buffer, Extent2d)>,
    history: history::OpaqueHistory,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SsilHistoryAdmission {
    Disabled,
    Reserved,
    Exhausted,
}

impl GtaoPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(EVALUATE),
            source: wgpu::ShaderSource::Wgsl(GTAO.into()),
        });
        Self {
            evaluate: create_pipeline(device, &shader, EVALUATE, "fs_gtao", &[Some(FORMAT.into())]),
            blur: create_pipeline(
                device,
                &shader,
                BLUR,
                "fs_gtao_blur",
                &[Some(FORMAT.into())],
            ),
            pending: None,
            history: history::OpaqueHistory::new(device, &shader),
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
        (depth, raw): (RenderTargetView<'_>, RenderTargetView<'_>),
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
            self.history.previous(context, view, temporal, neutral)?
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
        let history = history.map_or_else(
            || std::array::from_fn(|_| neutral.clone()),
            |history| history.views,
        );
        let uniform = context.upload_buffer(
            "nara_3d_gtao_view",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        record(
            context,
            (
                &self.evaluate,
                EVALUATE,
                wgpu::LoadOp::Clear(NEUTRAL_INDIRECT),
            ),
            if half {
                ViewportRect::from_extent(extent).expect("nonempty GTAO extent")
            } else {
                view.viewport
            },
            &uniform,
            depth,
            LightingInput::History(&history),
            raw,
        );
        // The graph records evaluate and then blur before advancing to the next view.
        self.pending = Some((view.id, uniform, extent));
        Ok(admission)
    }

    /// Filters visibility against the same depth, writing the input for indirect PBR lighting.
    pub(super) fn blur(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        depth: RenderTargetView<'_>,
        raw: RenderTargetView<'_>,
        filtered: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, uniform, extent) = self
            .pending
            .take()
            .filter(|(id, ..)| *id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D GTAO blur requires evaluation of the same view",
            ))?;
        validate_attachments(view.viewport, depth, raw, extent, filtered)?;
        record(
            context,
            (&self.blur, BLUR, wgpu::LoadOp::Clear(NEUTRAL_INDIRECT)),
            view.viewport,
            &uniform,
            depth,
            LightingInput::Raw(raw.view),
            filtered,
        );
        Ok(())
    }

    pub(super) fn capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        pass: ViewPassResources<'_>,
        exposure: f32,
        neutral: &wgpu::TextureView,
    ) -> Result<(), WgpuRenderError> {
        self.history.capture(context, view, pass, exposure, neutral)
    }
}

#[derive(Default)]
pub(super) struct NormalPipelines {
    pipeline: Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    groups: MotionBindings,
}

impl NormalPipelines {
    pub(super) fn prune(&mut self, frame: u64) {
        self.groups.prune(frame);
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter): (&ExtractedView, ViewJitter3d),
        graph: ViewPassResources<'_>,
        step: ViewStepId,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let preserve = step == schedule::NORMAL_LOAD;
        let settings = GtaoView::for_reconstruction(view, 0.0, 0.0, jitter).ok_or(
            WgpuRenderError::InvalidTarget("3D normal reconstruction requires a valid camera"),
        )?;
        let (uniform, residency) = context.upload_buffer_with_allocation(
            NORMAL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&settings),
        )?;
        let (pipeline, layout) = self.pipeline.get_or_insert_with(|| {
            let shader = context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(NORMAL),
                    source: wgpu::ShaderSource::Wgsl(GTAO.into()),
                });
            let pipeline = create_pipeline(
                context.device,
                &shader,
                NORMAL,
                "fs_view_normal",
                &[Some(NORMAL_FORMAT.into())],
            );
            let layout = pipeline.get_bind_group_layout(0);
            (pipeline, layout)
        });
        let entries = [
            buffer_binding(0, &uniform, 0, VIEW_SIZE),
            texture_binding(1, graph.read(texture::DEPTH)?.target.view),
        ];
        let binding = self.groups.group(
            context,
            layout,
            (NORMAL, &entries),
            [
                Some(residency),
                graph
                    .read(texture::DEPTH)
                    .ok()
                    .and_then(|binding| binding.allocation_id),
            ],
            frame,
        );
        let mut raster = begin_color_pass(
            context.encoder,
            graph.write(texture::NORMAL)?.target.view,
            NORMAL,
            normal_load(preserve),
        );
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

enum LightingInput<'a> {
    Raw(&'a wgpu::TextureView),
    History(&'a [wgpu::TextureView; 3]),
}

fn record(
    context: &mut RenderPassContext<'_>,
    (pipeline, label, load): (&wgpu::RenderPipeline, &str, wgpu::LoadOp<wgpu::Color>),
    viewport: ViewportRect,
    uniform: &wgpu::Buffer,
    depth: RenderTargetView<'_>,
    input: LightingInput<'_>,
    output: RenderTargetView<'_>,
) {
    let mut entries = vec![
        buffer_binding(0, uniform, 0, VIEW_SIZE),
        texture_binding(1, depth.view),
    ];
    match input {
        LightingInput::Raw(raw) => entries.push(texture_binding(2, raw)),
        LightingInput::History(history) => entries.extend(
            history
                .iter()
                .enumerate()
                .map(|(i, view)| texture_binding(3 + i as u32, view)),
        ),
    }
    let binding = bind_group(
        context.device,
        label,
        &pipeline.get_bind_group_layout(0),
        &entries,
    );
    {
        let mut pass = begin_color_pass(context.encoder, output.view, label, load);
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
    }
    context.record_draw_calls(1);
}

fn create_pipeline(
    device: &wgpu::Device,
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
#[test]
fn webgpu_core_gtao_ssil_and_history_layouts() {
    for entry in [
        "fs_gtao",
        "fs_gtao_blur",
        "fs_view_normal",
        "fs_opaque_history",
    ] {
        crate::assert_webgpu_core_layout(entry, &[&layout_entries(entry)]);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/gtao/tests.rs"]
mod tests;
