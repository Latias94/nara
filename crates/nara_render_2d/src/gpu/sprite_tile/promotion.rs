use crate::{
    material::{Material2dGeneration, ShaderMaterial2d},
    sprite_render::batching::{PreparedMaterial2d, SpriteBatch, SpriteBatchKind, SpriteBatches},
};
use nara_ecs::{Entity, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, RenderViewId,
    gpu::{GpuEpoch, RenderPassContext, WgpuRenderError},
};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    task::Waker,
};

use super::{
    NativeScene, ViewLighting,
    pipeline::{CustomPipelineKey, CustomPipelines, DrawPipelineKey, validate_capture},
    textures::SpriteTextureCache,
};

#[cfg(target_family = "wasm")]
pub(super) use nara_render_core::shader::PipelineValidation as ValidationState;

// Native caches must not retain the browser's thread-local error scope future.
#[cfg(not(target_family = "wasm"))]
pub(super) use native_validation::ValidationState;

#[cfg(not(target_family = "wasm"))]
mod native_validation {
    use super::{CustomPipelines, Waker, WgpuRenderError};
    use nara_render_core::shader::{NativePipelineJob, PipelineValidation};
    use std::task::Poll;

    pub(in crate::gpu::sprite_tile) trait Candidate {
        type Pending;
    }

    impl Candidate for CustomPipelines {
        type Pending = (NativePipelineJob<Self>, u64);
    }

    pub(in crate::gpu::sprite_tile) enum ValidationState<T: Candidate> {
        Ready(Result<T, WgpuRenderError>),
        Pending(T::Pending),
    }

    impl ValidationState<CustomPipelines> {
        pub(in crate::gpu::sprite_tile) fn start(
            device: &wgpu::Device,
            create: impl FnOnce() -> Result<CustomPipelines, WgpuRenderError>,
        ) -> Self {
            Self::Ready(
                nara_render_core::gpu::validate_custom_pipeline(device, create).and_then(|r| r),
            )
        }

        pub(in crate::gpu::sprite_tile) fn queue(
            frame: u64,
            waker: Option<&Waker>,
            compile: impl FnOnce() -> Result<CustomPipelines, WgpuRenderError> + Send + 'static,
        ) -> Option<Self> {
            Some(match PipelineValidation::queue(frame, waker, compile)? {
                PipelineValidation::Ready(value) => Self::Ready(value),
                PipelineValidation::Compiling { job, last_poll } => Self::Pending((job, last_poll)),
                PipelineValidation::Pending(..) => {
                    unreachable!("native compilation cannot queue a browser scope")
                }
            })
        }

        pub(in crate::gpu::sprite_tile) fn poll(
            &mut self,
            frame: u64,
            waker: Option<&Waker>,
        ) -> Poll<Result<&CustomPipelines, &WgpuRenderError>> {
            if let Self::Pending((job, queued)) = self {
                if frame == *queued {
                    job.set_waker(waker);
                    return Poll::Pending;
                }
                *queued = frame;
                *self = Self::Ready(std::task::ready!(job.poll(waker)));
            }
            match self {
                Self::Ready(result) => Poll::Ready(result.as_ref()),
                Self::Pending(_) => Poll::Pending,
            }
        }
    }

    #[cfg(test)]
    impl Candidate for u32 {
        type Pending = PipelineValidation<Self>;
    }
    #[cfg(test)]
    impl ValidationState<u32> {
        pub(in crate::gpu::sprite_tile) fn pending(
            value: u32,
            scope: nara_render_core::shader::PipelineScope,
        ) -> Self {
            Self::Pending(PipelineValidation::pending(value, scope))
        }
        pub(in crate::gpu::sprite_tile) fn poll(
            &mut self,
            frame: u64,
            waker: Option<&Waker>,
        ) -> Poll<Result<&u32, &WgpuRenderError>> {
            match self {
                Self::Ready(result) => Poll::Ready(result.as_ref()),
                Self::Pending(state) => state.poll(frame, waker),
            }
        }
    }
}
/// The PSOs and sampled bindings that were ready together for one draw. Uniform bytes are
/// uploaded into the current frame ring each time, including when reusing a previous material.
pub(super) struct BoundMaterial {
    raster: DrawPipelineKey,
    pub(super) pipelines: CustomPipelines,
    pub(super) capture: Arc<PreparedMaterial2d>,
    pub(super) texture: Option<wgpu::BindGroup>,
    pub(super) views: super::pipeline::MaterialViews,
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
    pub alpha: crate::material::AlphaMode,
    pub mixed: bool,
}

