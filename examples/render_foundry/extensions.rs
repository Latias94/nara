//! L1 (WESL Material3d), L2 (shared depth/normal PostProcessPass), and L3 (RenderFeature3d)
//! production rendering extensions for the Neon Foundry showcase.

use std::{collections::HashMap, error::Error, f32::consts::TAU};

use nara::{
    core::Mat4,
    prelude::*,
    render_core::{Extent2d, RenderFramePacket, RenderTarget, graph::PassId, shader::WeslSource},
    render_wgpu::{
        GraphPass, PooledTextureDescriptor, PostProcessPass, RenderPassContext, WgpuRenderError,
        begin_color_pass, wgpu,
    },
    render3d::{Render3dShared, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView},
};

/// Shared ECS state extracted by L1 material updates, L2 post-process, and L3 render features.
#[derive(Debug, Clone, Resource)]
pub struct FoundryConfig {
    pub time_seconds: f32,
    pub custom_pipeline: bool,
    pub edge_scan_enabled: bool,
    pub forcefield_enabled: bool,
    pub scanner_enabled: bool,
    pub lights_animated: bool,
    pub bloom_enabled: bool,
    pub gtao_enabled: bool,
    pub msaa_x4: bool,
}

impl FoundryConfig {
    pub fn new(custom_pipeline: bool) -> Self {
        Self {
            time_seconds: 1.25,
            custom_pipeline,
            edge_scan_enabled: true,
            forcefield_enabled: true,
            scanner_enabled: true,
            lights_animated: true,
            bloom_enabled: true,
            gtao_enabled: true,
            msaa_x4: true,
        }
    }
}

/// Typed uniform ABI for the L1 WESL custom 3D reactor material.
#[derive(Clone, Copy, Debug, PartialEq, MaterialParameters)]
#[material(crate = "nara::render3d::material")]
pub struct ReactorMaterialParams {
    #[material(id = "foundry.reactor.time")]
    pub time: f32,
    #[material(id = "foundry.reactor.pulse_color")]
    pub pulse_color: Vec3,
    #[material(id = "foundry.reactor.scan_density")]
    pub scan_density: f32,
}

const REACTOR_PALETTE_WESL: &str = r#"
fn plasma_ramp(t: f32, accent: vec3f) -> vec3f {
    let warm = vec3f(1.8, 0.72, 0.14);
    let cool = accent * 1.65;
    return mix(cool, warm, clamp(t, 0.0, 1.0));
}
"#;

const REACTOR_MATERIAL_WESL: &str = r#"
import nara::core::math::unit;
import nara::pbr::brdf::fresnel;
import super::palette::plasma_ramp;

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let n = unit(input.world_normal, vec3f(0.0, 1.0, 0.0));
    let phase = input.world_position.y * material_parameters.scan_density
        - material_parameters.time * 2.4;
    let wave = 0.5 + 0.5 * sin(phase);
    let band = pow(wave, 5.0);
    let meridian = pow(0.5 + 0.5 * sin(input.uv0.x * 25.13274 + material_parameters.time * 1.4), 6.0);
    let grazing = fresnel(vec3f(0.06), abs(n.y)).x;
    let emission = plasma_ramp(band * 0.75 + meridian * 0.4, material_parameters.pulse_color);
    let core_glow = emission * (0.45 + 1.9 * band + 0.9 * meridian + 1.1 * grazing);
    return input.shaded_color * 0.72 + core_glow;
}
"#;

/// Builds the L1 multi-module WESL custom 3D material with typed uniform parameters.
pub fn build_reactor_material(
    params: &ReactorMaterialParams,
) -> Result<Material3d, Box<dyn Error>> {
    let source = WeslSource::new("materials/reactor_core.3d.wesl", REACTOR_MATERIAL_WESL);
    let material = Material3d::from_wesl_parameters(source, params, |path, _limit| {
        if path == "materials/palette.wesl" {
            Ok(REACTOR_PALETTE_WESL.to_owned())
        } else {
            Err(format!("unexpected WESL import: {path}"))
        }
    })?;
    Ok(material)
}

// ============================================================================
// L3 RenderFeature3d #1 (AfterOpaque): Depth-writing HDR containment rings
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
struct FeatureVertex {
    position: [f32; 3],
    color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FeatureUniform {
    view_proj: [[f32; 4]; 4],
    model: [[f32; 4]; 4],
    tint: [f32; 4],
}

const FEATURE_WGSL: &str = r#"
struct Uniforms {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    tint: vec4<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;

struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) color: vec4<f32>,
};

