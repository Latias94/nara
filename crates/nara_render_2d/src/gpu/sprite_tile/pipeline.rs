use std::collections::HashMap;
use std::task::{Poll, Waker};

use crate::material::{AlphaMode2d, Material2dDeclaration, Material2dGeneration};
use crate::shader::builtin::{
    GPU_PARTICLES_2D, MESH_VERTEX_2D, MULTI_MESH_NORMAL_VERTEX, MULTI_MESH_VERTEX,
    SKIN_NORMAL_VERTEX_2D, SKIN_VERTEX_2D, SPRITE_QUAD, SPRITE_QUAD_FORWARD, SPRITE_QUAD_NORMAL,
    SPRITE_QUAD_SKIN_NORMAL, TILE_VERTEX_IMMEDIATE, TILE_VERTEX_UNIFORM, TRAIL_VERTEX_2D,
};
use crate::sprite_render::batching::{PreparedMaterial2d, SpriteBatch, SpriteBatchKind};
use nara_render_core::gpu::{
    GpuContext, GpuEpoch, RenderPipelineCache, WgpuRenderError, texture_layout_entry,
};
#[cfg(not(target_family = "wasm"))]
use nara_render_core::{gpu::validate_custom_pipeline, shader::NativePipelineJob};

use super::{
    TILE_VIEW_BYTES,
    geometry::{normal_vertex_layout, trail_vertex_layout, vertex_layout},
    multi_mesh::{MULTI_MESH_UNIFORM_BYTES, MULTI_MESH_VERTEX_BUFFERS},
    particles::ParticleViewUniform,
    promotion::ValidationState,
    view_uniform::VIEW_UNIFORM_BYTES,
};

const MAX_CACHED_PIPELINES: usize = 64;
const MAX_CACHED_UNIFORM_BINDINGS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Projection {
    Clip,
    Trail,
    Mesh,
    SkinnedMesh,
    Particles,
    MultiMesh,
    TileUniform,
    TileImmediate,
}

impl Projection {
    pub(super) fn for_tiles(device: &wgpu::Device) -> Self {
        if device.features().contains(wgpu::Features::IMMEDIATES)
            && device.limits().max_immediate_size >= TILE_VIEW_BYTES
        {
            Self::TileImmediate
        } else {
            Self::TileUniform
        }
    }

    pub(super) fn for_batch(self, batch: &SpriteBatch) -> Self {
        if batch.kind == SpriteBatchKind::Trail {
            Self::Trail
        } else if batch.tile_chunk.is_some() {
            self
        } else {
            Self::Clip
        }
    }

