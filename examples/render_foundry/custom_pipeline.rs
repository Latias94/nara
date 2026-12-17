//! L4 custom `RenderViewPass` with reverse-Z cel shading and rim lighting. It reuses
//! graph transients for shared depth and normals, ring-buffer uploads, and the stock
//! post-process and Fret overlay stages.

use std::{collections::HashMap, sync::Arc};

use nara::{
    prelude::*,
    render_core::{ExtractedView, RenderFramePacket, ViewMapping, ViewPipelineId, graph::PassId},
    render_wgpu::{
        GpuContext, GpuEpoch, GpuMesh, GpuMeshCache, GpuMeshUpload, GraphResourceKey,
        PooledTextureDescriptor, RenderPassContext, RenderViewPass, ViewGraph, ViewPassResources,
        ViewStepId, WgpuRenderError, mesh_asset::MeshKey, post_process::BindingCache,
        premultiplied_clear_color, wgpu,
    },
    render3d::Gpu3dPass,
};

/// Installs the Foundry overlays into their stock 3D stages. Each feature supplies its
/// own per-view activation when the stock renderer plans those stages.
pub(crate) fn install_stock_features(pass: &mut Gpu3dPass) {
    use crate::extensions::{ForcefieldRingFeature, ScannerBeamFeature};

    pass.register_feature(ForcefieldRingFeature::default());
    pass.register_feature(ScannerBeamFeature::default());
}

pub(crate) const TOON_PIPELINE: ViewPipelineId = ViewPipelineId::new("foundry.toon");
const TOON_DEPTH: GraphResourceKey = GraphResourceKey::new("foundry.toon", "depth");
const TOON_NORMAL: GraphResourceKey = GraphResourceKey::new("foundry.toon", "normal");
const STEP_TOON_PASS: ViewStepId = ViewStepId::new("toon_pass");
const MAX_LOCAL_LIGHTS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToonVertex {
    position: [f32; 3],
    normal: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToonLight {
    pos_range: [f32; 4],
    color_intensity: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToonViewUniform {
    view_proj: [[f32; 4]; 4],
    view_rot: [[f32; 4]; 4],
    camera_pos: [f32; 4],
    sun_dir: [f32; 4],
    sun_color: [f32; 4],
    ambient: [f32; 4],
    counts: [u32; 4],
    lights: [ToonLight; MAX_LOCAL_LIGHTS],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToonDrawRecord {
    model: [[f32; 4]; 4],
    normal_matrix: [[f32; 4]; 4],
    base_color: [f32; 4],
    emissive: [f32; 4],
}

const TOON_WGSL: &str = r#"
struct ToonLight {
    pos_range: vec4<f32>,
    color_intensity: vec4<f32>,
};

struct ViewUniform {
    view_proj: mat4x4<f32>,
    view_rot: mat4x4<f32>,
    camera_pos: vec4<f32>,
    sun_dir: vec4<f32>,
    sun_color: vec4<f32>,
    ambient: vec4<f32>,
    counts: vec4<u32>,
    lights: array<ToonLight, 16>,
};

struct DrawRecord {
    model: mat4x4<f32>,
    normal_matrix: mat4x4<f32>,
    base_color: vec4<f32>,
    emissive: vec4<f32>,
};

@group(0) @binding(0) var<uniform> view: ViewUniform;
@group(0) @binding(1) var<storage, read> draws: array<DrawRecord>;

struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
};

struct VertexOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) @interpolate(flat) draw_index: u32,
};

struct FragOut {
    @location(0) color: vec4<f32>,
    @location(1) view_normal: vec4<f32>,
};

@vertex
fn vs_main(input: VertexIn, @builtin(instance_index) draw_index: u32) -> VertexOut {
    let d = draws[draw_index];
    let world = d.model * vec4<f32>(input.position, 1.0);
    let n = normalize((d.normal_matrix * vec4<f32>(input.normal, 0.0)).xyz);
    var out: VertexOut;
    out.clip = view.view_proj * world;
    out.world_pos = world.xyz;
    out.world_normal = n;
    out.draw_index = draw_index;
    return out;
}