/// The stage that rejected the candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MaterialDrawStage2d {
    Pipeline,
    BaseTexture,
    Mesh {
        entity: Entity,
        policy: crate::mesh2d::WebGpuFallbackPolicy,
        reason: MeshMaterialFailure2d,
    },
}

/// Why a mesh requested stock rendering or failed its required material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MeshMaterialFailure2d {
    PipelinePending,
    PipelineRejected,
    MissingTexture,
    InvalidCapture,
    TextureBinding(u32),
    MissingUniform,
}

/// Diagnostics emitted by the 2D renderer before falling back or skipping a draw.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct MaterialDrawDiagnostics2d(Arc<Mutex<DiagnosticQueue>>);

pub(super) const MAX_DIAGNOSTICS: usize = 256;
type Rejection = (GpuEpoch, CustomPipelineKey, MaterialDrawStage2d);

#[derive(Default)]
struct DiagnosticQueue {
    entries: VecDeque<(Option<Rejection>, MaterialDrawDiagnostic2d)>,
    // Digest keys do not retain material generations, even after take().
    rejected: HashMap<Rejection, u64>,
    dropped: u64,
    swept: Option<u64>,
}

impl MaterialDrawDiagnostics2d {
    fn lock(&self) -> std::sync::MutexGuard<'_, DiagnosticQueue> {
        crate::lock_or_reset(&self.0)
    }

    /// Drains currently available diagnostics without affecting deduplication.
    pub fn take(&self) -> Vec<MaterialDrawDiagnostic2d> {
        self.lock()
            .entries
            .drain(..)
            .map(|(_, entry)| entry)
            .collect()
    }

    /// Cumulative diagnostics discarded by the bounded queue or rejection table.
    pub fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    pub(super) fn admitted(&self, key: Rejection) {
        let mut queue = self.lock();
        if queue.rejected.remove(&key).is_some() {
            queue.entries.retain(|(id, _)| *id != Some(key));
        }
    }

    pub(super) fn push(&self, key: CustomPipelineKey, frame: u64, entry: MaterialDrawDiagnostic2d) {
        let mut queue = self.lock();
        let rejection = if matches!(
            entry.error,
            WgpuRenderError::Capacity(_)
                | WgpuRenderError::PipelineRequirements { .. }
                | WgpuRenderError::Device(_)
                | WgpuRenderError::InvalidTarget(_)
        ) {
            let id = (entry.epoch, key, entry.stage);
            if let Some(used) = queue.rejected.get_mut(&id) {
                *used = frame;
                return;
            }
            if queue.rejected.len() >= MAX_DIAGNOSTICS {
                if queue.swept != Some(frame) {
                    queue.swept = Some(frame);
                    let before = queue.entries.len();
                    let DiagnosticQueue {
                        entries, rejected, ..
                    } = &mut *queue;
                    rejected.retain(|_, used| frame.saturating_sub(*used) <= 1);
                    entries.retain(|(id, _)| id.is_none_or(|key| rejected.contains_key(&key)));
                    let dropped = before - entries.len();
                    queue.dropped = queue.dropped.saturating_add(dropped as u64);
                }
                if queue.rejected.len() >= MAX_DIAGNOSTICS {
                    queue.dropped = queue.dropped.saturating_add(1);
                    return;
                }
            }
            queue.rejected.insert(id, frame);
            Some(id)
        } else {
            None
        };
        if queue.entries.len() == MAX_DIAGNOSTICS {
            queue.entries.pop_front();
            queue.dropped = queue.dropped.saturating_add(1);
        }
        queue.entries.push_back((rejection, entry));
    }
}

use super::DrawPosition;

pub(super) struct SelectedBatch<'a> {
    pub(super) view_index: usize,
    pub(super) position: DrawPosition,
    pub(super) batch: Cow<'a, SpriteBatch>,
    pub(super) material: Option<Arc<BoundMaterial>>,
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
    owner: Owner,
}

