use super::*;
use crate::gpu::{
    CompositeFusionPlan, CompositeParameters, GradingSnapshot, binding, texture_binding,
};
use nara_asset::image::ImageContentHash;
type GradeKey = (wgpu::Buffer, wgpu::Buffer, [wgpu::TextureView; 2]);
pub(super) struct Graded {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    groups: BindingCache<GradeKey, wgpu::BindGroup>,
    luts: BindingCache<
        (u32, Option<ImageContentHash>),
        (wgpu::TextureView, crate::gpu::ResidentBytes),
    >,
    frame: u64,
}
impl Graded {
    pub fn new(device: &wgpu::Device, layouts: &pipeline::Layouts) -> Self {
        let cube = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D3,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_grade"),
            entries: &[
                buffer_layout(
                    0,
                    wgpu::BufferBindingType::Uniform,
                    wgpu::BufferSize::new(size_of::<Settings>() as u64),
                ),
                buffer_layout(
                    1,
                    wgpu::BufferBindingType::Uniform,
                    wgpu::BufferSize::new(48),
                ),
                cube(2),
                cube(3),
            ],
        });
        let pipeline = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_fused"),
            bind_group_layouts: &[
                Some(&layouts.textures),
                Some(&layout),
                Some(&layouts.textures),
                Some(&layouts.unfiltered_textures),
            ],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_fused"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::FUSED_COMPOSITE.into()),
        });
        Self {
            layout,
            pipeline,
            shader,
            pipelines: HashMap::new(),
            groups: Default::default(),
            luts: Default::default(),
            frame: 0,
        }
    }
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.groups.prune(self.frame);
        self.luts.prune(self.frame);
    }
    fn lut(
        &mut self,
        context: &mut RenderPassContext<'_>,
        grade: &GradingSnapshot,
        i: usize,
    ) -> (wgpu::TextureView, f32) {
        let lut = [&grade.settings.lut, &grade.settings.secondary_lut][i].as_ref();
        let image = grade.images[i].as_ref().filter(|image| {
            lut.is_some_and(|l| l.accepts(image)) && image.try_resident_base_pixels().is_some()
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
        let view = self.luts.get_or_create(
            &(side, image.map(|im| im.content_hash())),
            self.frame,
            || {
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
                });
                if let Some(pixels) = image.and_then(|im| im.try_resident_base_pixels()) {
                    context.write_texture(
                        texture.as_image_copy(),
                        pixels,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(side * 4),
                            rows_per_image: Some(side),
                        },
                        size,
                    );
                }
                (
                    texture.create_view(&Default::default()),
                    context
                        .gpu_context()
                        .callbacks()
                        .track_residency(u64::from(side).pow(3) * 4),
                )
            },
        );
        context.retain_for_submission(view.1.clone());
        (view.0.clone(), domain)
    }
    pub fn draw(
        &mut self,
        context: &mut RenderPassContext<'_>,
        bindings: &mut PostProcessBindings,
        settings: &TargetSettings,
        plan: &CompositeFusionPlan,
        pass: GraphPass<'_>,
        bloom: Option<wgpu::BindGroup>,
    ) -> Result<(), WgpuRenderError> {
        let grade = plan
            .invocations
            .iter()
            .find_map(|i| match &i.parameters {
                CompositeParameters::ColorGrading(snapshot) => Some(snapshot),
                _ => None,
            })
            .ok_or(WgpuRenderError::InvalidTarget("missing grading snapshot"))?;
        let (a, primary) = self.lut(context, grade, 0);
        let (b, secondary) = self.lut(context, grade, 1);
        let s = &grade.settings;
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
        let finite = |v: f32, default| if v.is_finite() { v } else { default };
        let values = [
            finite(s.exposure, 0.).clamp(-16., 16.).exp2(),
            finite(s.contrast, 1.).clamp(0., 4.),
            finite(s.saturation, 1.).clamp(0., 4.),
            s.lut_blend_weight(),
            finite(s.temperature, 0.).clamp(-1., 1.),
            finite(s.tint, 0.).clamp(-1., 1.),
            primary,
            if s.lut_identity_mix && s.secondary_lut.is_none() {
                -1.
            } else {
                secondary
            },
            f32::from_bits(u32::from(bloom.is_some())),
            f32::from_bits(u32::from(exposure.is_some())),
            0.,
            0.,
        ];
        let buffer = context.upload_buffer(
            "nara_grade",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&values),
        )?;
        let device = context.device;
        let key = (settings.buffer.clone(), buffer, [a, b]);
        let group = self.groups.get_or_create(&key, self.frame, || {
            crate::gpu::bind_group_with_kind(
                device,
                crate::gpu::BindGroupKind::PostProcess,
                "nara_grade",
                &self.layout,
                &[
                    binding(0, key.0.as_entire_binding()),
                    binding(1, key.1.as_entire_binding()),
                    texture_binding(2, &key.2[0]),
                    texture_binding(3, &key.2[1]),
                ],
            )
        });
        let target = pass.write(0)?.target;
        let pipeline = self.pipelines.entry(target.format).or_insert_with(|| {
            let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_fullscreen"),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::POST_PROCESS.into()),
            });
            create_fullscreen_pipeline(
                device,
                "nara_fused",
                Some(&self.pipeline),
                (&vertex, "vs_main"),
                (&self.shader, "fs_fused"),
                target.format.into(),
                context.pipeline_cache(),
            )
        });
        let color = pass.read(0)?.target.view;
        let scene = bindings.texture(context, color);
        let exposure = bindings.unfiltered_texture(context, exposure.as_ref().unwrap_or(color));
        context.retain_for_submission(plan.invocations.clone());
        let mut draw = crate::gpu::begin_color_pass(
            context,
            target.view,
            "nara_fused",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        draw.set_pipeline(pipeline);
        for (i, bg) in [&scene, group, bloom.as_ref().unwrap_or(&scene), &exposure]
            .into_iter()
            .enumerate()
        {
            draw.set_bind_group(i as u32, bg, &[]);
        }
        draw.draw(0..3, 0..1);
        drop(draw);
        context.record_draw_calls(1);
        Ok(())
    }
}
