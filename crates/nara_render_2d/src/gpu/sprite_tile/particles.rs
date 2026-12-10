use std::{cell::RefCell, collections::HashMap, future::Future, rc::Rc, sync::Arc};

use bytemuck::{Pod, Zeroable};
use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, NonSendMut, Query, World};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, ViewMapping2d,
    gpu::{ComputeShader, GpuContext, GpuEpoch, RenderPassContext, WgpuRenderError},
    image::PreparedImageSnapshot,
    runtime_integration::RenderExtractSet,
};
use nara_render_data::{GpuParticleEmitter2d, RenderLayers};
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use crate::{
    material::SamplerDescriptor,
    sprite_render::{SPRITE_RENDER_PLUGIN_ID, subtrees::SubtreeAssets},
};

use super::{
    Draw, DrawGeometry, DrawPipelineKey, DrawSource, NativeScene, Projection, ViewLighting,
};
use compute::{EmitterGpu, LABEL, SimulationParams, nonnegative};

mod compute;

/// Live playback state installed with `SpriteRenderPlugin` on each GPU emitter.
#[derive(Default, Component)]
pub struct GpuParticleEmitterState2d(Arc<()>);

impl GpuParticleEmitterState2d {
    /// Discards the active particles and restarts the seeded stream on the next running step.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    crate::register_resetting_state::<GpuParticleEmitter2d, GpuParticleEmitterState2d>(
        app,
        SPRITE_RENDER_PLUGIN_ID,
    )?;
    app.world_mut()?.init_non_send::<PreparedParticles>();
    app.add_systems(
        CoreStage::Extract,
        prepare_emitters.after(RenderExtractSet::Views),
    )?;
    Ok(())
}

#[derive(Default)]
pub(super) struct PreparedParticles {
    requested: RefCell<Option<GpuContext>>,
    current: Option<DeviceParticles>,
    pub(super) emitters: Vec<ExtractedEmitter>,
    pub(super) error: Option<WgpuRenderError>,
}

impl PreparedParticles {
    pub(super) fn request_device(world: &World, gpu: &GpuContext) {
        if let Some(prepared) = world.get_non_send::<Self>() {
            let mut requested = prepared.requested.borrow_mut();
            if requested
                .as_ref()
                .is_none_or(|current| current.epoch() != gpu.epoch())
            {
                *requested = Some(gpu.clone());
            }
        }
    }

    pub(super) fn for_device(world: &World, epoch: GpuEpoch) -> Option<&Self> {
        world.get_non_send::<Self>().filter(|prepared| {
            prepared
                .current
                .as_ref()
                .is_some_and(|current| current.epoch == epoch)
        })
    }
}

struct DeviceParticles {
    epoch: GpuEpoch,
    shaders: Job<Rc<[ComputeShader; 3]>>,
    residents: HashMap<Entity, EmitterSlot>,
}

struct EmitterSlot {
    reset: Arc<()>,
    capacity: u32,
    seed: u32,
    local_space: bool,
    ready: Job<Rc<EmitterGpu>>,
}

impl EmitterSlot {
    fn matches(&self, value: &GpuParticleEmitter2d, state: &GpuParticleEmitterState2d) -> bool {
        Arc::ptr_eq(&self.reset, &state.0)
            && self.capacity == value.capacity()
            && self.seed == value.seed
            && self.local_space == value.local_space
    }
}

#[derive(Clone)]
pub(super) struct ExtractedEmitter {
    pub(super) entity: Entity,
    pub(super) settings: GpuParticleEmitter2d,
    pub(super) affine: Affine2,
    pub(super) z: f32,
    pub(super) layers: RenderLayers,
    /// None while hidden, clipped by an invalid region, or waiting for a texture.
    pub(super) image: Option<Option<PreparedImageSnapshot>>,
    gpu: Rc<EmitterGpu>,
}

type Emitters<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static GpuParticleEmitter2d,
        &'static GpuParticleEmitterState2d,
        &'static GlobalTransform2d,
        Option<&'static RenderLayers>,
        Option<&'static InheritedVisibility>,
    ),
>;

