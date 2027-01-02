use super::super::frame_cache::FrameCache;
use super::super::lighting::LightingTier;

use std::{
    collections::{HashMap, VecDeque},
    task::{Poll, Waker},
};

use crate::material::{AlphaMode, Material2dDeclaration, Material2dGeneration};
use crate::shader::builtin::{
    self as builtin, GPU_PARTICLES_2D, MESH_VERTEX_2D, MULTI_MESH_NORMAL_VERTEX, MULTI_MESH_VERTEX,
    SKIN_NORMAL_VERTEX_2D, SKIN_VERTEX_2D, SPRITE_QUAD, SPRITE_QUAD_FORWARD, SPRITE_QUAD_NORMAL,
    SPRITE_QUAD_SKIN_NORMAL, TILE_VERTEX_IMMEDIATE, TILE_VERTEX_UNIFORM, TRAIL_VERTEX_2D,
};
use crate::sprite_render::PreparedTexture2d;
use crate::sprite_render::batching::{SpriteBatch, SpriteBatchKind};
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;
use nara_render_core::gpu::{
    GpuContext, GpuEpoch, LayoutEntries, WgpuRenderError, texture_layout_entry,
};

use super::{
    TILE_VIEW_BYTES, ViewLighting, multi_mesh::MULTI_MESH_UNIFORM_BYTES,
    particles::ParticleViewUniform, promotion::ValidationState,
};

mod raster;
use raster::create_pipeline;
mod validation;
pub(in crate::gpu) use validation::forward_supported;
pub(super) use validation::validate_capture;
mod uniforms;
pub(super) use uniforms::*;
const MAX_CACHED_PIPELINES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Projection {
    Clip,
    Trail,
    Mesh,
    SkinnedMesh,
    // Included in both logical and physical pipeline keys. Dynamic draws
    // always shade to PMA, independent of their input texture encoding.
    Dynamic(nara_render_data::DynamicBlend2d),
    Particles,
    MultiMesh,
    TileUniform,
    TileImmediate,
}

const FORWARD_PROJECTIONS: [Projection; 8] = [
    Projection::Clip,
    Projection::Trail,
    Projection::TileUniform,
    Projection::TileImmediate,
    Projection::Mesh,
    Projection::SkinnedMesh,
    Projection::MultiMesh,
    Projection::Dynamic(nara_render_data::DynamicBlend2d::Normal),
];

impl Projection {
    fn is_mesh(self) -> bool {
        matches!(self, Self::Mesh | Self::SkinnedMesh)
    }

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
        (custom_material && !matches!(self, Self::Dynamic(_)))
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
pub(super) struct DrawPipelineKey<A = AlphaMode> {
    pub(super) format: wgpu::TextureFormat,
    pub(super) mixed: bool,
    // For additive draws in a lit view, identifies whether the alpha-preserving
    // RGB-coverage replay uses the color pipeline or the coverage-only pipeline.
    pub(super) preserve_additive_alpha: Option<bool>,
    pub(super) alpha: A,
    pub(super) projection: Projection,
    pub(super) mesh_displacement: bool,
    pub(super) normal_mapped: bool,
    pub(super) flat_lit: bool,
    pub(super) stencil: Option<wgpu::TextureFormat>,
    pub(super) premultiplied_texture: bool,
    pub(super) clip_masked: bool,
    pub(super) lighting_tier: LightingTier,
    pub(super) sample_count: u32,
}

impl DrawPipelineKey {
    pub(super) fn new(
        (format, mixed, split_alpha): (wgpu::TextureFormat, bool, bool),
        alpha: AlphaMode,
        projection: Projection,
        unlit: bool,
    ) -> Self {
        let alpha = sanitize_alpha_cutoff(alpha);
        Self {
            format,
            mixed,
            preserve_additive_alpha: (split_alpha
                && alpha == AlphaMode::Blend(nara_asset::BlendMode::Additive))
            .then_some(unlit),
            alpha,
            projection,
            mesh_displacement: false,
            normal_mapped: false,
            flat_lit: false,
            stencil: None,
            premultiplied_texture: false,
            clip_masked: false,
            lighting_tier: LightingTier::Unlit,
            sample_count: 1,
        }
    }

