//! L2 shared depth/normal post-process and L3 render features for the Neon Foundry showcase.

use std::{
    collections::HashMap,
    f32::consts::TAU,
    sync::{Arc, Mutex},
};

use nara::{
    prelude::*,
    render_core::{ExtractedView, RenderFramePacket, graph::PassId},
    render_wgpu::{
        GpuContext, GpuEpoch, GraphPass, PooledTextureDescriptor, PostProcessPass,
        RenderPassContext, WgpuRenderError, begin_color_pass, post_process::BindingCache, wgpu,
    },
};

use crate::exhibits::REACTOR_CENTER;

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

// ============================================================================
// L3 RenderFeature3d #1 (AfterOpaque): Depth-writing HDR containment rings
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct FeatureVertex {
    position: [f32; 3],
    color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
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

type FeaturePipelineKey = (wgpu::TextureFormat, wgpu::TextureFormat, u32);

// Both stages use the same WGSL. Share it within this pass, including across MSAA changes.
#[derive(Default, Clone)]
struct FeatureShader(Arc<Mutex<Option<(GpuEpoch, wgpu::ShaderModule)>>>);

impl FeatureShader {
    fn clear(&self, epoch: Option<GpuEpoch>) {
        let mut slot = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|(cached, _)| Some(*cached) == epoch)
        {
            *slot = None;
        }
    }

    fn get(&self, device: &wgpu::Device, epoch: GpuEpoch) -> wgpu::ShaderModule {
        let mut slot = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached, shader)) = slot.as_ref()
            && *cached == epoch
        {
            return shader.clone();
        }
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("foundry.ring_and_scanner"),
            source: wgpu::ShaderSource::Wgsl(FEATURE_WGSL.into()),
        });
        *slot = Some((epoch, shader.clone()));
        shader
    }
}

pub(crate) fn stock_features() -> (ForcefieldRingFeature, ScannerBeamFeature) {
    let shader = FeatureShader::default();
    (
        ForcefieldRingFeature {
            shader: shader.clone(),
            ..Default::default()
        },
        ScannerBeamFeature {
            shader,
            ..Default::default()
        },
    )
}

fn create_feature_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    label: &str,
    (color_format, depth_format, sample_count): FeaturePipelineKey,
    depth_write_enabled: bool,
    additive: bool,
) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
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
    let pipeline = GpuContext::create_render_pipeline(
        device,
        &wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: shader,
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
                module: shader,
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
        },
    );
    (pipeline, layout)
}

/// L3 `AfterOpaque` feature: draws intersecting glowing containment rings around the reactor
/// core, writing Reverse-Z depth so later transparents, decals, and VFX occlude cleanly.
#[derive(Default)]
pub struct ForcefieldRingFeature {
    time: f32,
    enabled: bool,
    frame: u64,
    epoch: Option<GpuEpoch>,
    vertex_buffer: Option<wgpu::Buffer>,
    vertex_count: u32,
    shader: FeatureShader,
    pipelines: HashMap<FeaturePipelineKey, (wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    bind_groups: BindingCache<(FeaturePipelineKey, wgpu::Buffer), wgpu::BindGroup>,
    prepared_bind_groups: Vec<wgpu::BindGroup>,
}

impl RenderFeature3d for ForcefieldRingFeature {
    fn descriptor(&self) -> nara::render3d::FeatureDescriptor {
        nara::render3d::FeatureDescriptor::new(nara::render3d::RenderFeature3dStage::AfterOpaque)
    }

    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.enabled
    }

