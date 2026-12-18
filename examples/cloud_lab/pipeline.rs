//! One full-target studio view. Keep volume resources across resizes and rebuild
//! only the two screen-sized history targets and their bindings.
use crate::{
    forms::{CAPACITY, Lobe},
    lighting::direction,
    scene::Studio,
};
use nara::{
    prelude::*,
    render_core::{ExtractedView, RenderFramePacket, graph::PassId},
    render_wgpu::{
        self, GpuContext, GraphResourceKey, RenderPassContext, RenderViewPass, ViewGraph,
        ViewPassResources, ViewStepId, WgpuRenderError, wgpu,
    },
};
use wgpu::{BindingResource as ResourceBinding, BindingType, TextureFormat, TextureView};
const SHADER: &str = include_str!("clouds.wgsl");
const STEP: ViewStepId = ViewStepId::new("nara.cloud_lab.studio");
const VOLUMES: [(&str, [u32; 3]); 5] = [
    ("nara.cloud_lab.noise", [64, 64, 64]),
    ("nara.cloud_lab.distance", [112, 80, 112]),
    ("nara.cloud_lab.density", [160, 112, 160]),
    ("nara.cloud_lab.visibility", [96, 72, 96]),
    ("nara.cloud_lab.bounce", [32, 24, 32]),
];

#[derive(Default)]
pub struct CloudLabPipeline {
    studio: Studio,
    gpu: Option<Resources>,
}
impl RenderViewPass for CloudLabPipeline {
    fn needs_hdr(&self) -> bool {
        true
    }
    fn requires_linear_scene(&self) -> bool {
        true
    }
    fn begin_frame(&mut self, world: &World, _: &[&RenderFramePacket]) {
        self.studio = *world.resource::<Studio>();
    }
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        let scene = graph.next_version(graph.scene_color());
        graph.add_pass(PassId("nara.cloud_lab.studio"), STEP, &[], &[scene]);
        graph.set_scene_color(scene);
        Ok(())
    }
    fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        _: &ExtractedView,
        _: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
        let gpu = self
            .gpu
            .get_or_insert_with(|| Resources::new(ctx, target.format));
        ctx.encoder.push_debug_group("nara.cloud_lab.studio");
        gpu.draw(ctx, target.view, target.extent, self.studio);
        ctx.encoder.pop_debug_group();
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.gpu = None;
    }
    fn abort_frame(&mut self) {
        self.gpu = None;
    }
}

fn texture(
    ctx: &mut RenderPassContext<'_>,
    name: &str,
    [width, height, depth]: [u32; 3],
) -> TextureView {
    let volume = depth > 1;
    let tex = ctx.create_texture(&wgpu::TextureDescriptor {
        label: Some(name),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: depth,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: if volume {
            wgpu::TextureDimension::D3
        } else {
            wgpu::TextureDimension::D2
        },
        format: if volume {
            TextureFormat::Rgba8Unorm
        } else {
            TextureFormat::Rgba16Float
        },
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        view_formats: &[],
    });
    tex.create_view(&wgpu::TextureViewDescriptor {
        label: Some(name),
        ..Default::default()
    })
}

