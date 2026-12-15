//! Records three fullscreen draws in one before-tonemapping graph node.

use std::str::FromStr;

use nara::{
    core::Vec3,
    ecs::{Resource, World},
    render_core::{Extent2d, RenderFramePacket, RenderTarget, graph::PassId},
    render_wgpu::{
        GpuEpoch, GraphPass, PooledTextureDescriptor, PostProcessPass, RenderPassContext,
        ViewFrameContext3d, WgpuRenderError, wgpu,
    },
    render3d::Render3dShared,
};

use crate::scene::TimePreset;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum PainterlyStyle {
    Pbr = 0,
    #[default]
    GhibliToon = 1,
    ImpastoOil = 2,
    Watercolor = 3,
    NightCafe = 4,
}

impl PainterlyStyle {
    pub const ALL: [Self; 5] = [
        Self::Pbr,
        Self::GhibliToon,
        Self::ImpastoOil,
        Self::Watercolor,
        Self::NightCafe,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pbr => "PBR",
            Self::GhibliToon => "Ghibli Toon",
            Self::ImpastoOil => "Impasto Oil",
            Self::Watercolor => "Watercolor",
            Self::NightCafe => "Night Cafe",
        }
    }

    pub const fn default_preset(self) -> TimePreset {
        match self {
            Self::NightCafe => TimePreset::Night,
            _ => TimePreset::Afternoon,
        }
    }
}