    pub(super) fn needs_view_uniform(self, custom_material: bool) -> bool {
        custom_material
            || matches!(
                self,
                Self::TileUniform | Self::MultiMesh | Self::SkinnedMesh | Self::Particles
            )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DrawTarget {
    pub format: wgpu::TextureFormat,
    pub coverage_only: bool,
    preserve_alpha: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DrawPipelineKey {
    pub(super) format: wgpu::TextureFormat,
    pub(super) mixed: bool,
    // For additive draws in a lit view, identifies whether the alpha-preserving
    // RGB-coverage replay uses the color pipeline or the coverage-only pipeline.
    pub(super) preserve_additive_alpha: Option<bool>,
    pub(super) alpha: AlphaMode2d,
    pub(super) projection: Projection,
    pub(super) normal_mapped: bool,
    pub(super) flat_lit: bool,
    pub(super) stencil: bool,
}

impl DrawPipelineKey {
    pub(super) fn new(
        (format, mixed, split_alpha): (wgpu::TextureFormat, bool, bool),
        alpha: AlphaMode2d,
        projection: Projection,
        unlit: bool,
    ) -> Self {
        Self {
            format,
            mixed,
            preserve_additive_alpha: (split_alpha && alpha == AlphaMode2d::Additive)
                .then_some(unlit),
            alpha,
            projection,
            normal_mapped: false,
            flat_lit: false,
            stencil: false,
        }
    }

    fn targets(self) -> (DrawTarget, Option<DrawTarget>) {
        (
            DrawTarget {
                format: self.format,
                coverage_only: false,
                preserve_alpha: self.preserve_additive_alpha == Some(false),
            },
            self.mixed.then_some(DrawTarget {
                format: self.format,
                coverage_only: true,
                preserve_alpha: self.preserve_additive_alpha == Some(true),
            }),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    target: DrawTarget,
    alpha: AlphaMode2d,
    projection: Projection,
    normal_mapped: bool,
    stencil: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CustomPipelineKey {
    draw: DrawPipelineKey,
    shader: [u8; 32],
    bindings: [u8; 32],
}

impl CustomPipelineKey {
    fn new(draw: DrawPipelineKey, material: &Material2dGeneration) -> Self {
        Self {
            draw,
            shader: material.shader().digest(),
            bindings: material.declaration().binding_digest(),
        }
    }
}

#[derive(Clone)]
pub(super) struct DrawPipelines {
    pub(super) color: wgpu::RenderPipeline,
    pub(super) coverage: Option<wgpu::RenderPipeline>,
}

#[derive(Clone)]
pub(super) struct CustomPipelines {
    pub(super) draw: DrawPipelines,
    pub(super) layout: wgpu::BindGroupLayout,
}

struct CustomPipelineEntry {
    validation: ValidationState<CustomPipelines>,
    used_at: u64,
    // The digest-keyed cache owns rejection deduplication for the entry's residency.
    reported_epoch: Option<GpuEpoch>,
}

#[derive(Default)]
pub(super) struct Pipelines {
    pub(super) view_layout: Option<wgpu::BindGroupLayout>,
    pub(super) multi_mesh_layout: Option<wgpu::BindGroupLayout>,
    pub(super) normal_layout: Option<wgpu::BindGroupLayout>,
    pub(super) particle_view_layout: Option<wgpu::BindGroupLayout>,
    particle_draw_layout: Option<wgpu::BindGroupLayout>,
    skin_layout: Option<wgpu::BindGroupLayout>,
    tile_vertex: Option<wgpu::ShaderModule>,
    trail_vertex: Option<wgpu::ShaderModule>,
    mesh_vertex: Option<wgpu::ShaderModule>,
    skin_vertex: [Option<wgpu::ShaderModule>; 2],
    particle_shader: Option<wgpu::ShaderModule>,
    multi_mesh_vertex: [Option<wgpu::ShaderModule>; 2],
    stock_shader: Option<wgpu::ShaderModule>,
    normal_shader: Option<wgpu::ShaderModule>,
    skin_normal_shader: Option<wgpu::ShaderModule>,
    forward_shader: Option<wgpu::ShaderModule>,
    stock: Option<RenderPipelineCache<(PipelineKey, bool)>>,
    custom: HashMap<CustomPipelineKey, CustomPipelineEntry>,
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) next_custom_shader: Option<&'static str>,
}

impl Pipelines {
    pub(super) fn prune(&mut self, frame: u64) {
        self.custom
            .retain(|_, entry| frame.saturating_sub(entry.used_at) <= 3);
    }

    pub(super) fn stage_custom(
        &mut self,
        gpu: &GpuContext,
        texture_layout: &wgpu::BindGroupLayout,
        draw: DrawPipelineKey,
        material: &Material2dGeneration,
        frame: u64,
        replaces_active: impl FnOnce() -> bool,
    ) {
        let key = CustomPipelineKey::new(draw, material);
        if let Some(entry) = self.custom.get_mut(&key) {
            entry.used_at = frame;
            return;
        }

        let device = gpu.device();
        let validation = if let Err(error) = validate_device(
            material.declaration(),
            &device.limits(),
            draw.normal_mapped || draw.flat_lit,
        ) {
            ValidationState::Ready(Err(error))
        } else {
            #[cfg(all(test, not(target_family = "wasm")))]
            let test_shader = self.next_custom_shader.take();
            let normal = self.normal_layout(device, draw.normal_mapped || draw.flat_lit);
            let (view, vertex) = self.stock_inputs(device, draw, true);
            let (view, vertex) = (view.cloned(), vertex.cloned());
            let texture = texture_layout.clone();
            let material = material.clone();
            let create = move |device: &wgpu::Device| {
                let source = if draw.normal_mapped {
                    material.shader().normal_shader_source()
                } else if draw.flat_lit {
                    material.shader().forward_shader_source()
                } else {
                    material.shader().source()
                };
                #[cfg(all(test, not(target_family = "wasm")))]
                let source = test_shader.unwrap_or(source);
                let shader = create_shader(device, "nara_material_2d", source);
                let layout = material_layout(device, material.declaration());
                let pipeline_layout = create_layout(
                    device,
                    draw.projection,
                    &texture,
                    Some(&layout),
                    view.as_ref(),
                    normal.as_ref(),
                );
                let create = |target| {
                    create_pipeline(
                        device,
                        PipelineKey {
                            target,
                            alpha: draw.alpha,
                            projection: draw.projection,
                            normal_mapped: draw.normal_mapped,
                            stencil: draw.stencil,
                        },
                        &pipeline_layout,
                        &shader,
                        vertex.as_ref(),
                    )
                };
                let (color, coverage) = draw.targets();
                CustomPipelines {
                    draw: DrawPipelines {
                        color: create(color),
                        coverage: coverage.map(create),
                    },
                    layout,
                }
            };
            #[cfg(not(target_family = "wasm"))]
            let validation = if replaces_active() {
                let device = device.clone();
                match NativePipelineJob::start(move || {
                    validate_custom_pipeline(&device, || create(&device))
                }) {
                    Ok(job) => {
                        job.set_waker(gpu.callbacks().redraw_waker().as_ref());
                        ValidationState::Compiling {
                            job,
                            polled_at: frame,
                        }
                    }
                    Err(WgpuRenderError::TargetsBusy) => return,
                    Err(error) => ValidationState::Ready(Err(error)),
                }
            } else {
                ValidationState::start(device, || create(device))
            };
            #[cfg(target_family = "wasm")]
            let validation = {
                let _ = replaces_active;
                ValidationState::start(device, || create(device))
            };
            validation
        };
        self.custom.insert(
            key,
            CustomPipelineEntry {
                validation,
                used_at: frame,
                reported_epoch: None,
            },
        );
    }

    pub(super) fn custom(
        &mut self,
        draw: DrawPipelineKey,
        material: &Material2dGeneration,
        frame: u64,
        epoch: GpuEpoch,
        waker: Option<&Waker>,
    ) -> Result<Option<&CustomPipelines>, &WgpuRenderError> {
        let key = CustomPipelineKey::new(draw, material);
        let Some(entry) = self.custom.get_mut(&key) else {
            // A full compiler queue can be retried on the next frame.
            if let Some(waker) = waker {
                waker.wake_by_ref();
            }
            return Ok(None);
        };
        match entry.validation.poll(frame, waker) {
            Poll::Ready(Ok(pipelines)) => Ok(Some(pipelines)),
            Poll::Ready(Err(error)) if entry.reported_epoch != Some(epoch) => {
                entry.reported_epoch = Some(epoch);
                Err(error)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn stock(
        &mut self,
        device: &wgpu::Device,
        texture_layout: &wgpu::BindGroupLayout,
        draw: DrawPipelineKey,
        frame: u64,
    ) -> Result<DrawPipelines, WgpuRenderError> {
        let (color, coverage) = draw.targets();
        let shader = if draw.projection == Projection::Particles {
            self.particle_shader.get_or_insert_with(|| {
                create_shader(device, "nara_gpu_particles_2d_draw", GPU_PARTICLES_2D)
            })
        } else if draw.normal_mapped {
            if draw.projection == Projection::SkinnedMesh {
                self.skin_normal_shader.get_or_insert_with(|| {
                    create_shader(device, "nara_skin_2d_normal", SPRITE_QUAD_SKIN_NORMAL)
                })
            } else {
                self.normal_shader.get_or_insert_with(|| {
                    create_shader(device, "nara_sprite_normal", SPRITE_QUAD_NORMAL)
                })
            }
        } else if draw.flat_lit {
            self.forward_shader.get_or_insert_with(|| {
                create_shader(device, "nara_sprite_forward", SPRITE_QUAD_FORWARD)
            })
        } else {
            self.stock_shader
                .get_or_insert_with(|| create_shader(device, "nara_sprite_tile", SPRITE_QUAD))
        }
        .clone();
        let normal = self.normal_layout(device, draw.normal_mapped || draw.flat_lit);
        let particles = (draw.projection == Projection::Particles)
            .then(|| self.particle_draw_layout(device).clone());
        let (view, vertex) = self.stock_inputs(device, draw, false);
        let (view, vertex) = (view.cloned(), vertex.cloned());
        let entries = self
            .stock
            .get_or_insert_with(|| RenderPipelineCache::new(device, MAX_CACHED_PIPELINES));
        let mut get = |target| {
            let key = PipelineKey {
                target,
                alpha: draw.alpha,
                projection: draw.projection,
                normal_mapped: draw.normal_mapped,
                stencil: draw.stencil,
            };
            entries
                .get_or_try_create((key, draw.flat_lit), frame, |device| {
                    let layout = create_layout(
                        device,
                        draw.projection,
                        texture_layout,
                        particles.as_ref(),
                        view.as_ref(),
                        normal.as_ref(),
                    );
                    Ok((
                        create_pipeline(device, key, &layout, &shader, vertex.as_ref()),
                        (),
                    ))
                })
                .map(|(pipeline, ())| pipeline)
        };
        Ok(DrawPipelines {
            color: get(color)?,
            coverage: coverage.map(get).transpose()?,
        })
    }

    fn normal_layout(
        &mut self,
        device: &wgpu::Device,
        enabled: bool,
    ) -> Option<wgpu::BindGroupLayout> {
        enabled.then(|| {
            self.normal_layout
                .get_or_insert_with(|| super::super::lighting::normal_lighting_layout(device))
                .clone()
        })
    }

    fn stock_inputs(
        &mut self,
        device: &wgpu::Device,
        draw: DrawPipelineKey,
        custom: bool,
    ) -> (Option<&wgpu::BindGroupLayout>, Option<&wgpu::ShaderModule>) {
        let projection = draw.projection;
        let view_layout = if projection == Projection::SkinnedMesh {
            Some(
                &*self
                    .skin_layout
                    .get_or_insert_with(|| super::skin::layout(device)),
            )
        } else if projection == Projection::Particles {
            Some(&*self.particle_view_layout.get_or_insert_with(|| {
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara_gpu_particles_2d_view"),
                    entries: &[uniform_layout_entry(
                        size_of::<ParticleViewUniform>() as u64,
                        wgpu::ShaderStages::VERTEX,
                        true,
                    )],
                })
            }))
        } else if projection == Projection::MultiMesh {
            Some(&*self.multi_mesh_layout.get_or_insert_with(|| {
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara_multi_mesh_2d_view"),
                    entries: &[uniform_layout_entry(
                        MULTI_MESH_UNIFORM_BYTES,
                        wgpu::ShaderStages::VERTEX,
                        true,
                    )],
                })
            }))
        } else {
            projection.needs_view_uniform(custom).then(|| {
                &*self.view_layout.get_or_insert_with(|| {
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("nara_scene_view"),
                        entries: &[uniform_layout_entry(
                            VIEW_UNIFORM_BYTES,
                            wgpu::ShaderStages::VERTEX_FRAGMENT,
                            false,
                        )],
                    })
                })
            })
        };
        // Each native scene selects one tile vertex module for its device.
        let vertex = match projection {
            Projection::Clip | Projection::Particles => None,
            Projection::Trail => Some(&*self.trail_vertex.get_or_insert_with(|| {
                create_shader(device, "nara_trail_vertex", TRAIL_VERTEX_2D)
            })),
            Projection::Mesh => Some(&*self.mesh_vertex.get_or_insert_with(|| {
                create_shader(device, "nara_mesh2d_vertex", MESH_VERTEX_2D)
            })),
            Projection::SkinnedMesh => Some(
                &*self.skin_vertex[usize::from(draw.normal_mapped)].get_or_insert_with(|| {
                    let source = if draw.normal_mapped {
                        SKIN_NORMAL_VERTEX_2D
                    } else {
                        SKIN_VERTEX_2D
                    };
                    create_shader(device, "nara_skin_2d_vertex", source)
                }),
            ),
            Projection::MultiMesh => Some(
                &*self.multi_mesh_vertex[usize::from(draw.normal_mapped)].get_or_insert_with(
                    || {
                        let source = if draw.normal_mapped {
                            MULTI_MESH_NORMAL_VERTEX
                        } else {
                            MULTI_MESH_VERTEX
                        };
                        create_shader(device, "nara_multi_mesh_2d_vertex", source)
                    },
                ),
            ),
            Projection::TileImmediate | Projection::TileUniform => Some(
                &*self
                    .tile_vertex
                    .get_or_insert_with(|| create_tile_vertex(device, projection)),
            ),
        };
        (view_layout, vertex)
    }

    pub(super) fn skin_layout(&mut self, device: &wgpu::Device) -> &wgpu::BindGroupLayout {
        self.skin_layout
            .get_or_insert_with(|| super::skin::layout(device))
    }

    pub(super) fn particle_draw_layout(&mut self, device: &wgpu::Device) -> &wgpu::BindGroupLayout {
        self.particle_draw_layout
            .get_or_insert_with(|| super::particles::draw_layout(device))
    }
}

fn create_shader(device: &wgpu::Device, label: &str, source: &str) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

fn create_layout(
    device: &wgpu::Device,
    projection: Projection,
    texture_layout: &wgpu::BindGroupLayout,
    material_layout: Option<&wgpu::BindGroupLayout>,
    view_layout: Option<&wgpu::BindGroupLayout>,
    normal_layout: Option<&wgpu::BindGroupLayout>,
) -> wgpu::PipelineLayout {
    let layouts = [
        Some(texture_layout),
        material_layout,
        view_layout,
        normal_layout,
    ];
    let groups = if normal_layout.is_some() {
        4
    } else if view_layout.is_some() {
        3
    } else {
        1
    };
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("nara_sprite_tile"),
        bind_group_layouts: &layouts[..groups],
        immediate_size: if projection == Projection::TileImmediate {
            TILE_VIEW_BYTES
        } else {
            0
        },
    })
}