    fn extract(&mut self, world: &World, _: &[&RenderFramePacket]) {
        self.frame = self.frame.saturating_add(1);
        self.bind_groups.prune(self.frame);
        self.prepared_bind_groups.clear();
        if let Some(config) = world.get_resource::<FoundryConfig>() {
            self.time = config.time_seconds;
            self.enabled = config.forcefield_enabled;
        } else {
            self.enabled = true;
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara::render3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let epoch = gpu.gpu_context().epoch();
        if self.epoch != Some(epoch) {
            self.clear_caches();
            self.epoch = Some(epoch);
        }
        let view = board.attachments();
        self.prepared_bind_groups.clear();
        if self.vertex_buffer.is_none() {
            let vertices = build_ring_strip_mesh(1.53, 0.031, 64, [1.0, 1.0, 1.0, 1.0]);
            self.vertex_count = vertices.len() as u32;
            let bytes = bytemuck::cast_slice(&vertices);
            let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("foundry.forcefield_ring.vb"),
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            gpu.write_buffer(&buffer, 0, bytes);
            self.vertex_buffer = Some(buffer);
        }
        let key = (view.color_format, view.depth_format, view.sample_count);
        let (_, layout) = self.pipelines.entry(key).or_insert_with(|| {
            create_feature_pipeline(
                gpu.device(),
                &self.shader.get(gpu.device(), epoch),
                "foundry.forcefield_ring",
                key,
                true,
                false,
            )
        });
        let ring_specs = [
            (
                Quat::from_rotation_y(self.time * 0.65) * Quat::from_rotation_x(0.42),
                Vec3::splat(1.0),
                [0.12, 1.27, 1.98, 1.0],
            ),
            (
                Quat::from_rotation_y(-self.time * 0.50) * Quat::from_rotation_z(0.58),
                Vec3::splat(1.16),
                [1.90, 0.62, 0.20, 1.0],
            ),
        ];
        for (rotation, scale, tint) in ring_specs {
            let model = Mat4::from_scale_rotation_translation(scale, rotation, REACTOR_CENTER);
            let uniform = FeatureUniform {
                view_proj: view.view_proj.to_cols_array_2d(),
                model: model.to_cols_array_2d(),
                tint,
            };
            let buffer = gpu.upload_buffer(
                "foundry.forcefield_ring.ub",
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&uniform),
            )?;
            let group = self
                .bind_groups
                .get_or_create(&(key, buffer.clone()), self.frame, || {
                    GpuContext::create_bind_group(
                        gpu.device(),
                        &wgpu::BindGroupDescriptor {
                            label: Some("foundry.forcefield_ring.bg"),
                            layout,
                            entries: &[wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buffer.as_entire_binding(),
                            }],
                        },
                    )
                })
                .clone();
            self.prepared_bind_groups.push(group);
        }
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara::render3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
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
        self.shader.clear(self.epoch.take());
        self.vertex_buffer = None;
        self.pipelines.clear();
        self.bind_groups.clear();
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
    frame: u64,
    epoch: Option<GpuEpoch>,
    vertex_buffer: Option<wgpu::Buffer>,
    vertex_count: u32,
    shader: FeatureShader,
    pipelines: HashMap<FeaturePipelineKey, (wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    bind_groups: BindingCache<(FeaturePipelineKey, wgpu::Buffer), wgpu::BindGroup>,
    prepared_bind_group: Option<wgpu::BindGroup>,
}

impl RenderFeature3d for ScannerBeamFeature {
    fn descriptor(&self) -> nara::render3d::FeatureDescriptor {
        nara::render3d::FeatureDescriptor::new(
            nara::render3d::RenderFeature3dStage::AfterTransparent,
        )
    }

    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.enabled
    }