impl FromStr for PainterlyStyle {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pbr" => Ok(Self::Pbr),
            "ghibli" => Ok(Self::GhibliToon),
            "oil" => Ok(Self::ImpastoOil),
            "watercolor" => Ok(Self::Watercolor),
            "night_cafe" => Ok(Self::NightCafe),
            _ => Err(format!(
                "unknown style {value:?}, expected pbr|ghibli|oil|watercolor|night_cafe"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct PainterlySettings {
    pub style: PainterlyStyle,
    pub split_screen: bool,
}

const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

pub struct PainterlyPostProcess {
    target: RenderTarget,
    lanterns: [Vec3; 3],
    settings: PainterlySettings,
    cached: Option<Pipelines>,
}

impl PainterlyPostProcess {
    pub const ID: PassId = PassId("painterly.post_process");

    pub fn new(target: RenderTarget, lanterns: [Vec3; 3]) -> Self {
        Self {
            target,
            lanterns,
            settings: PainterlySettings::default(),
            cached: None,
        }
    }
}

impl PostProcessPass for PainterlyPostProcess {
    fn required_view_transients(&self) -> &[&'static str] {
        &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
    }

    fn plan(
        &self,
        _world: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        _device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        let scratch = PooledTextureDescriptor {
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
            ..PooledTextureDescriptor::target(extent, HDR_FORMAT)
        };
        Ok((frame.logical_target() == self.target).then(|| vec![scratch; 2]))
    }

    fn prepare(&mut self, world: &World, _frame: &RenderFramePacket) {
        self.settings = world.resource::<PainterlySettings>().to_owned();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let color = pass.read(0)?.target.view;
        let depth = pass.read(1)?.target.view;
        let normal = pass.read(2)?.target.view;
        let tensor = pass.write(1)?.target.view;
        let smoothed = pass.write(2)?.target.view;
        let output = pass.write(0)?.target;
        let metadata = context
            .frame
            .views()
            .iter()
            .rev()
            .find_map(|view| context.view_frame_context_3d(view.id))
            .ok_or(WgpuRenderError::InvalidTarget(
                "Painterly World requires 3D view metadata",
            ))?;
        if metadata.attachment_extent != output.extent {
            return Err(WgpuRenderError::InvalidTarget(
                "Painterly World view and raster extents differ",
            ));
        }
        let settings = Uniform::new(metadata, self.settings, self.lanterns);
        let settings = context.upload_buffer(
            "painterly.settings",
            wgpu::BufferUsages::UNIFORM,
            &settings.to_bytes(),
        )?;
        let device = context.device;
        if self
            .cached
            .as_ref()
            .is_some_and(|cached| cached.epoch != context.epoch)
        {
            self.cached = None;
        }
        let pipelines = self
            .cached
            .get_or_insert_with(|| Pipelines::new(device, context.epoch));
        if self.settings.style != PainterlyStyle::Pbr {
            pipelines.structure.draw(
                context,
                tensor,
                &[
                    texture(0, color),
                    texture(1, depth),
                    texture(2, normal),
                    uniform(&settings),
                ],
            );
            pipelines
                .smooth
                .draw(context, smoothed, &[texture(3, tensor)]);
            context.record_draw_calls(2);
        }
        pipelines.stylize.draw(
            context,
            output.view,
            &[
                texture(0, color),
                texture(1, depth),
                texture(2, normal),
                uniform(&settings),
                texture(5, smoothed),
            ],
        );
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.cached = None;
    }
}

/// A fixed-size plain-data block matching WGSL's 16-byte matrix columns and vectors.
#[repr(C)]
#[derive(Clone, Copy)]
struct Uniform {
    inverse_projection: [[f32; 4]; 4],
    eye_time: [f32; 4],
    sun_direction: [f32; 4],
    lanterns: [[f32; 4]; 3],
    options: [u32; 4],
}

impl Uniform {
    fn new(view: &ViewFrameContext3d, settings: PainterlySettings, lanterns: [Vec3; 3]) -> Self {
        let extent = view.attachment_extent;
        let lanterns = lanterns.map(|position| {
            let clip = view.view_proj * position.extend(1.0);
            if clip.w <= 0.0 {
                return [0.0; 4];
            }
            let ndc = clip.truncate() / clip.w;
            [
                (ndc.x * 0.5 + 0.5) * extent.width as f32,
                (0.5 - ndc.y * 0.5) * extent.height as f32,
                1.0,
                0.0,
            ]
        });
        let shimmer_time = view
            .temporal
            .time_seconds
            .rem_euclid(std::f64::consts::TAU / 1.7);
        Self {
            inverse_projection: view.inv_view_proj.to_cols_array_2d(),
            eye_time: view.camera_position.extend(shimmer_time as f32).to_array(),
            sun_direction: view.sun_direction.extend(0.0).to_array(),
            lanterns,
            options: [
                settings.style as u32,
                u32::from(settings.split_screen),
                extent.width,
                extent.height,
            ],
        }
    }

    fn to_bytes(self) -> [u8; size_of::<Self>()] {
        let mut bytes = [0; size_of::<Self>()];
        let words = self
            .inverse_projection
            .into_iter()
            .flatten()
            .chain(self.eye_time)
            .chain(self.sun_direction)
            .chain(self.lanterns.into_iter().flatten())
            .map(f32::to_bits)
            .chain(self.options);
        for (bytes, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
}

fn texture(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn uniform(buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding: 4,
        resource: buffer.as_entire_binding(),
    }
}

struct Pipelines {
    epoch: GpuEpoch,
    structure: Stage,
    smooth: Stage,
    stylize: Stage,
}

impl Pipelines {
    fn new(device: &wgpu::Device, epoch: GpuEpoch) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("painterly.shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("painterly_passes.wgsl").into()),
        });
        Self {
            epoch,
            structure: Stage::new(
                device,
                &shader,
                "painterly.structure_tensor",
                "structure_tensor",
                &[0, 1, 2, 4],
            ),
            smooth: Stage::new(
                device,
                &shader,
                "painterly.tensor_smooth",
                "tensor_smooth",
                &[3],
            ),
            stylize: Stage::new(
                device,
                &shader,
                "painterly.stylize",
                "stylize",
                &[0, 1, 2, 4, 5],
            ),
        }
    }
}

struct Stage {
    label: &'static str,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

impl Stage {
    fn new(
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        label: &'static str,
        entry: &str,
        bindings: &[u32],
    ) -> Self {
        let entries: Vec<_> = bindings
            .iter()
            .map(|&binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: if binding == 4 {
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(size_of::<Uniform>() as u64),
                    }
                } else {
                    wgpu::BindingType::Texture {
                        sample_type: if binding == 1 {
                            wgpu::TextureSampleType::Depth
                        } else {
                            wgpu::TextureSampleType::Float { filterable: false }
                        },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    }
                },
                count: None,
            })
            .collect();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("fullscreen"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: HDR_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            label,
            layout,
            pipeline,
        }
    }

    fn draw(
        &self,
        context: &mut RenderPassContext<'_>,
        output: &wgpu::TextureView,
        entries: &[wgpu::BindGroupEntry<'_>],
    ) {
        let bind_group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(self.label),
                layout: &self.layout,
                entries,
            });
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(self.label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: output,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}