fn cel_band(ndotl: f32) -> f32 {
    if ndotl > 0.62 {
        return 1.0;
    }
    if ndotl > 0.18 {
        return 0.56;
    }
    if ndotl > -0.15 {
        return 0.28;
    }
    return 0.14;
}

fn shade_toon(input: VertexOut) -> vec3<f32> {
    let d = draws[input.draw_index];
    let n = normalize(input.world_normal);
    let v = normalize(view.camera_pos.xyz - input.world_pos);
    let l = normalize(-view.sun_dir.xyz);

    let ndotl = dot(n, l);
    let band = cel_band(ndotl);
    let h = normalize(l + v);
    let spec = step(0.92, dot(n, h)) * 0.42;
    let rim = pow(clamp(1.0 - max(dot(n, v), 0.0), 0.0, 1.0), 3.0) * 0.65;

    let hemi = mix(vec3<f32>(0.08, 0.11, 0.19), vec3<f32>(0.22, 0.30, 0.44), n.y * 0.5 + 0.5);
    var lit = d.base_color.rgb * (view.ambient.rgb + hemi * 0.55 + view.sun_color.rgb * band);
    lit += view.sun_color.rgb * spec;

    let count = min(view.counts.x, 16u);
    for (var i = 0u; i < count; i += 1u) {
        let light = view.lights[i];
        let to_l = light.pos_range.xyz - input.world_pos;
        let dist = length(to_l);
        let range = max(light.pos_range.w, 0.001);
        if dist < range {
            let atten = pow(1.0 - dist / range, 2.0);
            let local_band = step(0.15, dot(n, to_l / max(dist, 0.0001))) * 0.8 + 0.2;
            lit += d.base_color.rgb * light.color_intensity.rgb * (light.color_intensity.w * atten * local_band * 0.24);
        }
    }

    lit += vec3<f32>(0.26, 0.78, 1.05) * rim * (0.35 + 0.65 * max(ndotl, 0.0));
    lit += d.emissive.rgb;
    return lit;
}

@fragment
fn fs_color_only(input: VertexOut) -> @location(0) vec4<f32> {
    let rgb = shade_toon(input);
    return vec4<f32>(rgb, 1.0);
}

@fragment
fn fs_color_and_normal(input: VertexOut) -> FragOut {
    let rgb = shade_toon(input);
    let vn = normalize((view.view_rot * vec4<f32>(normalize(input.world_normal), 0.0)).xyz);
    var out: FragOut;
    out.color = vec4<f32>(rgb, 1.0);
    out.view_normal = vec4<f32>(vn, 1.0);
    return out;
}
"#;

type PipelineKey = (wgpu::TextureFormat, bool);

struct CapturedDraw {
    mesh: Arc<MeshAsset>,
    record: ToonDrawRecord,
}