fn create_pipeline(
    device: &wgpu::Device,
    key: PipelineKey,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    vertex: Option<&wgpu::ShaderModule>,
) -> wgpu::RenderPipeline {
    let quad_buffer = [Some(if key.normal_mapped {
        normal_vertex_layout()
    } else {
        vertex_layout()
    })];
    let trail_buffer = [Some(trail_vertex_layout())];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_sprite_tile"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: vertex.unwrap_or(shader),
            entry_point: Some(match key.projection {
                Projection::Clip
                | Projection::Trail
                | Projection::Mesh
                | Projection::SkinnedMesh => "vs_main",
                Projection::TileImmediate | Projection::TileUniform => "vs_tile",
                Projection::MultiMesh => "vs_multi_mesh",
                Projection::Particles => "vs_particle",
            }),
            compilation_options: Default::default(),
            buffers: match key.projection {
                Projection::Mesh => &super::meshes::VERTEX_BUFFERS,
                Projection::SkinnedMesh => &super::skin::VERTEX_BUFFERS,
                Projection::Particles => &[],
                Projection::MultiMesh => &MULTI_MESH_VERTEX_BUFFERS,
                Projection::Trail => &trail_buffer,
                _ => &quad_buffer,
            },
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: key.stencil.then(|| super::canvas::stencil_state(false)),
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(
                match (key.normal_mapped && key.target.coverage_only, key.alpha) {
                    (true, AlphaMode2d::Opaque) => "fs_coverage_opaque",
                    (true, _) => "fs_coverage_main",
                    (false, AlphaMode2d::Opaque) => "fs_opaque",
                    (false, _) => "fs_main",
                },
            ),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: key.target.format,
                blend: blend_state(key.alpha, key.target),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn blend_state(alpha: AlphaMode2d, target: DrawTarget) -> Option<wgpu::BlendState> {
    use wgpu::{BlendComponent, BlendFactor, BlendOperation, BlendState};

    let mut blend = match alpha {
        AlphaMode2d::Opaque => BlendState::REPLACE,
        AlphaMode2d::Blend => BlendState::ALPHA_BLENDING,
        AlphaMode2d::Additive => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::SrcAlpha,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent::OVER,
        },
    };
    if target.coverage_only {
        blend.color.src_factor = BlendFactor::Zero;
    }
    if target.preserve_alpha {
        blend.alpha.src_factor = BlendFactor::Zero;
        blend.alpha.dst_factor = BlendFactor::One;
    }
    (target.coverage_only || alpha != AlphaMode2d::Opaque).then_some(blend)
}

