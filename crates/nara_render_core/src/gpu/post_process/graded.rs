use super::*;
use crate::gpu::{
    CompositeFusionPlan, CompositeParameters, GradingSnapshot, binding, texture_binding,
};
use nara_asset::image::ImageContentHash;
type GradeKey = (wgpu::Buffer, [wgpu::TextureView; 5]);
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum LutKey {
    Edit(crate::RenderViewId),
    Snapshot(Option<ImageContentHash>),
}
struct LutTexture {
    view: wgpu::TextureView,
    resident: crate::gpu::ResidentBytes,
    uploaded: std::cell::Cell<Option<ImageContentHash>>,
}
pub(super) struct Graded {
    layout: wgpu::BindGroupLayout,
    pub(super) pipeline: wgpu::PipelineLayout,
    pub(super) shader: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    groups: BindingCache<GradeKey, wgpu::BindGroup>,
    luts: HashMap<(u32, LutKey), (LutTexture, (u64, u64))>,
    lut_use: u64,
    frame: u64,
}
impl Graded {
    const MAX_CACHED_LUTS: usize = 32;

    pub fn try_new(device: &wgpu::Device) -> Result<Self, WgpuRenderError> {
        if !crate::gpu::composite_run::supports_fused_composite(&device.limits()) {
            return Err(WgpuRenderError::Capacity("fused composite bindings"));
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_fused"),
            entries: &crate::gpu::composite_run::layout_entries(),
        });
        let pipeline = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_fused"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_fused"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::FUSED_COMPOSITE.into()),
        });
        Ok(Self {
            layout,
            pipeline,
            shader,
            pipelines: HashMap::new(),
            groups: Default::default(),
            luts: HashMap::new(),
            lut_use: 0,
            frame: 0,
        })
    }
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.groups.prune(self.frame);
        self.trim_luts(Self::MAX_CACHED_LUTS);
    }
    fn trim_luts(&mut self, max: usize) {
        while self.luts.len() > max {
            let Some(oldest) = self
                .luts
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(&key, _)| key)
            else {
                break;
            };
            if let Some((evicted, _)) = self.luts.remove(&oldest) {
                self.groups
                    .retain(|(_, views)| views[1] != evicted.view && views[2] != evicted.view);
            }
        }
    }
    fn lut(
        &mut self,
        context: &mut RenderPassContext<'_>,
        grade: &GradingSnapshot,
        i: usize,
    ) -> (wgpu::TextureView, f32) {
        let lut = [&grade.settings.lut, &grade.settings.secondary_lut][i].as_ref();
        let max_3d = context.device.limits().max_texture_dimension_3d;
        let image = grade.images[i].as_ref().filter(|image| {
            image.extent().width <= max_3d
                && lut.is_some_and(|l| l.accepts(image))
                && image.try_resident_base_pixels().is_some()
        });
        let side = if image.is_some() {
            lut.map_or(1, |l| l.size())
        } else {
            1
        };
        let domain = if image.is_none() {
            0.
        } else if lut.is_some_and(|l| l.domain == LutDomain::Srgb) {
            2.
        } else {
            1.
        };
        let hash = image.map(|im| im.content_hash());
        // One grading invocation per view per submission. Queue writes are ordered
        // after the previous submission. Dual snapshots must never share an edit slot.
        let key = match context.active_view_id() {
            Some(view) if i == 0 && grade.settings.secondary_lut.is_none() && image.is_some() => {
                LutKey::Edit(view)
            }
            _ => LutKey::Snapshot(hash),
        };
        let cache_key = (side, key);
        if !self.luts.contains_key(&cache_key) {
            self.trim_luts(Self::MAX_CACHED_LUTS.saturating_sub(1));
        }
        self.lut_use = self.lut_use.saturating_add(1);
        let (view, used) = self.luts.entry(cache_key).or_insert_with(|| {
            let size = wgpu::Extent3d {
                width: side,
                height: side,
                depth_or_array_layers: side,
            };
            let texture = context.create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_fused_lut"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D3,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            (
                LutTexture {
                    view: texture.create_view(&Default::default()),
                    resident: context
                        .gpu_context()
                        .callbacks()
                        .track_residency(u64::from(side).pow(3) * 4),
                    uploaded: Default::default(),
                },
                (self.frame, self.lut_use),
            )
        });
        *used = (self.frame, self.lut_use);
        if view.uploaded.get() != hash
            && let Some(pixels) = image.and_then(|im| im.try_resident_base_pixels())
        {
            let texture = view.view.texture();
            context.write_texture(
                texture.as_image_copy(),
                pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(side * 4),
                    rows_per_image: Some(side),
                },
                texture.size(),
            );
            view.uploaded.set(hash);
        }
        context.retain_for_submission(view.resident.clone());
        (view.view.clone(), domain)
    }
    pub fn draw(
        &mut self,
        context: &mut RenderPassContext<'_>,
        bindings: &mut PostProcessBindings,
        plan: &CompositeFusionPlan,
        pass: GraphPass<'_>,
        bloom: Option<wgpu::TextureView>,
    ) -> Result<(), WgpuRenderError> {
        let mut run = crate::gpu::composite_run::FusedRun::from_plan(plan).ok_or(
            WgpuRenderError::InvalidTarget("invalid fused composite order"),
        )?;
        let grade = run
            .grading
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget("missing grading snapshot"))?;
        let (a, primary) = self.lut(context, grade, 0);
        let (b, secondary) = if grade.images[1].is_some() {
            self.lut(context, grade, 1)
        } else {
            (a.clone(), 0.0)
        };
        run.uniform.set_grading(&grade.settings, primary, secondary);
        if run.grain_animated {
            run.uniform.grain_meta[0] = context.frame.frame_index() as u32;
        }
        let explicit = plan.invocations.iter().any(|i| {
            matches!(
                i.parameters,
                CompositeParameters::Tonemap {
                    exposure: Some(_),
                    ..
                }
            )
        });
        let exposure = if explicit {
            Some(
                pass.read(1 + usize::from(bloom.is_some()))?
                    .target
                    .view
                    .clone(),
            )
        } else {
            context
                .active_view_id()
                .and_then(|id| context.view_exposure(id))
                .cloned()
        };
        if exposure.is_some() {
            run.uniform.stages[0] |= 2;
        }
        let buffer = context.upload_buffer(
            "nara_fused",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&run.uniform),
        )?;
        let device = context.device;
        let source = pass.read(0)?.target.view;
        let key = (
            buffer,
            [
                source.clone(),
                a,
                b,
                bloom.unwrap_or_else(|| source.clone()),
                exposure.unwrap_or_else(|| source.clone()),
            ],
        );
        let group = self.groups.get_or_create(&key, self.frame, || {
            crate::gpu::bind_group_with_kind(
                device,
                crate::gpu::BindGroupKind::PostProcess,
                "nara_fused",
                &self.layout,
                &[
                    texture_binding(0, &key.1[0]),
                    binding(
                        1,
                        wgpu::BindingResource::Sampler(&bindings.layouts.linear_sampler),
                    ),
                    binding(
                        2,
                        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &key.0,
                            offset: 0,
                            size: wgpu::BufferSize::new(std::mem::size_of::<
                                crate::gpu::composite_run::CompositeUniform,
                            >() as u64),
                        }),
                    ),
                    texture_binding(3, &key.1[1]),
                    texture_binding(4, &key.1[2]),
                    texture_binding(5, &key.1[3]),
                    texture_binding(6, &key.1[4]),
                ],
            )
        });
        let target = pass.write(0)?.target;
        let pipeline = self.pipelines.entry(target.format).or_insert_with(|| {
            create_fullscreen_pipeline(
                device,
                "nara_fused",
                Some(&self.pipeline),
                (&self.shader, "vs_main"),
                (&self.shader, "fs_fused"),
                target.format.into(),
                context.pipeline_cache(),
            )
        });
        context.retain_for_submission(plan.invocations.clone());
        let mut draw = crate::gpu::begin_color_pass(
            context,
            target.view,
            "nara_fused",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        draw.set_pipeline(pipeline);
        draw.set_bind_group(0, group, &[]);
        let [x, y, width, height] = run.uniform.view;
        draw.set_scissor_rect(x, y, width, height);
        draw.draw(0..3, 0..1);
        drop(draw);
        context.record_draw_calls(1);
        Ok(())
    }
}