struct VertexOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(input: VertexIn) -> VertexOut {
    var out: VertexOut;
    let world = uniforms.model * vec4<f32>(input.position, 1.0);
    out.clip = uniforms.view_proj * world;
    out.color = input.color * uniforms.tint;
    return out;
}

@fragment
fn fs_main(input: VertexOut) -> @location(0) vec4<f32> {
    return vec4<f32>(input.color.rgb * input.color.a, input.color.a);
}
"#;

fn raw_bytes<T: Copy>(slice: &[T]) -> &[u8] {
    // SAFETY: All local GPU vertex/uniform structs are `#[repr(C)]` plain float arrays with no padding.
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

fn build_ring_strip_mesh(
    radius: f32,
    half_width: f32,
    segments: u32,
    color: [f32; 4],
) -> Vec<FeatureVertex> {
    let mut vertices = Vec::with_capacity((segments as usize) * 12);
    let inner = radius - half_width;
    let outer = radius + half_width;
    for i in 0..segments {
        let a0 = (i as f32 / segments as f32) * TAU;
        let a1 = ((i + 1) as f32 / segments as f32) * TAU;
        let (s0, c0) = a0.sin_cos();
        let (s1, c1) = a1.sin_cos();
        let p00 = [c0 * inner, 0.0, s0 * inner];
        let p01 = [c0 * outer, 0.0, s0 * outer];
        let p10 = [c1 * inner, 0.0, s1 * inner];
        let p11 = [c1 * outer, 0.0, s1 * outer];
        let v = |position| FeatureVertex { position, color };
        // Double-sided triangles so tilted rings stay visible from both camera sides.
        vertices.extend_from_slice(&[
            v(p00),
            v(p01),
            v(p11),
            v(p00),
            v(p11),
            v(p10),
            v(p00),
            v(p11),
            v(p01),
            v(p00),
            v(p10),
            v(p11),
        ]);
    }
    vertices
}

fn create_feature_pipeline(
    device: &wgpu::Device,
    label: &str,
    color_format: wgpu::TextureFormat,
    depth_format: wgpu::TextureFormat,
    sample_count: u32,
    depth_write_enabled: bool,
    additive: bool,
) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(FEATURE_WGSL.into()),
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let blend = if additive {
        Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        })
    } else {
        None
    };
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<FeatureVertex>() as u64,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &[
                    wgpu::VertexAttribute {
                        offset: 0,
                        shader_location: 0,
                        format: wgpu::VertexFormat::Float32x3,
                    },
                    wgpu::VertexAttribute {
                        offset: 12,
                        shader_location: 1,
                        format: wgpu::VertexFormat::Float32x4,
                    },
                ],
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: color_format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: depth_format,
            depth_write_enabled: Some(depth_write_enabled),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: sample_count,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    });
    (pipeline, layout)
}

/// L3 `AfterOpaque` feature: draws intersecting glowing containment rings around the reactor
/// core, writing Reverse-Z depth so later transparents, decals, and VFX occlude cleanly.
#[derive(Default)]
pub struct ForcefieldRingFeature {
    time: f32,
    enabled: bool,
    vertex_buffer: Option<wgpu::Buffer>,
    vertex_count: u32,
    pipelines: HashMap<
        (wgpu::TextureFormat, wgpu::TextureFormat, u32),
        (wgpu::RenderPipeline, wgpu::BindGroupLayout),
    >,
    prepared_bind_groups: Vec<wgpu::BindGroup>,
}