fn prepare_emitters(
    mut prepared: NonSendMut<PreparedParticles>,
    emitters: Emitters,
    assets: SubtreeAssets,
) {
    let prepared = &mut *prepared;
    prepared.emitters.clear();
    prepared.error = None;
    let Some(gpu) = prepared
        .requested
        .get_mut()
        .as_ref()
        .filter(|gpu| !gpu.is_lost())
    else {
        prepared.current = None;
        return;
    };
    if prepared
        .current
        .as_ref()
        .is_some_and(|current| current.epoch != gpu.epoch())
    {
        prepared.current = None;
    }
    if let Some(current) = &mut prepared.current {
        current.residents.retain(|&entity, slot| {
            emitters
                .get(entity)
                .is_ok_and(|(_, value, state, ..)| slot.matches(value, state))
        });
    }
    if emitters.is_empty() {
        return;
    }

    // ComputeGraph creates resources under its own GPU boundary. This system runs outside the
    // renderer's submission boundary, and polls browser validation futures on the owner thread.
    let current = prepared.current.get_or_insert_with(|| DeviceParticles {
        epoch: gpu.epoch(),
        shaders: Job::new(compute::compile(gpu.clone())),
        residents: HashMap::new(),
    });
    let shaders = match current.shaders.poll(gpu) {
        Some(Ok(shaders)) => shaders,
        Some(Err(WgpuRenderError::GpuBoundaryBusy)) => {
            prepared.current = None;
            return;
        }
        Some(Err(error)) => {
            prepared.error = Some(error.clone());
            return;
        }
        None => return,
    };
    for (entity, value, state, global, layers, visibility) in &emitters {
        let capacity = value.capacity();
        let affine = global.affine();
        if capacity == 0 || !affine.is_finite() {
            continue;
        }
        let slot = current
            .residents
            .entry(entity)
            .or_insert_with(|| EmitterSlot {
                reset: Arc::clone(&state.0),
                capacity,
                seed: value.seed,
                local_space: value.local_space,
                ready: Job::new(EmitterGpu::create(
                    gpu.clone(),
                    Rc::clone(shaders),
                    capacity,
                )),
            });
        let ready = match slot.ready.poll(gpu) {
            Some(Ok(ready)) => Rc::clone(ready),
            Some(Err(WgpuRenderError::GpuBoundaryBusy)) => {
                current.residents.remove(&entity);
                continue;
            }
            Some(Err(error)) => {
                prepared.error = Some(error.clone());
                continue;
            }
            None => continue,
        };
        let z = global.z() + value.z_order;
        let image = (visibility.is_none_or(|visibility| visibility.get())
            && z.is_finite()
            && value.uv_rect.is_valid_uv())
        .then(|| assets.image(value.texture_handle, value.texture))
        .flatten();
        prepared.emitters.push(ExtractedEmitter {
            entity,
            settings: *value,
            affine,
            z,
            layers: layers.copied().unwrap_or_else(|| value.layers.into()),
            image,
            gpu: ready,
        });
    }
}

enum Job<T> {
    Ready(Result<T, WgpuRenderError>),
    Pending(std::pin::Pin<Box<dyn Future<Output = Result<T, WgpuRenderError>>>>),
}

impl<T> Job<T> {
    fn new(future: impl Future<Output = Result<T, WgpuRenderError>> + 'static) -> Self {
        Self::Pending(Box::pin(future))
    }

    fn poll(&mut self, gpu: &GpuContext) -> Option<Result<&T, &WgpuRenderError>> {
        if let Self::Pending(pending) = self {
            use std::task::{Context, Poll, Waker};
            let waker = gpu.callbacks().redraw_waker();
            let mut context = Context::from_waker(waker.as_ref().unwrap_or(Waker::noop()));
            if let Poll::Ready(result) = pending.as_mut().poll(&mut context) {
                *self = Self::Ready(result);
            }
        }
        match self {
            Self::Ready(result) => Some(result.as_ref()),
            Self::Pending(_) => None,
        }
    }
}

#[derive(Default)]
pub(super) struct SimulationFrame {
    target: Option<(RenderTarget, RenderPresentationStamp)>,
    advanced: Vec<(Rc<EmitterGpu>, u64)>,
}