/// Cel-shaded view pass selected by [`TOON_PIPELINE`].
#[derive(Default)]
pub struct ToonCustomPipeline {
    draws: Vec<CapturedDraw>,
    sun_dir: Vec3,
    sun_color: Vec3,
    ambient: Vec3,
    local_lights: Vec<ToonLight>,
    frame: u64,
    epoch: Option<GpuEpoch>,
    meshes: Option<GpuMeshCache<MeshKey>>,
    pipelines: HashMap<PipelineKey, (wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    bind_groups: BindingCache<(PipelineKey, wgpu::Buffer, wgpu::Buffer), wgpu::BindGroup>,
    scratch_meshes: Vec<GpuMesh>,
    scratch_records: Vec<ToonDrawRecord>,
}

impl ToonCustomPipeline {
    fn ensure_mesh(
        &mut self,
        context: &mut RenderPassContext<'_>,
        mesh: &Arc<MeshAsset>,
    ) -> Result<GpuMesh, WgpuRenderError> {
        let key = MeshKey(Arc::clone(mesh));
        let cache = self
            .meshes
            .get_or_insert_with(|| GpuMeshCache::new(context.device, 512));
        if let Some(cached) = cache.resident(&key, self.frame) {
            return Ok(cached);
        }
        let positions = mesh.positions();
        let normals = mesh.attributes().normals.as_deref();
        let vertices: Vec<ToonVertex> = positions
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let n = normals.and_then(|ns| ns.get(i).copied()).unwrap_or(Vec3::Y);
                ToonVertex {
                    position: p.to_array(),
                    normal: n.to_array(),
                }
            })
            .collect();
        let indices: Vec<u32> = mesh.indices().iter().collect();
        cache.get_or_upload(
            context,
            key,
            GpuMeshUpload {
                vertices: bytemuck::cast_slice(&vertices),
                vertex_stride: std::mem::size_of::<ToonVertex>() as u64,
                indices: Some((bytemuck::cast_slice(&indices), wgpu::IndexFormat::Uint32)),
                aux: None,
            },
            self.frame,
        )
    }

    fn pipeline_for(
        &mut self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        with_normals: bool,
    ) -> &(wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        self.pipelines
            .entry((color_format, with_normals))
            .or_insert_with(|| {
                let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("foundry.toon.shader"),
                    source: wgpu::ShaderSource::Wgsl(TOON_WGSL.into()),
                });
                let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("foundry.toon.bgl"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("foundry.toon.pl"),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
                let mut targets = vec![Some(wgpu::ColorTargetState {
                    format: color_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })];
                if with_normals {
                    targets.push(Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba16Float,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    }));
                }
                let pipeline = GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some("foundry.toon.pipeline"),
                        layout: Some(&pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[Some(wgpu::VertexBufferLayout {
                                array_stride: std::mem::size_of::<ToonVertex>() as u64,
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
                                        format: wgpu::VertexFormat::Float32x3,
                                    },
                                ],
                            })],
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &shader,
                            entry_point: Some(if with_normals {
                                "fs_color_and_normal"
                            } else {
                                "fs_color_only"
                            }),
                            compilation_options: Default::default(),
                            targets: &targets,
                        }),
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleList,
                            cull_mode: Some(wgpu::Face::Back),
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: wgpu::TextureFormat::Depth32Float,
                            depth_write_enabled: Some(true),
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            stencil: Default::default(),
                            bias: Default::default(),
                        }),
                        multisample: Default::default(),
                        multiview_mask: None,
                        cache: None,
                    },
                );
                (pipeline, layout)
            })
    }
}

impl RenderViewPass for ToonCustomPipeline {
    fn needs_hdr(&self) -> bool {
        true
    }

    fn requires_linear_scene(&self) -> bool {
        true
    }

