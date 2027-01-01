use crate::gpu::GpuResult;
use std::{collections::HashSet, ops::Range, sync::Arc};

use nara_asset::image::SamplerDescriptor;
use nara_ecs::{Entity, bevy_ecs::world::WorldId};
use nara_render_core::gpu::RenderPassContext;
use nara_render_data_3d::{ReflectionCapture3d, ReflectionCaptureMode};

use super::{
    atlas::SpecularAtlas,
    baker::{BakePass, Baker, bake_shader},
    cache::{
        CUBE_LAYERS, CUBE_MIPS, CUBE_SIZE, CacheEntry, CacheKey, EnvironmentViews, FORMAT,
        IblBindings, IblCache, SAMPLED, fallback, sampler_entry, square, storage_view,
        texture_entry,
    },
};

fn capture_depth_descriptor(
    resolution: u32,
    transient_saves_memory: bool,
) -> wgpu::TextureDescriptor<'static> {
    // Each face clears its own depth and discards it before the next face starts.
    crate::gpu::schedule::scratch_depth(
        nara_render_core::Extent2d {
            width: resolution,
            height: resolution,
        },
        transient_saves_memory,
    )
    .allocation_descriptor("nara_3d_probe_capture_depth")
}

/// Estimated GPU byte footprint of one prefiltered specular capture cubemap.
pub(in crate::gpu) const FILTERED_CUBE_BYTES: u64 = {
    const RGBA16_FLOAT_BYTES: u64 = 8;
    let mut bytes = 0;
    let mut mip = 0;
    while mip < CUBE_MIPS {
        let side = (CUBE_SIZE >> mip) as u64;
        bytes += side * side * CUBE_LAYERS as u64 * RGBA16_FLOAT_BYTES;
        mip += 1;
    }
    bytes
};

/// Unique runtime identity for a reflection probe capture owned by an ECS world.
pub(in crate::gpu) type CaptureKey = (WorldId, Entity);

/// Validated probe capture parameters submitted to [`IblCache`].
#[derive(Clone, Copy, PartialEq)]
pub(in crate::gpu) struct CaptureRequest {
    key: CaptureKey,
    absolute_origin: [f64; 3],
    settings: ReflectionCapture3d,
}

impl CaptureRequest {
    /// Validates `settings` and constructs a capture request for [`IblCache`].
    pub(in crate::gpu) fn try_new(
        key: CaptureKey,
        absolute_origin: [f64; 3],
        settings: ReflectionCapture3d,
    ) -> Result<Self, nara_render_data_3d::ReflectionCaptureError> {
        settings.validate()?;
        Ok(Self {
            key,
            absolute_origin,
            settings,
        })
    }

    #[must_use]
    pub(in crate::gpu) const fn key(self) -> CaptureKey {
        self.key
    }

    #[must_use]
    pub(in crate::gpu) const fn absolute_origin(self) -> [f64; 3] {
        self.absolute_origin
    }

    #[must_use]
    pub(in crate::gpu) const fn settings(self) -> ReflectionCapture3d {
        self.settings
    }
}

#[derive(Clone)]
pub(crate) struct CaptureProgress {
    request: CaptureRequest,
    pending: Option<PendingCapture>,
    completed: Option<CompletedCapture>,
    last_used: u64,
}

#[derive(Clone)]
struct PendingCapture {
    targets: Arc<CaptureTargets>,
    next_face: u32,
}

#[derive(Clone)]
enum CompletedCapture {
    Resident {
        absolute_origin: [f64; 3],
        cube: SpecularAtlas,
    },
    Evicted,
}

impl CaptureProgress {
    fn cube(&self) -> Option<&SpecularAtlas> {
        match self.completed.as_ref()? {
            CompletedCapture::Resident { cube, .. } => Some(cube),
            CompletedCapture::Evicted => None,
        }
    }
}

/// Active probe capture face batch scheduled by [`IblCache::prepare_capture`].
pub(in crate::gpu) struct CaptureWork {
    pub(in crate::gpu) request: CaptureRequest,
    pub(in crate::gpu) faces: Range<u32>,
    pub(in crate::gpu) targets: Arc<CaptureTargets>,
}