// Each kernel sees only its own subset of the shared WGSL binding numbers.
struct Layout {
    name: &'static str,
    slots: &'static [u32],
    group: wgpu::BindGroupLayout,
    pipeline: wgpu::PipelineLayout,
}
impl Layout {
    fn new(
        device: &wgpu::Device,
        name: &'static str,
        slots: &'static [u32],
        visibility: wgpu::ShaderStages,
    ) -> Self {
        use wgpu::TextureViewDimension::{D2, D3};
        let entries: Vec<_> = slots
            .iter()
            .map(|&binding| {
                let ty = match binding {
                    0 | 3 => BindingType::Buffer {
                        ty: if binding == 0 {
                            wgpu::BufferBindingType::Uniform
                        } else {
                            wgpu::BufferBindingType::Storage { read_only: true }
                        },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    1 | 2 => BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    9 | 11 => BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: if binding == 9 {
                            TextureFormat::Rgba8Unorm
                        } else {
                            TextureFormat::Rgba16Float
                        },
                        view_dimension: if binding == 9 { D3 } else { D2 },
                    },
                    _ => BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: if binding == 10 { D2 } else { D3 },
                        multisampled: false,
                    },
                };
                wgpu::BindGroupLayoutEntry {
                    binding,
                    visibility,
                    ty,
                    count: None,
                }
            })
            .collect();
        let group = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(name),
            entries: &entries,
        });
        let pipeline = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(name),
            bind_group_layouts: &[Some(&group)],
            immediate_size: 0,
        });
        Self {
            name,
            slots,
            group,
            pipeline,
        }
    }
    fn bind(
        &self,
        device: &wgpu::Device,
        inputs: &Inputs,
        read: &TextureView,
        write: &TextureView,
    ) -> wgpu::BindGroup {
        let entries: Vec<_> = self
            .slots
            .iter()
            .map(|&binding| {
                let resource = match binding {
                    0 => inputs.uniform.as_entire_binding(),
                    1 => ResourceBinding::Sampler(&inputs.linear),
                    2 => ResourceBinding::Sampler(&inputs.repeat),
                    3 => inputs.lobes.as_entire_binding(),
                    4..=8 => ResourceBinding::TextureView(&inputs.volumes[binding as usize - 4]),
                    10 => ResourceBinding::TextureView(read),
                    _ => ResourceBinding::TextureView(write),
                };
                wgpu::BindGroupEntry { binding, resource }
            })
            .collect();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(self.name),
            layout: &self.group,
            entries: &entries,
        })
    }
}
struct Kernel {
    layout: Layout,
    pipeline: wgpu::ComputePipeline,
}
impl Kernel {
    fn new(
        device: &wgpu::Device,
        module: &wgpu::ShaderModule,
        name: &'static str,
        entry: &str,
        slots: &'static [u32],
    ) -> Self {
        let layout = Layout::new(device, name, slots, wgpu::ShaderStages::COMPUTE);
        let pipeline = render_wgpu::create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(name),
                layout: Some(&layout.pipeline),
                module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            },
        );
        Self { layout, pipeline }
    }
    fn dispatch(
        &self,
        ctx: &mut RenderPassContext<'_>,
        group: &wgpu::BindGroup,
        [x, y, z]: [u32; 3],
    ) {
        ctx.record_scope(self.layout.name, |ctx| {
            let mut pass = ctx
                .encoder
                .begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(self.layout.name),
                    timestamp_writes: None,
                });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(x, y, z);
        });
    }
}
struct Inputs {
    uniform: wgpu::Buffer,
    lobes: wgpu::Buffer,
    volumes: [TextureView; 5],
    linear: wgpu::Sampler,
    repeat: wgpu::Sampler,
}
struct History {
    extent: Extent2d,
    groups: [(wgpu::BindGroup, wgpu::BindGroup); 2],
    sequence: u32,
}
struct Resources {
    inputs: Inputs,
    bakes: [(Kernel, wgpu::BindGroup); 5],
    trace: Kernel,
    resolve: Layout,
    present: wgpu::RenderPipeline,
    history: Option<History>,
    previous: Option<Studio>,
    count: usize,
}
type Uniform = [[f32; 4]; 13];
impl Resources {
    fn new(ctx: &mut RenderPassContext<'_>, format: TextureFormat) -> Self {
        use wgpu::BufferUsages as Usage;
        let uniform = ctx.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara.cloud_lab.frame"),
            size: size_of::<Uniform>() as u64,
            usage: Usage::UNIFORM | Usage::COPY_DST,
            mapped_at_creation: false,
        });
        let lobes = ctx.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara.cloud_lab.lobes"),
            size: (CAPACITY * size_of::<Lobe>()) as u64,
            usage: Usage::STORAGE | Usage::COPY_DST,
            mapped_at_creation: false,
        });
        let volumes = VOLUMES.map(|(name, size)| texture(ctx, name, size));
        let device = ctx.device;
        let sampler = |name, mode| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(name),
                address_mode_u: mode,
                address_mode_v: mode,
                address_mode_w: mode,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            })
        };
        let inputs = Inputs {
            uniform,
            lobes,
            volumes,
            linear: sampler("nara.cloud_lab.clamp", wgpu::AddressMode::ClampToEdge),
            repeat: sampler("nara.cloud_lab.repeat", wgpu::AddressMode::Repeat),
        };
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara.cloud_lab.shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let bake = |i: usize, entry, slots| {
            let kernel = Kernel::new(device, &module, VOLUMES[i].0, entry, slots);
            let output = &inputs.volumes[i];
            let group = kernel.layout.bind(device, &inputs, output, output);
            (kernel, group)
        };
        let bakes = [
            bake(0, "noise_main", &[9]),
            bake(1, "form_main", &[0, 3, 9]),
            bake(2, "erode_main", &[0, 1, 2, 4, 5, 9]),
            bake(3, "light_main", &[0, 1, 6, 9]),
            bake(4, "bounce_main", &[0, 1, 7, 9]),
        ];
        let trace = Kernel::new(
            device,
            &module,
            "nara.cloud_lab.trace",
            "trace_main",
            &[0, 1, 2, 4, 5, 6, 7, 8, 10, 11],
        );
        let resolve = Layout::new(
            device,
            "nara.cloud_lab.resolve",
            &[10],
            wgpu::ShaderStages::FRAGMENT,
        );
        let present = GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
                label: Some(resolve.name),
                layout: Some(&resolve.pipeline),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("triangle"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("present"),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            },
        );
        Self {
            inputs,
            bakes,
            trace,
            resolve,
            present,
            history: None,
            previous: None,
            count: 0,
        }
    }
    fn draw(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        target: &TextureView,
        extent: Extent2d,
        s: Studio,
    ) {
        if self.history.as_ref().is_none_or(|h| h.extent != extent) {
            let views = ["nara.cloud_lab.history.a", "nara.cloud_lab.history.b"]
                .map(|name| texture(ctx, name, [extent.width, extent.height, 1]));
            let groups = [0, 1].map(|i| {
                (
                    self.trace
                        .layout
                        .bind(ctx.device, &self.inputs, &views[1 - i], &views[i]),
                    self.resolve
                        .bind(ctx.device, &self.inputs, &views[i], &views[i]),
                )
            });
            self.history = Some(History {
                extent,
                groups,
                sequence: 0,
            });
        }
        let history = self.history.as_mut().expect("history initialized");
        let first = self.previous.is_none();
        let old = self.previous.replace(s).unwrap_or(s);
        let sculpt = first || old.family != s.family || old.seed != s.seed;
        let erode = sculpt || old.seconds != s.seconds;
        let light = erode || old.sun != s.sun || old.rig != s.rig;
        if sculpt {
            let lobes = s.family.scaffold(s.seed);
            self.count = lobes.len();
            ctx.write_buffer(&self.inputs.lobes, 0, bytemuck::cast_slice(&lobes));
        }
        if sculpt
            || s.sun != old.sun
            || s.rig != old.rig
            || s.angles != old.angles
            || s.focus != old.focus
            || s.distance != old.distance
            || s.stage != old.stage
            || s.compare != old.compare
            || s.slice != old.slice
            || s.paused != old.paused
        {
            history.sequence = 0;
        }
        let seq = history.sequence;
        let light_rig = s.rig.light();
        let f = direction(s.angles);
        let right = f.cross(Vec3::Y).normalize();
        let aspect = extent.width as f32 / extent.height as f32;
        let uniforms: Uniform = [
            s.eye().extend(s.seconds).to_array(),
            f.extend(0.401 * (1.5 / aspect).max(1.)).to_array(),
            right.extend(s.family.profile()[3]).to_array(),
            right.cross(f).extend(self.count as f32).to_array(),
            direction(s.sun).extend(s.family as u32 as f32).to_array(),
            [
                s.diagnostic() as f32,
                f32::from(s.compare),
                f32::from(s.slice),
                s.rig as u32 as f32,
            ],
            [
                (seq % 4096) as f32,
                1. / (1. + seq.min(if s.paused { 31 } else { 5 }) as f32),
                (s.seed % 997) as f32 * 0.037,
                (s.seed % 349) as f32 * 0.057,
            ],
            light_rig.zenith,
            light_rig.horizon,
            light_rig.key,
            light_rig.sky,
            light_rig.bounce,
            light_rig.shadow,
        ];
        ctx.write_buffer(&self.inputs.uniform, 0, bytemuck::bytes_of(&uniforms));
        for (i, dirty) in [first, sculpt, erode, light, light].into_iter().enumerate() {
            if dirty {
                let (kernel, group) = &self.bakes[i];
                kernel.dispatch(ctx, group, VOLUMES[i].1.map(|n| n / 4));
            }
        }
        let (trace, present) = &history.groups[seq as usize % 2];
        self.trace.dispatch(
            ctx,
            trace,
            [extent.width.div_ceil(8), extent.height.div_ceil(8), 1],
        );
        let mut pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(self.resolve.name),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.present);
        pass.set_bind_group(0, present, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        ctx.record_draw_calls(1);
        history.sequence = seq.wrapping_add(1);
    }
}

#[test]
fn webgpu_core_limits() {
    let mut kernels = 0;
    for suffix in SHADER.split("@workgroup_size(").skip(1) {
        let dims: Vec<u32> = suffix
            .split(')')
            .next()
            .unwrap()
            .split(',')
            .map(|d| d.trim().parse().unwrap())
            .collect();
        assert!(dims == [4, 4, 4] || dims == [8, 8, 1]);
        assert!(dims.iter().product::<u32>() <= 256 && dims[2] <= 64);
        kernels += 1;
    }
    assert_eq!(kernels, 6);
    let slots: Vec<u32> = SHADER
        .split("@binding(")
        .skip(1)
        .map(|s| s.split(')').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(slots, (0..12).collect::<Vec<_>>());
    assert_eq!(SHADER.matches("@group(0)").count(), slots.len());
    assert!(SHADER.matches("texture_storage_").count() <= 4);
}