    fn extract(&mut self, world: &World, _: &[&RenderFramePacket]) {
        self.frame = self.frame.saturating_add(1);
        self.bind_groups.prune(self.frame);
        self.prepared_bind_group = None;
        if let Some(config) = world.get_resource::<FoundryConfig>() {
            self.time = config.time_seconds;
            self.enabled = config.scanner_enabled;
        } else {
            self.enabled = true;
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara::render3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let epoch = gpu.gpu_context().epoch();
        if self.epoch != Some(epoch) {
            self.clear_caches();
            self.epoch = Some(epoch);
        }
        let view = board.attachments();
        self.prepared_bind_group = None;
        if self.vertex_buffer.is_none() {
            let vertices = build_ring_strip_mesh(1.0, 0.08, 72, [1.0, 1.0, 1.0, 1.0]);
            self.vertex_count = vertices.len() as u32;
            let bytes = bytemuck::cast_slice(&vertices);
            let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("foundry.scanner_beam.vb"),
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            gpu.write_buffer(&buffer, 0, bytes);
            self.vertex_buffer = Some(buffer);
        }
        let key = (view.color_format, view.depth_format, view.sample_count);
        let (_, layout) = self.pipelines.entry(key).or_insert_with(|| {
            create_feature_pipeline(
                gpu.device(),
                &self.shader.get(gpu.device(), epoch),
                "foundry.scanner_beam",
                key,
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
            bytemuck::bytes_of(&uniform),
        )?;
        self.prepared_bind_group = Some(
            self.bind_groups
                .get_or_create(&(key, buffer.clone()), self.frame, || {
                    GpuContext::create_bind_group(
                        gpu.device(),
                        &wgpu::BindGroupDescriptor {
                            label: Some("foundry.scanner_beam.bg"),
                            layout,
                            entries: &[wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buffer.as_entire_binding(),
                            }],
                        },
                    )
                })
                .clone(),
        );
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara::render3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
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
        self.shader.clear(self.epoch.take());
        self.vertex_buffer = None;
        self.pipelines.clear();
        self.bind_groups.clear();
        self.prepared_bind_group = None;
    }
}

// ============================================================================
// L2 PostProcessPass (BeforeToneMapping): Depth + Normal Edge Detection & Scan
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct EdgeUniform {
    rect: [u32; 4],
    params: [f32; 4], // x = time, y = toon_ink (0.0 = cyber accent, 1.0 = dark ink), z = strength, w = unused
}

const TACTICAL_EDGE_WGSL: &str = r#"
struct EdgeUniform {
    rect: vec4u,
    params: vec4<f32>,
};

@group(0) @binding(0) var scene_color: texture_2d<f32>;
@group(0) @binding(1) var scene_depth: texture_depth_2d;
@group(0) @binding(2) var scene_normal: texture_2d<f32>;
@group(0) @binding(3) var<uniform> edge: EdgeUniform;
@group(0) @binding(4) var motion: texture_2d<f32>;
@group(0) @binding(5) var reactive: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
}

fn load_depth(p: vec2<i32>, limit: vec2<i32>) -> f32 {
    return textureLoad(scene_depth, clamp(p, vec2i(edge.rect.xy), limit), 0);
}

fn load_normal(p: vec2<i32>, limit: vec2<i32>) -> vec4<f32> {
    return textureLoad(scene_normal, clamp(p, vec2i(edge.rect.xy), limit), 0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return shade_edge(pos, 1.0);
}

@fragment
fn fs_temporal(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let p = surface_pixel(pos);
    let v = textureLoad(motion, p, 0);
    let mask = textureLoad(reactive, p, 0).r;
    let speed = select(0.0, saturate(length(v.xy) * 32.0), v.w == 1.0);
    return shade_edge(pos, 1.0 - 0.5 * max(speed, mask));
}

fn surface_pixel(pos: vec4f) -> vec2i {
    let uv = pos.xy / vec2f(textureDimensions(scene_color));
    return vec2i(edge.rect.xy + min(vec2u(uv * vec2f(edge.rect.zw)), edge.rect.zw - 1u));
}

fn shade_edge(pos: vec4f, confidence: f32) -> vec4f {
    let limit = vec2i(edge.rect.xy + edge.rect.zw) - 1;
    let p = surface_pixel(pos);
    let color = textureLoad(scene_color, vec2i(pos.xy), 0);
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
        rgb = rgb + accent * (edge_mask * confidence * (0.045 + 0.24 * scan_band));
    }
    return vec4<f32>(rgb, color.a);
}
"#;

type EdgeBindGroupKey = (
    wgpu::TextureFormat,
    wgpu::TextureView,
    wgpu::TextureView,
    wgpu::TextureView,
    Option<[wgpu::TextureView; 2]>,
    wgpu::Buffer,
);

/// L2 `BeforeToneMapping` post-process pass consuming Nara's shared `"3d.depth"` & `"3d.normal"`.
pub struct TacticalEdgePostProcess {
    only_target: RenderTarget,
    time: f32,
    toon_ink: bool,
    frame: u64,
    epoch: Option<GpuEpoch>,
    pipeline: Option<(
        wgpu::TextureFormat,
        wgpu::RenderPipeline,
        wgpu::BindGroupLayout,
    )>,
    bind_groups: BindingCache<EdgeBindGroupKey, wgpu::BindGroup>,
}

impl TacticalEdgePostProcess {
    pub const PASS_ID: PassId = PassId("foundry.tactical_edge");