/// Offscreen cubemap color and depth render targets for capturing probe faces.
pub(in crate::gpu) struct CaptureTargets {
    pub(in crate::gpu) color: [wgpu::TextureView; CUBE_LAYERS as usize],
    pub(in crate::gpu) depth: wgpu::TextureView,
    source: wgpu::TextureView,
}

impl CaptureTargets {
    fn new(context: &mut RenderPassContext<'_>, resolution: u32) -> Self {
        let attachment = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let descriptor = crate::gpu::bindings::texture(
            "nara_3d_probe_capture",
            square(resolution, CUBE_LAYERS),
            FORMAT,
            attachment | SAMPLED,
        );
        let cube = context.create_texture(&descriptor);
        let color = std::array::from_fn(|face| {
            cube.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2),
                base_array_layer: face as u32,
                array_layer_count: Some(1),
                usage: Some(attachment),
                ..Default::default()
            })
        });
        let source = cube.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            usage: Some(SAMPLED),
            ..Default::default()
        });
        let depth = context
            .create_texture(&capture_depth_descriptor(
                resolution,
                context.gpu_context().transient_saves_memory(),
            ))
            .create_view(&Default::default());
        Self {
            color,
            depth,
            source,
        }
    }
}

impl IblCache {
    /// Evicts idle completed probe captures down to `budget_bytes` (LRU order).
    pub(in crate::gpu) fn trim_capture_cache(&mut self, budget_bytes: u64) {
        let captures = &self.published.captures;
        let mut bytes = captures
            .values()
            .filter(|capture| capture.cube().is_some())
            .count() as u64
            * FILTERED_CUBE_BYTES;
        let mut evicted = HashSet::new();
        if bytes > budget_bytes {
            let mut idle: Vec<_> = captures
                .iter()
                .filter(|(_, capture)| capture.last_used < self.frame && capture.cube().is_some())
                .map(|(&key, capture)| (capture.last_used, key))
                .collect();
            idle.sort_unstable_by_key(|&(last_used, (_, entity))| (last_used, entity));
            for (_, key) in idle {
                evicted.insert(key);
                bytes -= FILTERED_CUBE_BYTES;
                if bytes <= budget_bytes {
                    break;
                }
            }
        }
        if evicted.is_empty()
            && !captures
                .values()
                .any(|capture| capture.last_used < self.frame && capture.pending.is_some())
        {
            return;
        }
        let state = Arc::make_mut(&mut self.published);
        for capture in state.captures.values_mut() {
            if capture.last_used < self.frame {
                capture.pending = None;
            }
        }
        state
            .captures
            .retain(|_, capture| capture.last_used == self.frame || capture.completed.is_some());
        for key in &evicted {
            if let Some(capture) = state.captures.get_mut(key) {
                capture.completed = Some(CompletedCapture::Evicted);
            }
        }
        state
            .entries
            .retain(|entry| !matches!(entry.key, CacheKey::Capture(key) if evicted.contains(&key)));
        self.recorded = Arc::clone(&self.published);
    }

    pub(in crate::gpu) fn has_capture(&self, key: CaptureKey) -> bool {
        self.recorded
            .captures
            .get(&key)
            .and_then(CaptureProgress::cube)
            .is_some()
    }

    #[cfg(test)]
    pub(in crate::gpu) fn has_pending_capture(&self, key: CaptureKey) -> bool {
        self.published
            .captures
            .get(&key)
            .is_some_and(|capture| capture.pending.is_some())
    }

    #[cfg(test)]
    pub(in crate::gpu) fn pending_capture_targets(
        &self,
        key: CaptureKey,
    ) -> Option<std::sync::Weak<CaptureTargets>> {
        self.published
            .captures
            .get(&key)
            .and_then(|capture| capture.pending.as_ref())
            .map(|pending| Arc::downgrade(&pending.targets))
    }

    #[cfg(test)]
    pub(in crate::gpu) fn is_capture_evicted(&self, key: CaptureKey) -> bool {
        matches!(
            self.published
                .captures
                .get(&key)
                .and_then(|capture| capture.completed.as_ref()),
            Some(CompletedCapture::Evicted)
        )
    }