    pub(super) fn with_texture(mut self, texture: Option<&PreparedTexture2d>) -> Self {
        self.premultiplied_texture = matches!(texture, Some(PreparedTexture2d::RenderTarget(_)));
        self
    }

    pub(super) fn use_view_lighting(&mut self, view: &ViewLighting) {
        if self.normal_mapped || self.flat_lit {
            self.lighting_tier = view.lighting_tier();
        }
        self.sample_count = view.sample_count(self.format);
    }

    fn key(self, target: DrawTarget) -> PipelineKey {
        PipelineKey {
            target,
            alpha: self.alpha.into(),
            projection: self.projection,
            normal_mapped: self.normal_mapped,
            flat_lit: self.flat_lit,
            stencil: self.stencil,
            premultiplied_texture: self.premultiplied_texture,
            clip_masked: self.clip_masked,
            lighting_tier: self.lighting_tier,
            sample_count: self.sample_count,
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

// Only pipeline residency ignores the threshold. Promotion and diagnostics use
// the full, sanitized raster key, including the exact material cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PipelineAlpha {
    Opaque,
    Mask,
    Blend(nara_asset::BlendMode),
}

impl From<AlphaMode> for PipelineAlpha {
    fn from(alpha: AlphaMode) -> Self {
        match alpha {
            AlphaMode::Opaque => Self::Opaque,
            AlphaMode::Mask { .. } => Self::Mask,
            AlphaMode::Blend(mode) => Self::Blend(mode),
        }
    }
}

impl PipelineAlpha {
    fn is_blended(self) -> bool {
        matches!(self, Self::Blend(_))
    }
}

pub(super) fn cutoff(alpha: AlphaMode) -> f32 {
    match sanitize_alpha_cutoff(alpha) {
        AlphaMode::Mask { cutoff } => cutoff,
        _ => 0.0,
    }
}

fn sanitize_alpha_cutoff(alpha: AlphaMode) -> AlphaMode {
    let AlphaMode::Mask { cutoff } = alpha else {
        return alpha;
    };
    if (0.0..=1.0).contains(&cutoff) {
        return alpha;
    }
    static WARN: std::sync::Once = std::sync::Once::new();
    WARN.call_once(|| {
        nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
            severity: nara_core::DiagnosticSeverity::Warning,
            code: Some("render2d.alpha-cutoff".into()),
            message: format!("Clamping out-of-range alpha mask cutoff {cutoff} to [0, 1]"),
            location: None,
        });
    });
    AlphaMode::Mask {
        cutoff: if cutoff.is_nan() {
            0.5
        } else {
            cutoff.clamp(0.0, 1.0)
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    target: DrawTarget,
    alpha: PipelineAlpha,
    projection: Projection,
    normal_mapped: bool,
    flat_lit: bool,
    stencil: Option<wgpu::TextureFormat>,
    premultiplied_texture: bool,
    clip_masked: bool,
    lighting_tier: LightingTier,
    sample_count: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct CustomPipelineKey<A = AlphaMode> {
    draw: DrawPipelineKey<A>,
    shader: [u8; 32],
    bindings: [u8; 32],
}

type CustomPsoKey = CustomPipelineKey<PipelineAlpha>;

impl CustomPipelineKey {
    fn physical(self) -> CustomPsoKey {
        let draw = self.draw;
        CustomPipelineKey {
            draw: DrawPipelineKey {
                format: draw.format,
                mixed: draw.mixed,
                preserve_additive_alpha: draw.preserve_additive_alpha,
                alpha: draw.alpha.into(),
                projection: draw.projection,
                mesh_displacement: draw.mesh_displacement,
                normal_mapped: draw.normal_mapped,
                flat_lit: draw.flat_lit,
                stencil: draw.stencil,
                premultiplied_texture: draw.premultiplied_texture,
                clip_masked: draw.clip_masked,
                lighting_tier: draw.lighting_tier,
                sample_count: draw.sample_count,
            },
            shader: self.shader,
            bindings: self.bindings,
        }
    }

    pub(super) fn new(draw: DrawPipelineKey, material: &Material2dGeneration) -> Self {
        Self {
            draw: DrawPipelineKey {
                premultiplied_texture: false,
                ..draw
            },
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

impl DrawPipelines {
    fn cached(
        color: DrawTarget,
        coverage: Option<DrawTarget>,
        mut get: impl FnMut(DrawTarget) -> Option<wgpu::RenderPipeline>,
    ) -> Option<Self> {
        Some(Self {
            color: get(color)?,
            coverage: match coverage {
                Some(target) => Some(get(target)?),
                None => None,
            },
        })
    }
}

#[derive(Clone)]
pub(super) struct CustomPipelines {
    pub(super) draw: DrawPipelines,
    pub(super) layout: wgpu::BindGroupLayout,
}

struct CustomPipelineEntry {
    validation: ValidationState<CustomPipelines>,
    reported: FailureReports,
}

#[derive(Default)]
struct FailureReports {
    resident: FrameCache<(GpuEpoch, AlphaMode), (), 0, MAX_CACHED_PIPELINES>,
    overflow: VecDeque<(GpuEpoch, AlphaMode)>,
    overflow_frame: u64,
}

impl FailureReports {
    fn first(&mut self, raster: (GpuEpoch, AlphaMode), frame: u64) -> bool {
        if self.resident.get_mut(&raster, frame).is_some() {
            return false;
        }
        if self.resident.has_room(frame) {
            self.resident.insert(raster, (), frame);
            return true;
        }
        // Keep one diagnostic queue's worth of recent overflow rasters only for
        // this submission. Re-admission replaces the whole failed entry.
        if self.overflow_frame != frame {
            self.overflow.clear();
            self.overflow_frame = frame;
        }
        if self.overflow.contains(&raster) {
            return false;
        }
        if self.overflow.len() == super::promotion::MAX_DIAGNOSTICS {
            self.overflow.pop_front();
        }
        self.overflow.push_back(raster);
        true
    }
}

// Admission limits retention only. Every key in a submission has one shared PSO.
struct PipelineTable<K, V> {
    resident: FrameCache<K, V, 64, MAX_CACHED_PIPELINES>,
    overflow: HashMap<K, V>,
}

impl<K, V> Default for PipelineTable<K, V> {
    fn default() -> Self {
        Self {
            resident: FrameCache::default(),
            overflow: HashMap::new(),
        }
    }
}

impl<K: Eq + std::hash::Hash, V> PipelineTable<K, V> {
    fn get_mut(&mut self, key: &K, frame: u64) -> Option<&mut V> {
        self.resident
            .get_mut(key, frame)
            .or_else(|| self.overflow.get_mut(key))
    }

    fn insert(&mut self, key: K, value: V, frame: u64) {
        if self.resident.has_room(frame) {
            self.resident.insert(key, value, frame);
        } else {
            self.overflow.insert(key, value);
        }
    }
}

#[derive(Default)]
pub(super) struct Pipelines {
    pub(super) view_layout: Option<wgpu::BindGroupLayout>,
    pub(super) multi_mesh_layout: Option<wgpu::BindGroupLayout>,
    normal_layout: [Option<wgpu::BindGroupLayout>; 2],
    pub(super) particle_view_layout: Option<wgpu::BindGroupLayout>,
    particle_draw_layout: Option<wgpu::BindGroupLayout>,
    dynamic_mask_layout: Option<wgpu::BindGroupLayout>,
    skin_layout: [Option<wgpu::BindGroupLayout>; 2],
    tile_vertex: [Option<wgpu::ShaderModule>; 2],
    trail_vertex: Option<wgpu::ShaderModule>,
    mesh_vertex: [Option<wgpu::ShaderModule>; 2],
    skin_vertex: [Option<wgpu::ShaderModule>; 2],
    particle_shader: Option<wgpu::ShaderModule>,
    multi_mesh_vertex: [Option<wgpu::ShaderModule>; 2],
    dynamic_shader: [Option<wgpu::ShaderModule>; 10],
    stock_shader: Option<wgpu::ShaderModule>,
    normal_shader: [Option<wgpu::ShaderModule>; 2],
    mesh_normal_shader: [Option<wgpu::ShaderModule>; 2],
    forward_shader: [Option<wgpu::ShaderModule>; 2],
    stock: PipelineTable<PipelineKey, wgpu::RenderPipeline>,
    custom: PipelineTable<CustomPsoKey, CustomPipelineEntry>,
    // Keep a small working set above the residency ceiling for this GPU epoch.
    validated_overflow: FrameCache<CustomPsoKey, CustomPipelineEntry, 0, 16>,
    // Native reload jobs and browser error scopes must survive a change in
    // submission order. Only pending work lives here, never a validated PSO.
    validating: HashMap<CustomPsoKey, (ValidationState<CustomPipelines>, u64)>,
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) next_custom_shader: Option<&'static str>,
}

impl Pipelines {
    pub(super) fn prune(&mut self, frame: u64) {
        self.finish_submission();
        self.stock.resident.prune(frame, 3);
        self.custom.resident.prune(frame, 3);
        self.validated_overflow.prune(frame, 1);
        self.validating
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 1);
    }

    pub(super) fn finish_submission(&mut self) {
        self.stock.overflow.clear();
        self.custom.overflow.clear();
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn counts(&self) -> [usize; 4] {
        [
            self.stock.resident.len(),
            self.stock.overflow.len(),
            self.custom.resident.len(),
            self.custom.overflow.len() + self.validated_overflow.len(),
        ]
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
        let custom = CustomPipelineKey::new(draw, material);
        let draw = custom.draw;
        let key = custom.physical();
        if self.custom_entry(&key, frame).is_some() {
            return;
        }

        if let Some((_, used)) = self.validating.get_mut(&key) {
            *used = frame;
            return;
        }
        let device = gpu.device();
        let validation = if let Err(error) = draw.admit(gpu, Some(material.declaration())) {
            ValidationState::Ready(Err(error))
        } else {
            #[cfg(all(test, not(target_family = "wasm")))]
            let test_shader = self.next_custom_shader.take();
            let mesh_source = match mesh_material_source(draw, material) {
                Ok(source) => source,
                Err(error) => {
                    self.admit(key, ValidationState::Ready(Err(error)), frame);
                    return;
                }
            };
            let normal = self.surface_layout(device, draw.lighting_tier);
            let (view, vertex) = self.stock_inputs(device, draw, true);
            let (view, vertex) = (view.cloned(), vertex.cloned());
            let texture = texture_layout.clone();
            let material = material.clone();
            let pipeline_cache = gpu.pipeline_cache().cloned();
            let create = move |device: &wgpu::Device| {
                let source = mesh_source.as_deref().unwrap_or_else(|| {
                    if draw.normal_mapped {
                        material.shader().normal_shader_source()
                    } else if draw.flat_lit {
                        material.shader().forward_shader_source()
                    } else {
                        material.shader().source()
                    }
                });
                #[cfg(all(test, not(target_family = "wasm")))]
                let source = test_shader.unwrap_or(source);
                let shader = create_shader(device, "nara_material_2d", source);
                let layout =
                    material_layout(device, material.declaration(), draw.mesh_displacement);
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
                        pipeline_cache.as_ref(),
                        draw.key(target),
                        &pipeline_layout,
                        &shader,
                        vertex.as_ref().filter(|_| !draw.mesh_displacement),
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
            // A native queued replacement yields its first frame. Transient entries
            // must finish validation during planning before the table is cleared.
            let validation = if self.custom.resident.has_room(frame) && replaces_active() {
                let device = device.clone();
                let Some(validation) = ValidationState::queue(
                    frame,
                    gpu.callbacks().redraw_waker().as_ref(),
                    move || validate_custom_pipeline(&device, || create(&device)),
                ) else {
                    return;
                };
                validation
            } else {
                ValidationState::start(device, || Ok(create(device)))
            };
            #[cfg(target_family = "wasm")]
            let validation = {
                let _ = replaces_active;
                ValidationState::start(device, || Ok(create(device)))
            };
            validation
        };
        if matches!(validation, ValidationState::Ready(_)) {
            self.admit(key, validation, frame);
        } else {
            self.validating.insert(key, (validation, frame));
        }
    }

    fn admit(
        &mut self,
        key: CustomPsoKey,
        validation: ValidationState<CustomPipelines>,
        frame: u64,
    ) {
        let entry = CustomPipelineEntry {
            validation,
            reported: FailureReports::default(),
        };
        if matches!(entry.validation, ValidationState::Ready(Ok(_)))
            && !self.custom.resident.has_room(frame)
            && self.validated_overflow.has_room(frame)
        {
            self.validated_overflow.insert(key, entry, frame);
        } else {
            self.custom.insert(key, entry, frame);
        }
    }

    fn custom_entry(&mut self, key: &CustomPsoKey, frame: u64) -> Option<&mut CustomPipelineEntry> {
        self.custom
            .get_mut(key, frame)
            .or_else(|| self.validated_overflow.get_mut(key, frame))
    }

    pub(super) fn touch_custom(
        &mut self,
        draw: DrawPipelineKey,
        material: &Material2dGeneration,
        frame: u64,
    ) {
        let key = CustomPipelineKey::new(draw, material).physical();
        let _ = self.custom_entry(&key, frame);
    }

    pub(super) fn custom(
        &mut self,
        draw: DrawPipelineKey,
        material: &Material2dGeneration,
        frame: u64,
        epoch: GpuEpoch,
        waker: Option<&Waker>,
        required: bool,
    ) -> Result<Option<&CustomPipelines>, &WgpuRenderError> {
        let key = CustomPipelineKey::new(draw, material).physical();
        if let std::collections::hash_map::Entry::Occupied(mut job) = self.validating.entry(key) {
            if job.get_mut().0.poll(frame, waker).is_pending() {
                return Ok(None);
            }
            let (validation, _) = job.remove();
            self.admit(key, validation, frame);
        }
        let Some(entry) = self.custom_entry(&key, frame) else {
            // A full compiler queue can be retried on the next frame.
            if let Some(waker) = waker {
                waker.wake_by_ref();
            }
            return Ok(None);
        };
        match entry.validation.poll(frame, waker) {
            Poll::Ready(Ok(pipelines)) => Ok(Some(pipelines)),
            Poll::Ready(Err(error)) if required => Err(error),
            Poll::Ready(Err(error)) => {
                // A shared failed compilation still belongs to distinct material rasters.
                if entry.reported.first((epoch, draw.alpha), frame) {
                    Err(error)
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    pub(super) fn stock(
        &mut self,
        gpu: &GpuContext,
        texture_layout: &wgpu::BindGroupLayout,
        draw: DrawPipelineKey,
        frame: u64,
    ) -> Result<DrawPipelines, WgpuRenderError> {
        let device = gpu.device();
        let cache = gpu.pipeline_cache();
        let (color, coverage) = draw.targets();
        let cached = |target| self.stock.get_mut(&draw.key(target), frame).cloned();
        if let Some(pipelines) = DrawPipelines::cached(color, coverage, cached) {
            return Ok(pipelines);
        }
        draw.admit(gpu, None)?;
        let raster = draw.lighting_tier == LightingTier::Raster;
        let tier = usize::from(raster);
        let shader = if matches!(draw.projection, Projection::Dynamic(_)) {
            let (index, source): (usize, fn() -> &'static str) =
                match (draw.clip_masked, draw.normal_mapped, draw.flat_lit, raster) {
                    (false, true, _, true) => (0, builtin::DYNAMIC_NORMAL_RASTER),
                    (false, true, _, false) => (1, builtin::DYNAMIC_NORMAL),
                    (false, _, true, true) => (2, builtin::DYNAMIC_FORWARD_RASTER),
                    (false, _, true, false) => (3, builtin::DYNAMIC_FORWARD),
                    (false, ..) => (4, builtin::DYNAMIC_FLAT),
                    (true, true, _, true) => (5, builtin::DYNAMIC_MASKED_NORMAL_RASTER),
                    (true, true, _, false) => (6, builtin::DYNAMIC_MASKED_NORMAL),
                    (true, _, true, true) => (7, builtin::DYNAMIC_MASKED_FORWARD_RASTER),
                    (true, _, true, false) => (8, builtin::DYNAMIC_MASKED_FORWARD),
                    (true, ..) => (9, builtin::DYNAMIC_MASKED_FLAT),
                };
            self.dynamic_shader[index]
                .get_or_insert_with(|| create_shader(device, "nara_dynamic_mesh2d", source()))
        } else if draw.projection == Projection::Particles {
            self.particle_shader.get_or_insert_with(|| {
                create_shader(device, "nara_gpu_particles_2d_draw", GPU_PARTICLES_2D())
            })
        } else if draw.normal_mapped {
            if draw.projection.is_mesh() {
                self.mesh_normal_shader[tier].get_or_insert_with(|| {
                    let source = if raster {
                        builtin::SPRITE_QUAD_SKIN_NORMAL_RASTER()
                    } else {
                        SPRITE_QUAD_SKIN_NORMAL()
                    };
                    create_shader(device, "nara_mesh_2d_normal", source)
                })
            } else {
                self.normal_shader[tier].get_or_insert_with(|| {
                    let source = if raster {
                        builtin::SPRITE_QUAD_NORMAL_RASTER()
                    } else {
                        SPRITE_QUAD_NORMAL()
                    };
                    create_shader(device, "nara_sprite_normal", source)
                })
            }
        } else if draw.flat_lit {
            self.forward_shader[tier].get_or_insert_with(|| {
                let source = if raster {
                    builtin::SPRITE_QUAD_FORWARD_RASTER()
                } else {
                    SPRITE_QUAD_FORWARD()
                };
                create_shader(device, "nara_sprite_forward", source)
            })
        } else {
            self.stock_shader
                .get_or_insert_with(|| create_shader(device, "nara_sprite_tile", SPRITE_QUAD()))
        }
        .clone();
        let normal = self.surface_layout(device, draw.lighting_tier);
        let extra = if draw.projection == Projection::Particles {
            Some(self.particle_draw_layout(device).clone())
        } else if matches!(draw.projection, Projection::Dynamic(_)) && draw.clip_masked {
            Some(self.dynamic_mask_layout(device).clone())
        } else {
            None
        };
        let (view, vertex) = self.stock_inputs(device, draw, false);
        let (view, vertex) = (view.cloned(), vertex.cloned());
        let entries = &mut self.stock;
        let mut get = |target| {
            let key = draw.key(target);
            if let Some(pipeline) = entries.get_mut(&key, frame) {
                return pipeline.clone();
            }
            let layout = create_layout(
                device,
                draw.projection,
                texture_layout,
                extra.as_ref(),
                view.as_ref(),
                normal.as_ref(),
            );
            let pipeline = create_pipeline(device, cache, key, &layout, &shader, vertex.as_ref());
            entries.insert(key, pipeline.clone(), frame);
            pipeline
        };
        Ok(DrawPipelines {
            color: get(color),
            coverage: coverage.map(get),
        })
    }

    pub(super) fn surface_layout(
        &mut self,
        device: &wgpu::Device,
        tier: LightingTier,
    ) -> Option<wgpu::BindGroupLayout> {
        (tier != LightingTier::Unlit).then(|| {
            self.normal_layout[usize::from(tier == LightingTier::Raster)]
                .get_or_insert_with(|| super::super::lighting::normal_lighting_layout(device, tier))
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
        let view_layout = if projection.needs_view_uniform(custom) {
            let slot = match projection {
                Projection::SkinnedMesh => &mut self.skin_layout[usize::from(custom)],
                Projection::Particles => &mut self.particle_view_layout,
                Projection::MultiMesh => &mut self.multi_mesh_layout,
                _ => &mut self.view_layout,
            };
            Some(&*slot.get_or_insert_with(|| {
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara.2d.draw_view"),
                    entries: &projection.view_entries(custom),
                })
            }))
        } else {
            None
        };
        // Each native scene selects one tile vertex module for its device.
        let vertex = match projection {
            Projection::Dynamic(_) | Projection::Clip | Projection::Particles => None,
            Projection::Trail => Some(&*self.trail_vertex.get_or_insert_with(|| {
                create_shader(device, "nara_trail_vertex", TRAIL_VERTEX_2D())
            })),
            Projection::Mesh => Some(
                &*self.mesh_vertex[usize::from(draw.normal_mapped)].get_or_insert_with(|| {
                    let source = if draw.normal_mapped {
                        builtin::MESH_NORMAL_VERTEX_2D()
                    } else {
                        MESH_VERTEX_2D()
                    };
                    create_shader(device, "nara_mesh2d_vertex", source)
                }),
            ),
            Projection::SkinnedMesh => Some(
                &*self.skin_vertex[usize::from(draw.normal_mapped)].get_or_insert_with(|| {
                    let source = if draw.normal_mapped {
                        SKIN_NORMAL_VERTEX_2D()
                    } else {
                        SKIN_VERTEX_2D()
                    };
                    create_shader(device, "nara_skin_2d_vertex", source)
                }),
            ),
            Projection::MultiMesh => Some(
                &*self.multi_mesh_vertex[usize::from(draw.normal_mapped)].get_or_insert_with(
                    || {
                        let source = if draw.normal_mapped {
                            MULTI_MESH_NORMAL_VERTEX()
                        } else {
                            MULTI_MESH_VERTEX()
                        };
                        create_shader(device, "nara_multi_mesh_2d_vertex", source)
                    },
                ),
            ),
            Projection::TileImmediate | Projection::TileUniform => Some(
                &*self.tile_vertex[usize::from(draw.normal_mapped)].get_or_insert_with(|| {
                    create_tile_vertex(device, projection, draw.normal_mapped)
                }),
            ),
        };
        (view_layout, vertex)
    }

    pub(super) fn skin_layout(
        &mut self,
        device: &wgpu::Device,
        custom: bool,
    ) -> &wgpu::BindGroupLayout {
        self.skin_layout[usize::from(custom)]
            .get_or_insert_with(|| super::skin::layout(device, custom))
    }

    pub(super) fn particle_draw_layout(&mut self, device: &wgpu::Device) -> &wgpu::BindGroupLayout {
        self.particle_draw_layout
            .get_or_insert_with(|| super::particles::draw_layout(device))
    }

    pub(super) fn dynamic_mask_layout(&mut self, device: &wgpu::Device) -> &wgpu::BindGroupLayout {
        self.dynamic_mask_layout.get_or_insert_with(|| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara.2d.dynamic_mask"),
                entries: &super::textures::dynamic_mask_entries(),
            })
        })
    }
}

fn mesh_material_source(
    draw: DrawPipelineKey,
    material: &Material2dGeneration,
) -> Result<Option<String>, WgpuRenderError> {
    let skinned = draw.projection == Projection::SkinnedMesh;
    let raster = draw.lighting_tier == LightingTier::Raster;
    let base = if draw.mesh_displacement {
        match (skinned, draw.normal_mapped, draw.flat_lit, raster) {
            (true, true, _, true) => builtin::SKIN_DISPLACED_NORMAL_RASTER_MATERIAL(),
            (true, true, _, false) => builtin::SKIN_DISPLACED_NORMAL_MATERIAL(),
            (true, _, true, true) => builtin::SKIN_DISPLACED_FORWARD_RASTER_MATERIAL(),
            (true, _, true, false) => builtin::SKIN_DISPLACED_FORWARD_MATERIAL(),
            (true, ..) => builtin::SKIN_DISPLACED_MATERIAL(),
            (false, true, _, true) => builtin::MESH_DISPLACED_NORMAL_RASTER_MATERIAL(),
            (false, true, _, false) => builtin::MESH_DISPLACED_NORMAL_MATERIAL(),
            (false, _, true, true) => builtin::MESH_DISPLACED_FORWARD_RASTER_MATERIAL(),
            (false, _, true, false) => builtin::MESH_DISPLACED_FORWARD_MATERIAL(),
            (false, ..) => builtin::MESH_DISPLACED_MATERIAL(),
        }
    } else {
        match (
            draw.projection.is_mesh(),
            draw.normal_mapped,
            draw.flat_lit,
            raster,
        ) {
            (true, true, _, true) => builtin::SPRITE_QUAD_SKIN_NORMAL_RASTER_MATERIAL(),
            (true, true, _, false) => builtin::SPRITE_QUAD_SKIN_NORMAL_MATERIAL(),
            (false, true, _, true) => builtin::SPRITE_QUAD_NORMAL_RASTER_MATERIAL(),
            (_, _, true, true) => builtin::SPRITE_QUAD_FORWARD_RASTER_MATERIAL(),
            _ => return Ok(None),
        }
    };
    material
        .shader()
        .mesh_source(base, material.declaration())
        .map(Some)
        .map_err(|error| WgpuRenderError::Validation(error.to_string()))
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
    let groups = validation::group_count(
        material_layout.is_some(),
        view_layout.is_some(),
        normal_layout.is_some(),
    );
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

pub(super) use raster::CutoffMode;

fn create_tile_vertex(
    device: &wgpu::Device,
    projection: Projection,
    normal: bool,
) -> wgpu::ShaderModule {
    let source = match (projection == Projection::TileImmediate, normal) {
        (true, true) => builtin::TILE_NORMAL_VERTEX_IMMEDIATE(),
        (false, true) => builtin::TILE_NORMAL_VERTEX_UNIFORM(),
        (true, false) => TILE_VERTEX_IMMEDIATE(),
        (false, false) => TILE_VERTEX_UNIFORM(),
    };
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_tile_vertex"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

fn material_layout(
    device: &wgpu::Device,
    declaration: &Material2dDeclaration,
    mesh_displacement: bool,
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_material_2d"),
        entries: &material_entries(declaration, mesh_displacement),
    })
}

fn material_entries(
    declaration: &Material2dDeclaration,
    mesh_displacement: bool,
) -> Vec<wgpu::BindGroupLayoutEntry> {
    let visibility = if mesh_displacement {
        wgpu::ShaderStages::VERTEX_FRAGMENT
    } else {
        wgpu::ShaderStages::FRAGMENT
    };
    let mut entries = vec![uniform_layout_entry(
        u64::from(declaration.parameters().byte_size().max(4)),
        visibility,
        false,
    )];
    entries.extend(declaration.textures().iter().map(|texture| {
        LayoutEntries(visibility).at(texture.binding(), texture_layout_entry(0).ty)
    }));
    entries
}

pub(super) fn uniform_layout_entry(
    size: u64,
    visibility: wgpu::ShaderStages,
    has_dynamic_offset: bool,
) -> wgpu::BindGroupLayoutEntry {
    LayoutEntries(visibility).at(
        0,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset,
            min_binding_size: wgpu::BufferSize::new(size),
        },
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/sprite_tile/pipeline_cutoff.rs"]
mod cutoff_tests;

#[cfg(test)]
mod budgets;
