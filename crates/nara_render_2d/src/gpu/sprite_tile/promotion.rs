use std::{
    borrow::Cow,
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    task::{Poll, Waker},
};
#[cfg(any(target_family = "wasm", test))]
use std::{future::Future, pin::Pin, task::Context};

use nara_ecs::{Entity, World};
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;
use nara_render_core::{
    RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
};

use crate::{
    material::Material2dBinding,
    sprite_render::batching::{
        PreparedMaterial2d, QueuedSpriteItems, SpriteBatch, SpriteBatchKind, SpriteBatches,
    },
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

    pub(super) fn poll(&mut self, waker: Option<&Waker>) -> Poll<Result<&T, &WgpuRenderError>> {
        #[cfg(any(target_family = "wasm", test))]
        if let Self::Pending(candidate, validation) = self {
            let mut context = Context::from_waker(waker.unwrap_or_else(|| Waker::noop()));
            if let Poll::Ready(result) = validation.as_mut().poll(&mut context) {
                *self = Self::Ready(result.map(|()| candidate.clone()));
            }
        }
        let _ = waker;
        match self {
            Self::Ready(result) => Poll::Ready(result.as_ref()),
            #[cfg(any(target_family = "wasm", test))]
            Self::Pending(..) => Poll::Pending,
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
}

pub(super) struct SelectedBatch<'a> {
    pub(super) view_index: usize,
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
/// Explicit batches use caller-supplied draw order. Reprojected batches can identify tilemaps
/// through their chunks even when the original queue's instance order no longer applies.
#[derive(Default)]
pub(super) struct DrawOwners {
    entities: HashMap<usize, Vec<Entity>>,
    explicit: bool,
}

impl DrawOwners {
    pub(super) fn capture(
        world: &World,
        source: &SpriteBatches,
        captured: &SpriteBatches,
        packet: &RenderFramePacket,
    ) -> Self {
        let Some(queue) = world.get_resource::<QueuedSpriteItems>() else {
            return Self {
                explicit: true,
                ..Self::default()
            };
        };
        if !std::ptr::eq(source.as_slice(), captured.as_slice()) {
            return Self::default();
        }
        let mut remaining = queue.as_slice();
        let mut owners = Self::default();
        for (index, batch) in captured.as_slice().iter().enumerate() {
            let Some((items, tail)) = remaining.split_at_checked(batch.instances.len()) else {
                return Self::default();
            };
            remaining = tail;
            if batch.material_extension.is_some()
                && batch.tile_chunk.is_none()
                && packet.local_view_index(batch.view_index).is_some()
                && items.iter().zip(&batch.instances).all(|(item, instance)| {
                    item.view_index == batch.view_index
                        && item.target == batch.target
                        && item.kind == batch.kind
                        && item.material == batch.material
                        && item.material_extension == batch.material_extension
                        && item.instance == *instance
                })
            {
                owners
                    .entities
                    .insert(index, items.iter().map(|item| item.entity).collect());
            }
        }
        if remaining.is_empty() {
            owners
        } else {
            Self::default()
        }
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
                    batch: Cow::Borrowed(batch),
                    material: None,
                });
                continue;
            };
            let raster =
                self.pipeline_key(batch, lighting[view_index].draw_target(ctx.target.format));
            let waker = redraw_waker
                .get_or_insert_with(|| ctx.gpu_context().callbacks().redraw_waker())
                .as_ref();
            let ready = self.prepare_candidate(ctx, batch, capture, raster, waker)?;
            let slot = |instance| {
                Some(DrawSlot {
                    source: packet.source_generation(),
                    target: packet.target().logical_id(),
                    view: packet.views()[view_index].id,
                    kind: batch.kind,
                    raster,
                    owner: owners.owner(batch, index, instance)?,
                })
            };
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
                        selected.push(fallback_batch(view_index, batch, start..instance, active));
                        start = instance;
                        active = next;
                    }
                }
            }
            selected.push(fallback_batch(
                view_index,
                batch,
                start..batch.instances.len(),
                active,
            ));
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
    ) -> Result<Option<Rc<BoundMaterial>>, WgpuRenderError> {
        let Poll::Ready(Ok(pipelines)) =
            self.pipelines
                .custom(raster, capture.binding.generation(), waker)
        else {
            return Ok(None);
        };
        let pipelines = pipelines.clone();
        let resources = (|| {
            validate_capture(capture)?;
            let views = capture
                .textures
                .iter()
                .map(|(binding, image)| {
                    SpriteTextureCache::view(ctx, image).map(|view| (*binding, view))
                })
                .collect::<Result<_, _>>()?;
            let texture = self.textures.bind(
                ctx,
                batch.image.as_ref(),
                batch.material.sampler,
                self.frame,
            )?;
            Ok(BoundMaterial {
                pipelines,
                capture: Arc::clone(capture),
                texture,
                views,
            })
        })();
        match resources {
            Ok(ready) => Ok(Some(Rc::new(ready))),
            Err(WgpuRenderError::TargetsBusy) => {
                if let Some(waker) = waker {
                    waker.wake_by_ref();
                }
                Ok(None)
            }
            Err(
                WgpuRenderError::Validation(_)
                | WgpuRenderError::InvalidTarget(_)
                | WgpuRenderError::Capacity(_),
            ) => Ok(None),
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
    batch: &SpriteBatch,
    range: std::ops::Range<usize>,
    active: Option<Rc<BoundMaterial>>,
) -> SelectedBatch<'_> {
    let start = range.start;
    let mut batch = SpriteBatch {
        instances: batch.instances[range].to_vec(),
        material_extension: active.as_ref().map(|active| Arc::clone(&active.capture)),
        ..batch.clone()
    };
    if let Some(chunk) = &mut batch.tile_chunk {
        chunk.first_instance += start;
    }
    SelectedBatch {
        view_index,
        batch: Cow::Owned(batch),
        material: active,
    }
}