    pub(in crate::gpu) fn capture_slot(&self, key: CaptureKey) -> Option<(u32, [f64; 3])> {
        let CompletedCapture::Resident {
            absolute_origin, ..
        } = self.recorded.captures.get(&key)?.completed.as_ref()?
        else {
            return None;
        };
        let entry = self
            .recorded
            .entries
            .iter()
            .find(|entry| entry.key == CacheKey::Capture(key))?;
        Some((entry.maps.slot, *absolute_origin))
    }

    pub(in crate::gpu) fn plan_capture(
        cache: Option<&Self>,
        request: CaptureRequest,
    ) -> Option<(CaptureRequest, Range<u32>)> {
        let previous = cache.and_then(|cache| cache.recorded.captures.get(&request.key));
        let revision = request.settings.refresh_revision();
        let evicted = previous
            .is_some_and(|capture| matches!(capture.completed, Some(CompletedCapture::Evicted)));
        let refresh = revision != 0
            && previous
                .is_none_or(|capture| capture.request.settings.refresh_revision() != revision);
        let budget = match request.settings.mode {
            ReflectionCaptureMode::RealtimeAmortized { faces_per_frame } => faces_per_frame,
            ReflectionCaptureMode::OnDemand if evicted || refresh => CUBE_LAYERS,
            _ => return None,
        };
        let (locked, first) = previous
            .filter(|capture| capture.request.settings == request.settings)
            .and_then(|capture| Some((capture.request, capture.pending.as_ref()?.next_face)))
            .unwrap_or((request, 0));
        Some((locked, first..(first + budget).min(CUBE_LAYERS)))
    }

    pub(in crate::gpu) fn capture_bindings(
        &mut self,
        context: &mut RenderPassContext<'_>,
    ) -> GpuResult<IblBindings> {
        let mut bindings = self.bindings(context, None, true)?;
        bindings.specular = self
            .fallback
            .get_or_insert_with(|| fallback(context))
            .specular
            .clone();
        Ok(bindings)
    }