impl RenderFeature3d for ForcefieldRingFeature {
    fn extract(&mut self, world: &World, _frame: &RenderFramePacket) {
        if let Some(config) = world.get_resource::<FoundryConfig>() {
            self.time = config.time_seconds;
            self.enabled = config.forcefield_enabled;
        } else {
            self.enabled = true;
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepared_bind_groups.clear();
        if !self.enabled {
            return Ok(());
        }
        if self.vertex_buffer.is_none() {
            let vertices = build_ring_strip_mesh(1.55, 0.055, 64, [1.0, 1.0, 1.0, 1.0]);
            self.vertex_count = vertices.len() as u32;
            let bytes = raw_bytes(&vertices);
            let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("foundry.forcefield_ring.vb"),
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            gpu.queue().write_buffer(&buffer, 0, bytes);
            self.vertex_buffer = Some(buffer);
        }
        let key = (view.color_format, view.depth_format, view.sample_count);
        let (_, layout) = self.pipelines.entry(key).or_insert_with(|| {
            create_feature_pipeline(
                gpu.device(),
                "foundry.forcefield_ring",
                view.color_format,
                view.depth_format,
                view.sample_count,
                true,
                false,
            )
        });
        let ring_specs = [
            (
                Quat::from_rotation_y(self.time * 0.65) * Quat::from_rotation_x(0.42),
                Vec3::splat(1.0),
                [0.22, 2.35, 3.20, 1.0],
            ),
            (
                Quat::from_rotation_y(-self.time * 0.50) * Quat::from_rotation_z(0.58),
                Vec3::splat(1.16),
                [3.10, 1.25, 0.24, 1.0],
            ),
        ];
        for (rotation, scale, tint) in ring_specs {
            let model =
                Mat4::from_scale_rotation_translation(scale, rotation, Vec3::new(0.0, 2.15, 0.0));
            let uniform = FeatureUniform {
                view_proj: view.view_proj.to_cols_array_2d(),
                model: model.to_cols_array_2d(),
                tint,
            };
            let buffer = gpu.upload_buffer(
                "foundry.forcefield_ring.ub",
                wgpu::BufferUsages::UNIFORM,
                raw_bytes(std::slice::from_ref(&uniform)),
            )?;
            let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("foundry.forcefield_ring.bg"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            });
            self.prepared_bind_groups.push(group);
        }
        Ok(())
    }

    fn record(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if !self.enabled || self.prepared_bind_groups.is_empty() {
            return Ok(());
        }
        let Some(vb) = &self.vertex_buffer else {
            return Ok(());
        };
        let key = (view.color_format, view.depth_format, view.sample_count);
        let Some((pipeline, _)) = self.pipelines.get(&key) else {
            return Ok(());
        };
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, vb.slice(..));
        for group in &self.prepared_bind_groups {
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..self.vertex_count, 0..1);
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.vertex_buffer = None;
        self.pipelines.clear();
        self.prepared_bind_groups.clear();
    }
}

// ============================================================================
// L3 RenderFeature3d #2 (AfterTransparent): Additive volumetric tactical floor scan ring
// ============================================================================

#[derive(Default)]
pub struct ScannerBeamFeature {
    time: f32,
    enabled: bool,
    vertex_buffer: Option<wgpu::Buffer>,
    vertex_count: u32,
    pipelines: HashMap<
        (wgpu::TextureFormat, wgpu::TextureFormat, u32),
        (wgpu::RenderPipeline, wgpu::BindGroupLayout),
    >,
    prepared_bind_group: Option<wgpu::BindGroup>,
}

impl RenderFeature3d for ScannerBeamFeature {
    fn extract(&mut self, world: &World, _frame: &RenderFramePacket) {
        if let Some(config) = world.get_resource::<FoundryConfig>() {
            self.time = config.time_seconds;
            self.enabled = config.scanner_enabled;
        } else {
            self.enabled = true;
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepared_bind_group = None;
        if !self.enabled {
            return Ok(());
        }
        if self.vertex_buffer.is_none() {
            let vertices = build_ring_strip_mesh(1.0, 0.08, 72, [1.0, 1.0, 1.0, 1.0]);
            self.vertex_count = vertices.len() as u32;
            let bytes = raw_bytes(&vertices);
            let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("foundry.scanner_beam.vb"),
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            gpu.queue().write_buffer(&buffer, 0, bytes);
            self.vertex_buffer = Some(buffer);
        }
        let key = (view.color_format, view.depth_format, view.sample_count);
        let (_, layout) = self.pipelines.entry(key).or_insert_with(|| {
            create_feature_pipeline(
                gpu.device(),
                "foundry.scanner_beam",
                view.color_format,
                view.depth_format,
                view.sample_count,
                false,
                true,
            )
        });
        let cycle = (self.time * 0.35).fract();
        let radius = 1.6 + cycle * 6.4;
        let alpha = (1.0 - cycle).powf(1.5) * 0.55;
        let model = Mat4::from_scale_rotation_translation(
            Vec3::new(radius, 1.0, radius),
            Quat::IDENTITY,
            Vec3::new(0.0, 0.04, 0.0),
        );
        let uniform = FeatureUniform {
            view_proj: view.view_proj.to_cols_array_2d(),
            model: model.to_cols_array_2d(),
            tint: [0.35, 1.85, 2.40, alpha],
        };
        let buffer = gpu.upload_buffer(
            "foundry.scanner_beam.ub",
            wgpu::BufferUsages::UNIFORM,
            raw_bytes(std::slice::from_ref(&uniform)),
        )?;
        self.prepared_bind_group =
            Some(gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("foundry.scanner_beam.bg"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            }));
        Ok(())
    }