fn create_tile_vertex(device: &wgpu::Device, projection: Projection) -> wgpu::ShaderModule {
    let source = if projection == Projection::TileImmediate {
        TILE_VERTEX_IMMEDIATE
    } else {
        TILE_VERTEX_UNIFORM
    };
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_tile_vertex"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

fn material_layout(
    device: &wgpu::Device,
    declaration: &Material2dDeclaration,
) -> wgpu::BindGroupLayout {
    let mut entries = vec![uniform_layout_entry(
        u64::from(declaration.parameters().byte_size()),
        wgpu::ShaderStages::FRAGMENT,
        false,
    )];
    entries.extend(
        declaration
            .textures()
            .iter()
            .map(|texture| texture_layout_entry(texture.binding())),
    );
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_material_2d"),
        entries: &entries,
    })
}

fn uniform_layout_entry(
    size: u64,
    visibility: wgpu::ShaderStages,
    has_dynamic_offset: bool,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset,
            min_binding_size: wgpu::BufferSize::new(size),
        },
        count: None,
    }
}

#[derive(Default)]
pub(super) struct UniformBindings {
    entries: HashMap<UniformKey, (wgpu::BindGroup, u64)>,
}

#[derive(PartialEq, Eq, Hash)]
struct UniformKey {
    layout: wgpu::BindGroupLayout,
    buffer: wgpu::Buffer,
    offset: u64,
    size: Option<wgpu::BufferSize>,
    textures: Vec<(u32, wgpu::TextureView)>,
}