    pub(in crate::gpu) fn prepare_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        request: CaptureRequest,
    ) -> Option<CaptureWork> {
        if self.captured.iter().any(|&(_, probe)| probe == request.key) {
            return None;
        }
        let (request, faces) = Self::plan_capture(Some(self), request)?;
        let previous = self.recorded.captures.get(&request.key);
        let targets = previous
            .and_then(|capture| capture.pending.as_ref())
            .filter(|pending| pending.next_face == faces.start)
            .map_or_else(
                || Arc::new(CaptureTargets::new(context, request.settings.resolution)),
                |pending| Arc::clone(&pending.targets),
            );
        let capture = CaptureProgress {
            request,
            pending: (faces.end < CUBE_LAYERS).then(|| PendingCapture {
                targets: Arc::clone(&targets),
                next_face: faces.end,
            }),
            completed: previous.and_then(|capture| capture.completed.clone()),
            last_used: self.frame,
        };
        self.stage(context.frame)
            .captures
            .insert(request.key, capture);
        self.captured
            .push((Self::target_stamp(context.frame), request.key));
        Some(CaptureWork {
            request,
            faces,
            targets,
        })
    }

    pub(super) fn restore_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        capture: CaptureKey,
        keep: &HashSet<CacheKey>,
    ) -> GpuResult {
        let frame = self.frame;
        if self
            .recorded
            .captures
            .get(&capture)
            .is_some_and(|state| state.last_used != frame)
            && let Some(state) = self.stage(context.frame).captures.get_mut(&capture)
        {
            state.last_used = frame;
        }
        if self.capture_slot(capture).is_some() {
            return Ok(());
        }
        let Some(cube) = self
            .recorded
            .captures
            .get(&capture)
            .and_then(CaptureProgress::cube)
            .cloned()
        else {
            return Ok(());
        };
        let slot = self.reserve_slot(context, keep)?;
        self.recorded
            .atlas
            .as_ref()
            .expect("reserved atlas slot")
            .copy_from(context, &cube, 0, slot);
        let irradiance = self
            .fallback
            .get_or_insert_with(|| fallback(context))
            .irradiance
            .clone();
        self.stage(context.frame).entries.push_back(CacheEntry {
            key: CacheKey::Capture(capture),
            maps: EnvironmentViews { irradiance, slot },
            atmosphere: None,
        });
        Ok(())
    }

    pub(in crate::gpu) fn finish_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        work: &CaptureWork,
        radiance: &wgpu::Texture,
    ) -> GpuResult {
        if work.faces.end != CUBE_LAYERS {
            return Ok(());
        }
        let key = work.request.key;
        let cube = match self.recorded.captures[&key].cube() {
            Some(cube) => cube.clone(),
            None => SpecularAtlas::grow(context, None, 1, std::iter::empty())?,
        };
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let baker = self
            .baker
            .get_or_insert_with(|| Baker::new(context.device, context.pipeline_cache()));
        let project = baker.project_capture.get_or_insert_with(|| {
            let shader = bake_shader(context.device);
            BakePass::new(
                context.device,
                context.pipeline_cache(),
                &shader,
                "project_capture",
                crate::shader::builtin::IBL_BAKE_PROJECT_CAPTURE_WORKGROUP_SIZE,
            )
        });
        let base = storage_view(radiance, wgpu::TextureViewDimension::D2Array, 0);
        context.record_scope("3d.ibl.probe_capture", |context| {
            project.record(
                context,
                square(CUBE_SIZE, CUBE_LAYERS),
                &[
                    texture_entry(0, &base),
                    sampler_entry(4, &sampler),
                    texture_entry(8, &work.targets.source),
                ],
            );
        });
        baker.downsample(context, radiance, &sampler);
        baker.prefilter(context, radiance, &cube.texture, 0, &sampler);
        if let Some((slot, _)) = self.capture_slot(key) {
            self.recorded
                .atlas
                .as_ref()
                .expect("resident atlas slot")
                .copy_from(context, &cube, 0, slot);
        }
        self.stage(context.frame)
            .captures
            .get_mut(&key)
            .expect("recorded capture")
            .completed = Some(CompletedCapture::Resident {
            absolute_origin: work.request.absolute_origin,
            cube,
        });
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn insert_evicted_capture_for_test(&mut self, request: CaptureRequest) {
        Arc::make_mut(&mut self.published).captures.insert(
            request.key,
            CaptureProgress {
                request,
                pending: None,
                completed: Some(CompletedCapture::Evicted),
                last_used: 0,
            },
        );
        self.recorded = Arc::clone(&self.published);
    }

    #[cfg(test)]
    pub(crate) fn contains_capture_record(&self, key: CaptureKey) -> bool {
        self.recorded.captures.contains_key(&key)
    }

    #[cfg(test)]
    pub(crate) fn capture_record_count(&self) -> usize {
        self.recorded.captures.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::World;

    #[test]
    fn probe_face_depth_uses_transient_storage_only_with_tile_savings() {
        use wgpu::TextureUsages as Usage;
        #[cfg(not(target_family = "wasm"))]
        let (device, _) = wgpu::Device::noop(&Default::default());
        for saves in [false, true] {
            let depth = capture_depth_descriptor(128, saves);
            assert_eq!(depth.size, square(128, 1));
            assert_eq!(depth.format, wgpu::TextureFormat::Depth32Float);
            assert_eq!(depth.sample_count, 1);
            assert_eq!(depth.dimension, wgpu::TextureDimension::D2);
            assert_eq!(depth.mip_level_count, 1);
            assert!(depth.view_formats.is_empty());
            let mut usage = Usage::RENDER_ATTACHMENT;
            usage.set(Usage::TRANSIENT_ATTACHMENT, saves);
            assert_eq!(depth.usage, usage);
            #[cfg(not(target_family = "wasm"))]
            assert_eq!(device.create_texture(&depth).usage(), usage);
        }
    }

    #[test]
    fn pruning_retains_only_live_capture_predicates() {
        let mut world = World::new();
        let settings = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
        let removed = world.spawn_empty().id();
        let live = world.spawn_empty().id();
        let world_id = world.id();
        let mut cache = IblCache::default();
        for entity in [removed, live] {
            cache.insert_evicted_capture_for_test(
                CaptureRequest::try_new((world_id, entity), [0.0; 3], settings).unwrap(),
            );
        }
        cache.prune_captures(|_| true, |key| key == (world_id, live));
        assert!(!cache.contains_capture_record((world_id, removed)));
        assert!(cache.contains_capture_record((world_id, live)));
        cache.prune_captures(|_| true, |_| false);
        assert_eq!(cache.capture_record_count(), 0);
    }
}