// Raster state belongs to the value. A successful reload replaces the owner's
// previous raster in O(1), and only compatible state can serve as fallback.
#[derive(Default)]
pub(super) struct LastGoodMaterials(HashMap<DrawSlot, (Arc<BoundMaterial>, u64)>);

impl LastGoodMaterials {
    #[cfg(all(test, feature = "shader-reflect", not(target_family = "wasm")))]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn retain(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
        frame: u64,
    ) {
        if self.0.is_empty() {
            return;
        }
        let packets: HashMap<_, _> = frames
            .iter()
            .map(|&packet| {
                (
                    (packet.source_generation(), packet.target().logical_id()),
                    packet,
                )
            })
            .collect();
        self.0.retain(|slot, (active, used)| {
            let packet = packets.get(&(slot.source, slot.target));
            match (slot.owner, packet) {
                (Owner::Entity(entity), Some(packet)) => {
                    packet.views().iter().any(|view| view.id == slot.view)
                        && world
                            .get::<ShaderMaterial2d>(entity)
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
    frame: Option<(RenderFrameSourceGeneration, RenderTarget)>,
    entities: Option<Arc<[Entity]>>,
    offsets: HashMap<usize, usize>,
}

impl DrawOwners {
    pub(super) fn clear(&mut self) {
        self.frame = None;
        self.entities = None;
        self.offsets.clear();
    }

    pub(super) fn capture(&mut self, batches: &SpriteBatches, packet: &RenderFramePacket) {
        self.clear();
        self.frame = Some((packet.source_generation(), packet.target().logical_id()));
        self.entities = batches.owners.clone();
        if self.entities.is_none() {
            return;
        }
        let mut offset = 0;
        for (index, batch) in batches.as_slice().iter().enumerate() {
            if batch.material_extension.is_some()
                && batch.tile_chunk.is_none()
                && packet.local_view_index(batch.view_index).is_some()
            {
                self.offsets.insert(index, offset);
            }
            offset += batch.instances.len();
        }
    }

    fn owner(&self, batch: &SpriteBatch, index: usize, instance: usize) -> Option<Owner> {
        if let Some(chunk) = &batch.tile_chunk {
            Some(Owner::Entity(chunk.entity))
        } else if let Some(entities) = &self.entities {
            Some(Owner::Entity(
                *entities.get(self.offsets.get(&index)? + instance)?,
            ))
        } else {
            Some(Owner::ExplicitBatch {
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
    ) -> Option<DrawSlot> {
        let (source, target) = self.frame?;
        Some(DrawSlot {
            source,
            target,
            view: view.id,
            kind: batch.kind,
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
        binding: &ShaderMaterial2d,
    ) -> bool {
        let count = if self.offsets.contains_key(&index) {
            batch.instances.len()
        } else {
            1
        };
        (0..count).any(|instance| {
            self.slot(batch, index, instance, view)
                .and_then(|slot| materials.0.get(&slot))
                .is_some_and(|(active, _)| {
                    active.raster == raster && family(&active.capture.binding) == family(binding)
                })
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
        canvas: &super::CanvasViews,
    ) -> Result<Vec<SelectedBatch<'a>>, WgpuRenderError> {
        let packet = ctx.frame;
        let mut selected = Vec::new();
        let mut redraw_waker = None;
        for (index, batch) in sprites.as_slice().iter().enumerate() {
            let Some(view_index) = packet.local_view_index(batch.view_index) else {
                continue;
            };
            let runs = canvas.runs(index);
            if runs.is_empty() {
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
                view_lighting,
            );
            let waker = redraw_waker
                .get_or_insert_with(|| ctx.gpu_context().callbacks().redraw_waker())
                .as_ref();
            let (ready, skip_stock) = self.prepare_candidate(
                ctx,
                batch,
                capture,
                raster,
                waker,
                runs.iter().any(|run| run.needs_original()),
            )?;
            let view = &packet.views()[view_index];
            let slot = |instance| owners.slot(batch, index, instance, view);
            let frame_local = batch.frame_images(true).next().is_some()
                || runs.iter().any(|run| run.samples_snapshot());
            if let Some(ready) = ready {
                if !frame_local && owners.offsets.contains_key(&index) {
                    for instance in 0..batch.instances.len() {
                        if let Some(slot) = slot(instance) {
                            self.materials
                                .0
                                .insert(slot, (Arc::clone(&ready), self.frame));
                        }
                    }
                } else if !frame_local && let Some(slot) = slot(0) {
                    self.materials
                        .0
                        .insert(slot, (Arc::clone(&ready), self.frame));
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
                if frame_local {
                    return None;
                }
                let (active, used) = self.materials.0.get_mut(&slot(instance)?)?;
                (active.raster == raster
                    && family(&active.capture.binding) == family(&capture.binding))
                .then(|| {
                    *used = self.frame;
                    Arc::clone(active)
                })
            };
            let mut start = 0;
            let mut active = previous(0);
            if owners.offsets.contains_key(&index) {
                for instance in 1..batch.instances.len() {
                    let next = previous(instance);
                    if !same_material(&active, &next) {
                        if let Some(material) = active.as_ref() {
                            self.pipelines.touch_custom(
                                material.raster,
                                material.capture.binding.generation(),
                                self.frame,
                            );
                        }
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
            if let Some(material) = active.as_ref() {
                self.pipelines.touch_custom(
                    material.raster,
                    material.capture.binding.generation(),
                    self.frame,
                );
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
        original: bool,
    ) -> Result<(Option<Arc<BoundMaterial>>, bool), WgpuRenderError> {
        let generation = capture.binding.generation();
        let epoch = ctx.epoch;
        let key = CustomPipelineKey::new(raster, generation);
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
            .custom(raster, generation, self.frame, epoch, waker, false)
        {
            Ok(pipelines) => {
                if pipelines.is_some() {
                    self.diagnostics
                        .admitted((epoch, key, MaterialDrawStage2d::Pipeline));
                }
                pipelines.cloned()
            }
            Err(error) => {
                self.diagnostics.push(
                    key,
                    self.frame,
                    diagnostic(MaterialDrawStage2d::Pipeline, error.clone()),
                );
                None
            }
        };
        let texture = match original
            .then(|| {
                self.textures.bind_texture(
                    ctx,
                    batch.image.as_ref(),
                    batch.material.sampler,
                    self.frame,
                )
            })
            .transpose()
        {
            Ok(texture) => {
                self.diagnostics
                    .admitted((epoch, key, MaterialDrawStage2d::BaseTexture));
                texture
            }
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
                self.diagnostics.push(
                    key,
                    self.frame,
                    diagnostic(MaterialDrawStage2d::BaseTexture, error),
                );
                return Ok((None, true));
            }
            Err(error) => return Err(error),
        };
        let Some(pipelines) = pipelines else {
            return Ok((None, false));
        };
        let resources = (|| {
            validate_capture(capture)?;
            let mut views = super::pipeline::MaterialViews::default();
            for (binding, image) in &capture.textures {
                views.set(SpriteTextureCache::texture_view(ctx, *binding, image)?)?;
            }
            Ok(BoundMaterial {
                raster,
                pipelines,
                capture: Arc::clone(capture),
                texture,
                views,
                image_extent: batch.image.as_ref().and_then(|image| image.extent()),
            })
        })();
        match resources {
            Ok(ready) => Ok((Some(Arc::new(ready)), false)),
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

fn family(binding: &ShaderMaterial2d) -> &str {
    binding.generation().declaration().id()
}

fn same_material(left: &Option<Arc<BoundMaterial>>, right: &Option<Arc<BoundMaterial>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn fallback_batch(
    view_index: usize,
    batch_index: usize,
    batch: &SpriteBatch,
    range: std::ops::Range<usize>,
    active: Option<Arc<BoundMaterial>>,
) -> SelectedBatch<'_> {
    let start = range.start;
    let mut batch = SpriteBatch {
        instances: batch.instances.slice(range),
        material_extension: active.as_ref().map(|active| {
            let mut capture = Arc::clone(&active.capture);
            if let Some(candidate) = &batch.material_extension
                && let Some(binding) = capture.binding.fallback_binding(&candidate.binding)
            {
                Arc::make_mut(&mut capture).binding = binding;
            }
            capture
        }),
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
        for instance in batch.instances.iter_mut() {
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
#[path = "../../../tests/unit/gpu/sprite_tile/promotion/tests.rs"]
mod tests;
