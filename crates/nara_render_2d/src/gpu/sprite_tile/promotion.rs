use std::{
    borrow::Cow,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};
#[cfg(any(target_family = "wasm", test))]
use std::{future::Future, pin::Pin, task::Context};

use nara_ecs::{Entity, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, RenderViewId,
    gpu::{GpuEpoch, RenderPassContext, WgpuRenderError},
};
#[cfg(not(target_family = "wasm"))]
use nara_render_core::{gpu::validate_custom_pipeline, shader::NativePipelineJob};

use crate::{
    material::{Material2dBinding, Material2dGeneration},
    sprite_render::batching::{PreparedMaterial2d, SpriteBatch, SpriteBatchKind, SpriteBatches},
};

use super::{
    NativeScene, ViewLighting,
    pipeline::{CustomPipelines, DrawPipelineKey, validate_capture},
    textures::SpriteTextureCache,
};

#[cfg(any(target_family = "wasm", test))]
type Validation = Pin<Box<dyn Future<Output = Result<(), WgpuRenderError>>>>;

pub(super) enum ValidationState<T> {
    Ready(Result<T, WgpuRenderError>),
    #[cfg(any(target_family = "wasm", test))]
    Pending(T, Validation),
    #[cfg(not(target_family = "wasm"))]
    Compiling {
        job: NativePipelineJob<T>,
        polled_at: u64,
    },
}

impl<T: Clone> ValidationState<T> {
    pub(super) fn start(device: &wgpu::Device, create: impl FnOnce() -> T) -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Ready(validate_custom_pipeline(device, create))
        }
        #[cfg(target_family = "wasm")]
        {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let candidate = create();
            let validation = scope.pop();
            Self::Pending(
                candidate,
                Box::pin(async move {
                    validation.await.map_or(Ok(()), |error| {
                        Err(WgpuRenderError::Validation(error.to_string()))
                    })
                }),
            )
        }
    }

    pub(super) fn poll(
        &mut self,
        frame: u64,
        waker: Option<&Waker>,
    ) -> Poll<Result<&T, &WgpuRenderError>> {
        #[cfg(any(target_family = "wasm", test))]
        if let Self::Pending(candidate, validation) = self {
            let mut context = Context::from_waker(waker.unwrap_or_else(|| Waker::noop()));
            if let Poll::Ready(result) = validation.as_mut().poll(&mut context) {
                *self = Self::Ready(result.map(|()| candidate.clone()));
            }
        }
        #[cfg(not(target_family = "wasm"))]
        if let Self::Compiling { job, polled_at } = self {
            // A native job first yields to its staging frame, then polls once per submission.
            if *polled_at == frame {
                job.set_waker(waker);
            } else {
                *polled_at = frame;
                if let Poll::Ready(result) = job.poll(waker) {
                    *self = Self::Ready(result);
                }
            }
        }
        #[cfg(target_family = "wasm")]
        let _ = frame;
        match self {
            Self::Ready(result) => Poll::Ready(result.as_ref()),
            #[cfg(any(target_family = "wasm", test))]
            Self::Pending(..) => Poll::Pending,
            #[cfg(not(target_family = "wasm"))]
            Self::Compiling { .. } => Poll::Pending,
        }
    }
}

/// The PSOs and sampled bindings that were ready together for one draw. Uniform bytes are
/// uploaded into the current frame ring each time, including when reusing a previous material.
pub(super) struct BoundMaterial {
    pub(super) pipelines: CustomPipelines,
    pub(super) capture: Arc<PreparedMaterial2d>,
    pub(super) texture: wgpu::BindGroup,
    pub(super) views: Vec<(u32, wgpu::TextureView)>,
    image_extent: Option<nara_render_core::image::ImageExtent>,
}

/// A material candidate rejected before recording 2D draws.
#[derive(Clone, Debug)]
pub struct MaterialDrawDiagnostic2d {
    pub epoch: GpuEpoch,
    pub generation: Material2dGeneration,
    pub error: WgpuRenderError,
    pub stage: MaterialDrawStage2d,
    pub format: wgpu::TextureFormat,
    pub alpha: crate::material::AlphaMode2d,
    pub mixed: bool,
}

/// The stage that rejected the candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterialDrawStage2d {
    Pipeline,
    BaseTexture,
}