    pub fn new(only_target: RenderTarget, toon_ink: bool) -> Self {
        Self {
            only_target,
            time: 0.0,
            toon_ink,
            frame: 0,
            epoch: None,
            pipeline: None,
            bind_groups: BindingCache::default(),
        }
    }
}

impl PostProcessPass for TacticalEdgePostProcess {
    fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.bind_groups.prune(self.frame);
    }

    fn required_view_transients(&self) -> &[&'static str] {
        if self.toon_ink {
            &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
        } else {
            &[
                Render3dShared::DEPTH_LABEL,
                Render3dShared::NORMAL_LABEL,
                Render3dShared::VELOCITY_LABEL,
                Render3dShared::REACTIVE_MASK_LABEL,
            ]
        }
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
        let epoch = context.gpu_context().epoch();
        if self.epoch != Some(epoch) {
            self.clear_caches();
            self.epoch = Some(epoch);
        }
        let color = pass.read(0)?.target;
        let depth = pass.read(1)?.target;
        let normal = pass.read(2)?.target;
        let temporal = if self.toon_ink {
            None
        } else {
            Some([
                pass.read(3)?.target.view.clone(),
                pass.read(4)?.target.view.clone(),
            ])
        };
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
                            wgpu::BindGroupLayoutEntry {
                                binding: 4,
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
                                binding: 5,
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
                        ][..if self.toon_ink { 4 } else { 6 }],
                    });
            let pipeline_layout =
                context
                    .device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("foundry.tactical_edge.pl"),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
            let pipeline = GpuContext::create_render_pipeline(
                context.device,
                &wgpu::RenderPipelineDescriptor {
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
                        entry_point: Some(if self.toon_ink {
                            "fs_main"
                        } else {
                            "fs_temporal"
                        }),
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
                },
            );
            self.bind_groups.clear();
            self.pipeline = Some((output.format, pipeline, layout));
        }

        let rect = context
            .frame
            .views()
            .iter()
            .find_map(|v| context.view_plan(v.id))
            .map(|p| p.resolution.render_rect)
            .ok_or(WgpuRenderError::InvalidTarget("missing tactical camera"))?;
        let uniform = EdgeUniform {
            rect: [
                rect.physical_x,
                rect.physical_y,
                rect.physical_width,
                rect.physical_height,
            ],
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
            bytemuck::bytes_of(&uniform),
        )?;
        let (_, pipeline, layout) = self.pipeline.as_ref().expect("pipeline initialized");
        let bind_group = self.bind_groups.get_or_create(
            &(
                output.format,
                color.view.clone(),
                depth.view.clone(),
                normal.view.clone(),
                temporal.clone(),
                uniform_buffer.clone(),
            ),
            self.frame,
            || {
                let mut entries = vec![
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
                ];
                if let Some(views) = &temporal {
                    entries.extend(views.iter().enumerate().map(|(i, v)| wgpu::BindGroupEntry {
                        binding: 4 + i as u32,
                        resource: wgpu::BindingResource::TextureView(v),
                    }));
                }
                GpuContext::create_bind_group(
                    context.device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("foundry.tactical_edge.bg"),
                        layout,
                        entries: &entries,
                    },
                )
            },
        );
        let mut rpass = begin_color_pass(
            context,
            output.view,
            "foundry.tactical_edge",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, bind_group, &[]);
        rpass.draw(0..3, 0..1);
        drop(rpass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.bind_groups.clear();
    }
}