impl UniformBindings {
    pub(super) fn prune(&mut self, frame: u64) {
        self.entries
            .retain(|_, (_, used_at)| frame.saturating_sub(*used_at) <= 2);
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn bind(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform: wgpu::BufferBinding<'_>,
        textures: Vec<(u32, wgpu::TextureView)>,
        frame: u64,
    ) -> wgpu::BindGroup {
        self.bind_counted(device, layout, uniform, textures, frame)
            .0
    }

    pub(super) fn bind_counted(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform: wgpu::BufferBinding<'_>,
        textures: Vec<(u32, wgpu::TextureView)>,
        frame: u64,
    ) -> (wgpu::BindGroup, bool) {
        let key = UniformKey {
            layout: layout.clone(),
            buffer: uniform.buffer.clone(),
            offset: uniform.offset,
            size: uniform.size,
            textures,
        };
        if let Some((group, used_at)) = self.entries.get_mut(&key) {
            *used_at = frame;
            return (group.clone(), false);
        }
        let mut entries = Vec::with_capacity(1 + key.textures.len());
        entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(uniform),
        });
        entries.extend(
            key.textures
                .iter()
                .map(|(binding, view)| wgpu::BindGroupEntry {
                    binding: *binding,
                    resource: wgpu::BindingResource::TextureView(view),
                }),
        );
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_scene_uniforms"),
            layout,
            entries: &entries,
        });
        if self.entries.len() < MAX_CACHED_UNIFORM_BINDINGS {
            self.entries.insert(key, (group.clone(), frame));
        }
        (group, true)
    }
}