    fn begin_frame(&mut self, world: &World, _: &[&RenderFramePacket]) {
        self.frame = self.frame.saturating_add(1);
        if let Some(cache) = &mut self.meshes {
            cache.prune(self.frame, 2);
        }
        self.bind_groups.prune(self.frame);
        self.scratch_meshes.clear();
        self.draws.clear();
        self.local_lights.clear();

        self.ambient = world
            .iter_entities()
            .filter_map(|e| e.get::<AmbientLight>())
            .fold(Vec3::ZERO, |acc, a| {
                acc + Vec3::new(a.color.r, a.color.g, a.color.b) * a.intensity
            });
        if self.ambient == Vec3::ZERO {
            self.ambient = Vec3::splat(0.18);
        }
        self.sun_dir = Vec3::new(-0.45, -0.82, -0.35).normalize();
        self.sun_color = Vec3::new(1.25, 1.15, 1.0);

        for (mesh, transform, material, vis) in world.iter_entities().filter_map(|e| {
            Some((
                e.get::<Mesh3d>()?.0.inline_asset()?,
                e.get::<GlobalTransform3d>()?,
                e.get::<StandardMaterial>(),
                e.get::<InheritedVisibility>(),
            ))
        }) {
            if vis.is_some_and(|v| !v.get()) {
                continue;
            }
            let model = Mat4::from(transform.affine());
            let normal_matrix = model.inverse().transpose();
            let (base, emissive) = material
                .and_then(|material| {
                    nara::asset::AssetResolver::resolve(world, Some(&material.0)).value
                })
                .map_or(([0.65, 0.72, 0.80, 1.0], [0.0, 0.0, 0.0, 0.0]), |m| {
                    let d = m.descriptor();
                    (
                        [
                            d.base_color.r,
                            d.base_color.g,
                            d.base_color.b,
                            d.base_color.a,
                        ],
                        d.emissive.to_vec3().extend(0.0).to_array(),
                    )
                });
            self.draws.push(CapturedDraw {
                mesh: Arc::clone(mesh),
                record: ToonDrawRecord {
                    model: model.to_cols_array_2d(),
                    normal_matrix: normal_matrix.to_cols_array_2d(),
                    base_color: base,
                    emissive,
                },
            });
        }

        for e in world.iter_entities() {
            if let (Some(dir_light), Some(tr)) =
                (e.get::<DirectionalLight>(), e.get::<GlobalTransform3d>())
            {
                let forward = tr.affine().transform_vector3(Vec3::NEG_Z);
                if forward.length_squared() > 1e-6 {
                    self.sun_dir = forward.normalize();
                }
                self.sun_color = Vec3::new(dir_light.color.r, dir_light.color.g, dir_light.color.b)
                    * dir_light.intensity.min(3.5);
                break;
            }
        }

        for e in world.iter_entities() {
            if self.local_lights.len() >= MAX_LOCAL_LIGHTS {
                break;
            }
            if let (Some(point), Some(tr)) = (e.get::<PointLight>(), e.get::<GlobalTransform3d>()) {
                let p = tr.translation();
                self.local_lights.push(ToonLight {
                    pos_range: [p.x, p.y, p.z, point.range],
                    color_intensity: [point.color.r, point.color.g, point.color.b, point.intensity],
                });
            }
        }
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let extent = graph.extent();
        let depth_desc = PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Depth32Float)
        };
        let depth = if graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL) {
            let (id, first) =
                graph.shared_transient(Render3dShared::DEPTH_LABEL, TOON_DEPTH, depth_desc)?;
            if first { id } else { graph.next_version(id) }
        } else {
            graph.transient(TOON_DEPTH, depth_desc)
        };

        let previous_color = graph.scene_color();
        let next_color = graph.next_version(previous_color);
        let color_input = matches!(view.load, ViewLoadOp::Load).then_some(previous_color);

        let mut writes = [next_color, depth, depth];
        let mut write_count = 2;
        if graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL) {
            let normal_desc =
                PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
            let (id, first) =
                graph.shared_transient(Render3dShared::NORMAL_LABEL, TOON_NORMAL, normal_desc)?;
            writes[write_count] = if first { id } else { graph.next_version(id) };
            write_count += 1;
        }

        graph.add_pass(
            PassId("foundry.toon.main"),
            STEP_TOON_PASS,
            color_input.as_slice(),
            &writes[..write_count],
        );
        graph.set_scene_color(next_color);
        graph.set_view_depth(depth);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        _step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let ViewMapping::ThreeD(mapping3d) = view.mapping else {
            return Ok(());
        };
        let epoch = context.gpu_context().epoch();
        if self.epoch != Some(epoch) {
            self.clear_caches();
            self.epoch = Some(epoch);
        }

        let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
        let depth_target = pass.write(TOON_DEPTH)?.target;
        let normal_target = pass.write(TOON_NORMAL).ok().map(|t| t.target);
        let with_normals = normal_target.is_some();

        self.scratch_meshes.clear();
        for index in 0..self.draws.len() {
            let mesh = Arc::clone(&self.draws[index].mesh);
            let cached = self.ensure_mesh(context, &mesh)?;
            self.scratch_meshes.push(cached);
        }

        self.scratch_records.clear();
        if self.draws.is_empty() {
            self.scratch_records.push(ToonDrawRecord {
                model: Mat4::IDENTITY.to_cols_array_2d(),
                normal_matrix: Mat4::IDENTITY.to_cols_array_2d(),
                base_color: [0.0; 4],
                emissive: [0.0; 4],
            });
        } else {
            self.scratch_records
                .extend(self.draws.iter().map(|d| d.record));
        }

        let mut lights = [ToonLight {
            pos_range: [0.0; 4],
            color_intensity: [0.0; 4],
        }; MAX_LOCAL_LIGHTS];
        for (dst, src) in lights.iter_mut().zip(&self.local_lights) {
            *dst = *src;
        }
        let view_proj = mapping3d.world_to_clip_matrix();
        let eye = mapping3d
            .camera_world_position()
            .unwrap_or(Vec3::new(0.0, 4.0, 10.0));
        let normal_m3 = mapping3d
            .world_to_view_normal_matrix()
            .unwrap_or(Mat3::IDENTITY);
        let view_rot = Mat4::from_mat3(normal_m3);

        let view_uniform = ToonViewUniform {
            view_proj: view_proj.to_cols_array_2d(),
            view_rot: view_rot.to_cols_array_2d(),
            camera_pos: [eye.x, eye.y, eye.z, 1.0],
            sun_dir: [self.sun_dir.x, self.sun_dir.y, self.sun_dir.z, 0.0],
            sun_color: [self.sun_color.x, self.sun_color.y, self.sun_color.z, 1.0],
            ambient: [self.ambient.x, self.ambient.y, self.ambient.z, 1.0],
            counts: [self.local_lights.len() as u32, 0, 0, 0],
            lights,
        };

        let view_ub = context.upload_buffer(
            "foundry.toon.view_ub",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&view_uniform),
        )?;
        let draws_sb = context.upload_buffer(
            "foundry.toon.draws_sb",
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&self.scratch_records),
        )?;

        let pipeline_key = (color_target.format, with_normals);
        let _ = self.pipeline_for(context.device, color_target.format, with_normals);
        let (pipeline, layout) = self
            .pipelines
            .get(&pipeline_key)
            .expect("toon pipeline cached");
        let bind_group = self.bind_groups.get_or_create(
            &(pipeline_key, view_ub.clone(), draws_sb.clone()),
            self.frame,
            || {
                GpuContext::create_bind_group(
                    context.device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("foundry.toon.bg"),
                        layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: view_ub.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: draws_sb.as_entire_binding(),
                            },
                        ],
                    },
                )
            },
        );

        let color_load = match view.load {
            ViewLoadOp::Clear(c) | ViewLoadOp::ClearViewport(c) => {
                wgpu::LoadOp::Clear(premultiplied_clear_color(c))
            }
            ViewLoadOp::Load => wgpu::LoadOp::Load,
        };
        let color_attachments = [
            Some(wgpu::RenderPassColorAttachment {
                view: color_target.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: color_load,
                    store: wgpu::StoreOp::Store,
                },
            }),
            normal_target.map(|normal| wgpu::RenderPassColorAttachment {
                view: normal.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            }),
        ];
        let attachment_count = if with_normals { 2 } else { 1 };

        let mut rpass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("foundry.toon.main"),
                color_attachments: &color_attachments[..attachment_count],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth_target.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        rpass.set_viewport(
            view.viewport.physical_x as f32,
            view.viewport.physical_y as f32,
            view.viewport.physical_width as f32,
            view.viewport.physical_height as f32,
            0.0,
            1.0,
        );
        rpass.set_scissor_rect(
            view.viewport.physical_x,
            view.viewport.physical_y,
            view.viewport.physical_width,
            view.viewport.physical_height,
        );
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, bind_group, &[]);
        let mut draw_calls = 0usize;
        for (draw_index, cached) in self.scratch_meshes.iter().enumerate() {
            if let Some(indices) = &cached.indices {
                rpass.set_vertex_buffer(0, cached.vertex_buffer.slice(..));
                rpass.set_index_buffer(indices.buffer.slice(..), indices.format);
                rpass.draw_indexed(
                    0..indices.count,
                    0,
                    draw_index as u32..draw_index as u32 + 1,
                );
                draw_calls += 1;
            }
        }
        drop(rpass);
        context.record_world_instances(self.scratch_meshes.len());
        context.record_draw_calls(draw_calls);
        Ok(())
    }

    fn abort_frame(&mut self) {
        self.scratch_meshes.clear();
    }

    fn clear_caches(&mut self) {
        self.meshes = None;
        self.pipelines.clear();
        self.bind_groups.clear();
        self.scratch_meshes.clear();
        self.scratch_records.clear();
    }
}