impl SimulationFrame {
    pub(super) fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        emitters: &[ExtractedEmitter],
        time: VirtualTime,
    ) -> Result<(), WgpuRenderError> {
        let dt = time.delta_seconds();
        if self.target.is_some() || dt == 0.0 {
            return Ok(());
        }
        let gpu = ctx.gpu_context();
        for emitter in emitters {
            let resident = &emitter.gpu;
            if !emitter.settings.playing
                || resident
                    .last_step
                    .get()
                    .is_some_and(|last| last >= time.frame)
            {
                continue;
            }
            let params = SimulationParams::new(emitter.settings, emitter.affine, dt);
            ctx.write_buffer(resident.params.buffer(), 0, bytemuck::bytes_of(&params));
            resident.graph.record_into(gpu, ctx.encoder)?;
            self.advanced.push((Rc::clone(resident), time.frame));
        }
        self.target = Some(super::pick_key(ctx.frame));
        Ok(())
    }

    pub(super) fn discard_target(&mut self, frame: &RenderFramePacket) {
        if self.target == Some(super::pick_key(frame)) {
            self.finish(false);
        }
    }

    pub(super) fn finish(&mut self, submitted: bool) {
        for (resident, frame) in self.advanced.drain(..) {
            if submitted {
                resident.last_step.set(Some(frame));
            }
        }
        self.target = None;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ParticleViewUniform {
    clip_axes: [f32; 4],
    clip_origin_sizes: [f32; 4],
    start_color: [f32; 4],
    end_color: [f32; 4],
    uv_rect: [f32; 4],
}

impl ParticleViewUniform {
    pub(super) fn project(
        emitter: &ExtractedEmitter,
        mapping: ViewMapping2d,
        shift: Vec2,
    ) -> Option<Self> {
        let settings = emitter.settings;
        let affine = if settings.local_space {
            emitter.affine
        } else {
            Affine2::IDENTITY
        };
        let x = mapping.world_vector_to_clip(affine.matrix2.x_axis);
        let y = mapping.world_vector_to_clip(affine.matrix2.y_axis);
        let origin = mapping.world_to_clip(affine.translation + shift);
        if !x.is_finite() || !y.is_finite() || !origin.is_finite() {
            return None;
        }
        let rgba = |color: Color| {
            [color.r, color.g, color.b, color.a].map(|value| nonnegative(value).min(65_504.0))
        };
        let uv = settings.uv_rect;
        Some(Self {
            clip_axes: [x.x, x.y, y.x, y.y],
            clip_origin_sizes: [
                origin.x,
                origin.y,
                nonnegative(settings.start_size),
                nonnegative(settings.end_size),
            ],
            start_color: rgba(settings.start_color),
            end_color: rgba(settings.end_color),
            uv_rect: [uv.min.x, uv.min.y, uv.size.x, uv.size.y],
        })
    }
}

pub(super) fn draw_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let entries = [0, 1].map(|binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    });
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(LABEL),
        entries: &entries,
    })
}

impl NativeScene {
    pub(super) fn prepare_particles(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        emitter: &ExtractedEmitter,
        lighting: &ViewLighting,
        (uniform, offset): (&wgpu::Buffer, u32),
        index: usize,
    ) -> Result<Draw, WgpuRenderError> {
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(ctx.target.format),
            emitter.settings.alpha_mode,
            Projection::Particles,
            true,
        );
        key.stencil = lighting.stencil;
        let pipelines = self
            .pipelines
            .stock(ctx.device, &self.textures.layout, key, self.frame)?;
        let texture = self.textures.bind(
            ctx,
            emitter.image.as_ref().and_then(Option::as_ref),
            SamplerDescriptor::LINEAR_CLAMP,
            self.frame,
        )?;
        let binding = emitter
            .gpu
            .draw_binding(ctx.device, self.pipelines.particle_draw_layout(ctx.device));
        let (view_binding, created) =
            self.multi_mesh_uniforms.bind_counted(
                ctx.device,
                self.pipelines.particle_view_layout.as_ref().ok_or(
                    WgpuRenderError::InvalidTarget("missing 2D particle view layout"),
                )?,
                wgpu::BufferBinding {
                    buffer: uniform,
                    offset: 0,
                    size: wgpu::BufferSize::new(size_of::<ParticleViewUniform>() as u64),
                },
                Vec::new(),
                self.frame,
            );
        if created {
            ctx.record_geometry_bind_group_creation();
        }
        Ok(Draw {
            source: DrawSource::Aux(index),
            pipeline: pipelines.color,
            coverage_pipeline: pipelines.coverage,
            projection: Projection::Particles,
            unlit: true,
            geometry: DrawGeometry::Indirect {
                args: emitter.gpu.indirect.buffer().clone(),
                binding,
            },
            // The indirect instance count is GPU-owned.
            instances: 0..0,
            texture,
            material: None,
            normal_map: None,
            normal_binding: None,
            view_binding: Some(view_binding),
            view_uniform_offset: Some(offset),
            immediates: None,
        })
    }
}