pub(super) fn validate_capture(material: &PreparedMaterial2d) -> Result<(), WgpuRenderError> {
    let declaration = material.binding.generation().declaration();
    let valid = material.binding.uniform_bytes().len()
        == declaration.parameters().byte_size() as usize
        && material.textures.len() == declaration.textures().len()
        && material
            .textures
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0)
        && declaration.textures().iter().all(|texture| {
            material
                .binding
                .textures()
                .get(texture.id())
                .is_some_and(|handle| {
                    material.textures.iter().any(|(binding, image)| {
                        *binding == texture.binding()
                            && image.identity().key()
                                == nara_render_core::image::image_resource_key(*handle)
                    })
                })
        });
    if valid {
        Ok(())
    } else {
        Err(WgpuRenderError::Validation(format!(
            "material {:?} capture does not match its uniform and texture declarations",
            declaration.id(),
        )))
    }
}

fn validate_device(
    declaration: &Material2dDeclaration,
    limits: &wgpu::Limits,
    normal_mapped: bool,
) -> Result<(), WgpuRenderError> {
    let uniform = u64::from(declaration.parameters().byte_size()).max(VIEW_UNIFORM_BYTES);
    let max_binding = declaration
        .textures()
        .iter()
        .map(|texture| texture.binding())
        .max()
        .unwrap_or(0)
        .max(if normal_mapped { 6 } else { 1 });
    let extra = u64::from(normal_mapped);
    for (limit, required, available) in [
        (
            "max_uniform_buffer_binding_size",
            uniform,
            limits.max_uniform_buffer_binding_size,
        ),
        ("max_buffer_size", uniform, limits.max_buffer_size),
        (
            "max_sampled_textures_per_shader_stage",
            declaration.textures().len() as u64 + 1 + 2 * extra,
            u64::from(limits.max_sampled_textures_per_shader_stage),
        ),
        (
            "max_bindings_per_bind_group",
            u64::from(max_binding) + 1,
            u64::from(limits.max_bindings_per_bind_group),
        ),
        (
            "max_bind_groups",
            3 + extra,
            u64::from(limits.max_bind_groups),
        ),
        (
            "max_bind_groups_plus_vertex_buffers",
            4 + extra,
            u64::from(limits.max_bind_groups_plus_vertex_buffers),
        ),
        (
            "max_uniform_buffers_per_shader_stage",
            2 + extra,
            u64::from(limits.max_uniform_buffers_per_shader_stage),
        ),
        (
            "max_samplers_per_shader_stage",
            1,
            u64::from(limits.max_samplers_per_shader_stage),
        ),
        (
            "max_storage_buffers_per_shader_stage",
            2 * extra,
            u64::from(limits.max_storage_buffers_per_shader_stage),
        ),
    ] {
        if required > available {
            return Err(WgpuRenderError::Validation(format!(
                "material {:?} requires {limit} >= {required}, device enables {available}",
                declaration.id(),
            )));
        }
    }
    Ok(())
}