    fn record(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (Some(vb), Some(group)) = (&self.vertex_buffer, &self.prepared_bind_group) else {
            return Ok(());
        };
        let key = (view.color_format, view.depth_format, view.sample_count);
        let Some((pipeline, _)) = self.pipelines.get(&key) else {
            return Ok(());
        };
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, vb.slice(..));
        pass.set_bind_group(0, group, &[]);
        pass.draw(0..self.vertex_count, 0..1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.vertex_buffer = None;
        self.pipelines.clear();
        self.prepared_bind_group = None;
    }
}

// ============================================================================
// L2 PostProcessPass (BeforeToneMapping): Depth + Normal Edge Detection & Scan
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
struct EdgeUniform {
    params: [f32; 4], // x = time, y = toon_ink (0.0 = cyber accent, 1.0 = dark ink), z = strength, w = unused
}

const TACTICAL_EDGE_WGSL: &str = r#"
struct EdgeUniform {
    params: vec4<f32>,
};

@group(0) @binding(0) var scene_color: texture_2d<f32>;
@group(0) @binding(1) var scene_depth: texture_depth_2d;
@group(0) @binding(2) var scene_normal: texture_2d<f32>;
@group(0) @binding(3) var<uniform> edge: EdgeUniform;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
}

fn load_depth(p: vec2<i32>, limit: vec2<i32>) -> f32 {
    return textureLoad(scene_depth, clamp(p, vec2<i32>(0), limit), 0);
}

fn load_normal(p: vec2<i32>, limit: vec2<i32>) -> vec4<f32> {
    return textureLoad(scene_normal, clamp(p, vec2<i32>(0), limit), 0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(scene_color));
    let limit = dims - vec2<i32>(1);
    let p = clamp(vec2<i32>(pos.xy), vec2<i32>(0), limit);

    let color = textureLoad(scene_color, p, 0);
    let d_c = load_depth(p, limit);
    let n_c = load_normal(p, limit);

    let d_l = load_depth(p + vec2<i32>(-1, 0), limit);
    let d_r = load_depth(p + vec2<i32>(1, 0), limit);
    let d_u = load_depth(p + vec2<i32>(0, -1), limit);
    let d_d = load_depth(p + vec2<i32>(0, 1), limit);

    let n_l = load_normal(p + vec2<i32>(-1, 0), limit);
    let n_r = load_normal(p + vec2<i32>(1, 0), limit);
    let n_u = load_normal(p + vec2<i32>(0, -1), limit);
    let n_d = load_normal(p + vec2<i32>(0, 1), limit);

    // Reverse-Z relative depth jump detects silhouette edges without horizon noise.
    let depth_delta = max(max(abs(d_l - d_c), abs(d_r - d_c)), max(abs(d_u - d_c), abs(d_d - d_c)));
    let depth_edge = smoothstep(0.0025, 0.012, depth_delta / max(d_c, 0.0005));

    // View-space normal discontinuity detects crisp architectural creases.
    let n_dx = length(n_r.xyz - n_l.xyz);
    let n_dy = length(n_d.xyz - n_u.xyz);
    let normal_edge = smoothstep(0.42, 1.05, max(n_dx, n_dy)) * n_c.w;

    let edge_mask = clamp(max(depth_edge, normal_edge) * edge.params.z, 0.0, 1.0) * step(0.00001, d_c);
    var rgb = color.rgb;

    if edge.params.y > 0.5 {
        // L4 stylized toon ink outlines in linear HDR space.
        let ink = vec3<f32>(0.012, 0.016, 0.026) * color.a;
        rgb = mix(rgb, ink, edge_mask * 0.88);
    } else {
        // L1-L3 PBR subtle holographic tactical depth/normal edge accent.
        let scan_band = pow(0.5 + 0.5 * sin(d_c * 240.0 - edge.params.x * 3.5), 10.0);
        let accent = vec3<f32>(0.16, 0.95, 1.35) * color.a;
        rgb = rgb + accent * (edge_mask * (0.28 + 0.55 * scan_band));
    }
    return vec4<f32>(rgb, color.a);
}
"#;

/// L2 `BeforeToneMapping` post-process pass consuming Nara's shared `"3d.depth"` & `"3d.normal"`.
pub struct TacticalEdgePostProcess {
    only_target: RenderTarget,
    time: f32,
    toon_ink: bool,
    pipeline: Option<(
        wgpu::TextureFormat,
        wgpu::RenderPipeline,
        wgpu::BindGroupLayout,
    )>,
}