/// Diagnostics emitted by the 2D renderer before falling back or skipping a draw.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct MaterialDrawDiagnostics2d(Arc<Mutex<Vec<MaterialDrawDiagnostic2d>>>);

impl MaterialDrawDiagnostics2d {
    /// Drains currently available diagnostics without affecting deduplication.
    pub fn take(&self) -> Vec<MaterialDrawDiagnostic2d> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn push(&self, entry: MaterialDrawDiagnostic2d) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry);
    }
}

use super::DrawPosition;

pub(super) struct SelectedBatch<'a> {
    pub(super) view_index: usize,
    pub(super) position: DrawPosition,
    pub(super) batch: Cow<'a, SpriteBatch>,
    pub(super) material: Option<Rc<BoundMaterial>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Owner {
    Entity(Entity),
    ExplicitBatch {
        index: usize,
        layer: i32,
        sort_key: i32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DrawSlot {
    source: RenderFrameSourceGeneration,
    target: RenderTarget,
    view: RenderViewId,
    kind: SpriteBatchKind,
    raster: DrawPipelineKey,
    owner: Owner,
}

#[derive(Default)]
pub(super) struct LastGoodMaterials(HashMap<DrawSlot, (Rc<BoundMaterial>, u64)>);

impl LastGoodMaterials {
    pub(super) fn retain(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
        frame: u64,
    ) {
        self.0.retain(|slot, (active, used)| {
            let packet = frames.iter().find(|packet| {
                packet.source_generation() == slot.source
                    && packet.target().logical_id() == slot.target
            });
            match (slot.owner, packet) {
                (Owner::Entity(entity), Some(packet)) => {
                    packet.views().iter().any(|view| view.id == slot.view)
                        && world
                            .get::<Material2dBinding>(entity)
                            .is_some_and(|binding| {
                                family(binding) == family(&active.capture.binding)
                            })
                }
                (Owner::Entity(_), None) if complete => false,
                _ => frame.saturating_sub(*used) <= 3,
            }
        });
    }
}

/// The sorted queue still identifies each instance when adjacent entities share a batch.
/// Explicit batches use caller-supplied draw order. Retained chunks carry their own entity.
#[derive(Default)]
pub(super) struct DrawOwners {
    source: Option<RenderFrameSourceGeneration>,
    entities: HashMap<usize, Vec<Entity>>,
    explicit: bool,
}

impl DrawOwners {
    pub(super) fn capture(batches: &SpriteBatches, packet: &RenderFramePacket) -> Self {
        let mut owners = Self {
            source: Some(packet.source_generation()),
            ..Self::default()
        };
        let Some(mut remaining) = batches.owners.as_deref() else {
            owners.explicit = true;
            return owners;
        };
        for (index, batch) in batches.as_slice().iter().enumerate() {
            let (entities, tail) = remaining.split_at(batch.instances.len());
            remaining = tail;
            if batch.material_extension.is_some()
                && batch.tile_chunk.is_none()
                && packet.local_view_index(batch.view_index).is_some()
            {
                owners.entities.insert(index, entities.to_vec());
            }
        }
        owners
    }

    fn owner(&self, batch: &SpriteBatch, index: usize, instance: usize) -> Option<Owner> {
        if let Some(chunk) = &batch.tile_chunk {
            Some(Owner::Entity(chunk.entity))
        } else if let Some(entities) = self.entities.get(&index) {
            Some(Owner::Entity(entities[instance]))
        } else {
            self.explicit.then_some(Owner::ExplicitBatch {
                index,
                layer: batch.layer,
                sort_key: batch.sort_key,
            })
        }
    }

    fn slot(
        &self,
        batch: &SpriteBatch,
        index: usize,
        instance: usize,
        view: &ExtractedView,
        raster: DrawPipelineKey,
    ) -> Option<DrawSlot> {
        Some(DrawSlot {
            source: self.source?,
            target: view.target,
            view: view.id,
            kind: batch.kind,
            raster,
            owner: self.owner(batch, index, instance)?,
        })
    }

    pub(super) fn replaces_active(
        &self,
        materials: &LastGoodMaterials,
        batch: &SpriteBatch,
        index: usize,
        view: &ExtractedView,
        raster: DrawPipelineKey,
        binding: &Material2dBinding,
    ) -> bool {
        let count = self.entities.get(&index).map_or(1, Vec::len);
        (0..count).any(|instance| {
            self.slot(batch, index, instance, view, raster)
                .and_then(|slot| materials.0.get(&slot))
                .is_some_and(|(active, _)| family(&active.capture.binding) == family(binding))
        })
    }
}

impl NativeScene {
    pub(super) fn select_batches<'a>(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        sprites: &'a SpriteBatches,
        lighting: &[ViewLighting],
        owners: &DrawOwners,
    ) -> Result<Vec<SelectedBatch<'a>>, WgpuRenderError> {
        let packet = ctx.frame;
        let mut selected = Vec::new();
        let mut redraw_waker = None;
        for (index, batch) in sprites.as_slice().iter().enumerate() {
            let Some(view_index) = packet.local_view_index(batch.view_index) else {
                continue;
            };
            if batch.instances.is_empty() {
                continue;
            }
            let Some(capture) = &batch.material_extension else {
                selected.push(SelectedBatch {
                    view_index,
                    position: DrawPosition(index, 0),
                    batch: Cow::Borrowed(batch),
                    material: None,
                });
                continue;
            };
            let view_lighting = &lighting[view_index];
            let raster = self.pipeline_key(
                batch,
                view_lighting.draw_target(ctx.target.format),
                view_lighting.normal_mapped(batch),
            );
            let waker = redraw_waker
                .get_or_insert_with(|| ctx.gpu_context().callbacks().redraw_waker())
                .as_ref();
            let (ready, skip_stock) = self.prepare_candidate(ctx, batch, capture, raster, waker)?;
            let view = &packet.views()[view_index];
            let slot = |instance| owners.slot(batch, index, instance, view, raster);
            if let Some(ready) = ready {
                if owners.entities.contains_key(&index) {
                    for instance in 0..batch.instances.len() {
                        if let Some(slot) = slot(instance) {
                            self.materials
                                .0
                                .insert(slot, (Rc::clone(&ready), self.frame));
                        }
                    }
                } else if let Some(slot) = slot(0) {
                    self.materials
                        .0
                        .insert(slot, (Rc::clone(&ready), self.frame));
                }
                selected.push(SelectedBatch {
                    view_index,
                    position: DrawPosition(index, 0),
                    batch: Cow::Borrowed(batch),
                    material: Some(ready),
                });
                continue;
            }
            let mut previous = |instance| {
                let (active, used) = self.materials.0.get_mut(&slot(instance)?)?;
                (family(&active.capture.binding) == family(&capture.binding)).then(|| {
                    *used = self.frame;
                    Rc::clone(active)
                })
            };
            let mut start = 0;
            let mut active = previous(0);
            if owners.entities.contains_key(&index) {
                for instance in 1..batch.instances.len() {
                    let next = previous(instance);
                    if !same_material(&active, &next) {
                        if active.is_some() || !skip_stock {
                            selected.push(fallback_batch(
                                view_index,
                                index,
                                batch,
                                start..instance,
                                active,
                            ));
                        }
                        start = instance;
                        active = next;
                    }
                }
            }
            if active.is_some() || !skip_stock {
                selected.push(fallback_batch(
                    view_index,
                    index,
                    batch,
                    start..batch.instances.len(),
                    active,
                ));
            }
        }
        Ok(selected)
    }

    fn prepare_candidate(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        batch: &SpriteBatch,
        capture: &Arc<PreparedMaterial2d>,
        raster: DrawPipelineKey,
        waker: Option<&Waker>,
    ) -> Result<(Option<Rc<BoundMaterial>>, bool), WgpuRenderError> {
        let generation = capture.binding.generation();
        let epoch = ctx.epoch;
        let diagnostic = |stage, error| MaterialDrawDiagnostic2d {
            epoch,
            generation: generation.clone(),
            error,
            stage,
            format: raster.format,
            alpha: raster.alpha,
            mixed: raster.mixed,
        };
        let pipelines = match self
            .pipelines
            .custom(raster, generation, self.frame, epoch, waker)
        {
            Ok(pipelines) => pipelines.cloned(),
            Err(error) => {
                self.diagnostics
                    .push(diagnostic(MaterialDrawStage2d::Pipeline, error.clone()));
                None
            }
        };
        let texture = match self.textures.bind(
            ctx,
            batch.image.as_ref(),
            batch.material.sampler,
            self.frame,
        ) {
            Ok(texture) => texture,
            Err(WgpuRenderError::TargetsBusy) => {
                if let Some(waker) = waker {
                    waker.wake_by_ref();
                }
                return Ok((None, true));
            }
            Err(
                error @ (WgpuRenderError::Capacity(_)
                | WgpuRenderError::Validation(_)
                | WgpuRenderError::InvalidTarget(_)),
            ) => {
                self.diagnostics
                    .push(diagnostic(MaterialDrawStage2d::BaseTexture, error));
                return Ok((None, true));
            }
            Err(error) => return Err(error),
        };
        let Some(pipelines) = pipelines else {
            return Ok((None, false));
        };
        let resources = (|| {
            validate_capture(capture)?;
            let views = capture
                .textures
                .iter()
                .map(|(binding, image)| {
                    SpriteTextureCache::view(ctx, image).map(|view| (*binding, view))
                })
                .collect::<Result<_, _>>()?;
            Ok(BoundMaterial {
                pipelines,
                capture: Arc::clone(capture),
                texture,
                views,
                image_extent: batch.image.as_ref().map(|image| image.resource().extent()),
            })
        })();
        match resources {
            Ok(ready) => Ok((Some(Rc::new(ready)), false)),
            Err(WgpuRenderError::TargetsBusy) => {
                if let Some(waker) = waker {
                    waker.wake_by_ref();
                }
                Ok((None, false))
            }
            Err(
                WgpuRenderError::Validation(_)
                | WgpuRenderError::InvalidTarget(_)
                | WgpuRenderError::Capacity(_),
            ) => Ok((None, false)),
            Err(error) => Err(error),
        }
    }
}