impl TacticalEdgePostProcess {
    pub const PASS_ID: PassId = PassId("foundry.tactical_edge");

    pub fn new(only_target: RenderTarget) -> Self {
        Self {
            only_target,
            time: 0.0,
            toon_ink: false,
            pipeline: None,
        }
    }
}

impl PostProcessPass for TacticalEdgePostProcess {
    fn required_view_transients(&self) -> &[&'static str] {
        &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
    }

    fn plan(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        _extent: Extent2d,
        _device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        let enabled = world
            .get_resource::<FoundryConfig>()
            .is_none_or(|config| config.edge_scan_enabled);
        Ok((enabled && frame.logical_target() == self.only_target).then(Vec::new))
    }

    fn prepare(&mut self, world: &World, _frame: &RenderFramePacket) {
        if let Some(config) = world.get_resource::<FoundryConfig>() {
            self.time = config.time_seconds;
            self.toon_ink = config.custom_pipeline;
        }
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let color = pass.read(0)?.target;
        let depth = pass.read(1)?.target;
        let normal = pass.read(2)?.target;
        let output = pass.write(0)?.target;
        if self
            .pipeline
            .as_ref()
            .is_none_or(|(format, _, _)| *format != output.format)
        {
            let shader = context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("foundry.tactical_edge"),
                    source: wgpu::ShaderSource::Wgsl(TACTICAL_EDGE_WGSL.into()),
                });
            let layout =
                context
                    .device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("foundry.tactical_edge.bgl"),
                        entries: &[
                            wgpu::BindGroupLayoutEntry {
                                binding: 0,
                                visibility: wgpu::ShaderStages::FRAGMENT,
                                ty: wgpu::BindingType::Texture {
                                    sample_type: wgpu::TextureSampleType::Float {
                                        filterable: false,
                                    },
                                    view_dimension: wgpu::TextureViewDimension::D2,
                                    multisampled: false,
                                },
                                count: None,
                            },
                            wgpu::BindGroupLayoutEntry {
                                binding: 1,
                                visibility: wgpu::ShaderStages::FRAGMENT,
                                ty: wgpu::BindingType::Texture {
                                    sample_type: wgpu::TextureSampleType::Depth,
                                    view_dimension: wgpu::TextureViewDimension::D2,
                                    multisampled: false,
                                },
                                count: None,
                            },
                            wgpu::BindGroupLayoutEntry {
                                binding: 2,
                                visibility: wgpu::ShaderStages::FRAGMENT,
                                ty: wgpu::BindingType::Texture {
                                    sample_type: wgpu::TextureSampleType::Float {
                                        filterable: false,
                                    },
                                    view_dimension: wgpu::TextureViewDimension::D2,
                                    multisampled: false,
                                },
                                count: None,
                            },
                            wgpu::BindGroupLayoutEntry {
                                binding: 3,
                                visibility: wgpu::ShaderStages::FRAGMENT,
                                ty: wgpu::BindingType::Buffer {
                                    ty: wgpu::BufferBindingType::Uniform,
                                    has_dynamic_offset: false,
                                    min_binding_size: None,
                                },
                                count: None,
                            },
                        ],
                    });
            let pipeline_layout =
                context
                    .device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("foundry.tactical_edge.pl"),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
            let pipeline = context
                .device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("foundry.tactical_edge.pipeline"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: output.format,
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
            self.pipeline = Some((output.format, pipeline, layout));
        }

        let uniform = EdgeUniform {
            params: [
                self.time,
                if self.toon_ink { 1.0 } else { 0.0 },
                if self.toon_ink { 1.0 } else { 0.85 },
                0.0,
            ],
        };
        let uniform_buffer = context.upload_buffer(
            "foundry.tactical_edge.ub",
            wgpu::BufferUsages::UNIFORM,
            raw_bytes(std::slice::from_ref(&uniform)),
        )?;
        let (_, pipeline, layout) = self.pipeline.as_ref().expect("pipeline initialized");
        let bind_group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("foundry.tactical_edge.bg"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(color.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(depth.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(normal.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: uniform_buffer.as_entire_binding(),
                    },
                ],
            });
        let mut rpass = begin_color_pass(
            context.encoder,
            output.view,
            "foundry.tactical_edge",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, &bind_group, &[]);
        rpass.draw(0..3, 0..1);
        drop(rpass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
    }
}