fn family(binding: &Material2dBinding) -> &str {
    binding.generation().declaration().id()
}

fn same_material(left: &Option<Rc<BoundMaterial>>, right: &Option<Rc<BoundMaterial>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Rc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn fallback_batch(
    view_index: usize,
    batch_index: usize,
    batch: &SpriteBatch,
    range: std::ops::Range<usize>,
    active: Option<Rc<BoundMaterial>>,
) -> SelectedBatch<'_> {
    let start = range.start;
    let mut batch = SpriteBatch {
        instances: batch.instances[range].to_vec(),
        material_extension: active.as_ref().map(|active| Arc::clone(&active.capture)),
        view_index: batch.view_index,
        view_order: batch.view_order,
        target: batch.target,
        kind: batch.kind,
        unlit: batch.unlit,
        layer: batch.layer,
        sort_key: batch.sort_key,
        material: batch.material,
        image: batch.image.clone(),
        normal_map: batch.normal_map.clone(),
        tile_chunk: batch.tile_chunk.clone(),
    };
    if let Some(extent) = active.as_ref().and_then(|active| active.image_extent) {
        for instance in &mut batch.instances {
            instance.retarget_slice_uv(extent);
        }
    }
    if let Some(chunk) = &mut batch.tile_chunk {
        chunk.first_instance += start;
    }
    SelectedBatch {
        view_index,
        position: DrawPosition(batch_index, start),
        batch: Cow::Owned(batch),
        material: active,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        material::{AlphaMode2d, SamplerDescriptor},
        sprite_render::batching::{NormalMapState, SpriteInstance, SpriteMaterialKey},
    };
    use nara_core::{Color, Vec2};

    #[test]
    fn fallback_large_split_copies_only_each_selected_instance() {
        const COUNT: usize = 32768;
        let batch = SpriteBatch {
            view_index: 0,
            view_order: 0,
            target: RenderTarget::PrimaryWindow,
            kind: SpriteBatchKind::Sprite,
            unlit: false,
            layer: 0,
            sort_key: 0,
            material: SpriteMaterialKey {
                sampler: SamplerDescriptor::NEAREST_CLAMP,
                alpha_mode: AlphaMode2d::Blend,
            },
            image: None,
            normal_map: NormalMapState::Absent,
            material_extension: None,
            tile_chunk: None,
            instances: (0..COUNT)
                .map(|index| {
                    SpriteInstance::axis_aligned(
                        Vec2::new(index as f32, 0.0),
                        Vec2::ONE,
                        Color::WHITE,
                    )
                })
                .collect(),
        };
        let split: Vec<_> = (0..COUNT)
            .map(|index| fallback_batch(0, 0, &batch, index..index + 1, None))
            .collect();
        for (segment, original) in split.iter().zip(&batch.instances) {
            assert_eq!(
                segment.batch.instances.as_slice(),
                std::slice::from_ref(original)
            );
        }
    }
}
