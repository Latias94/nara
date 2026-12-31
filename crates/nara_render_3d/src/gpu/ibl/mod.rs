//! Device-local image-based lighting and reflection probes. The graph lends radiance scratch,
//! and the scene renderer rasterizes the requested faces without owning their residency.

use crate::gpu::GpuResult;
mod atlas;
mod baker;
pub(super) use baker::supported;
mod cache;
mod capture;
mod environment_map;
mod reflections;

use nara_core::Vec3;
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId, gpu::RenderPassContext,
};

pub(super) use cache::{
    AtmosphericEnvironment, IblBindings, IblSource, VIEW_LAYOUT_ENTRIES, radiance_descriptor,
};
pub(super) use capture::{CaptureRequest, CaptureWork};
pub use environment_map::{
    EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d, RadianceMap,
};
pub(super) use reflections::{
    AmbientCube, AmbientExtractor, AmbientGridIssues, Environments, IrradianceExtractor,
    IrradianceProbe, Probe, ProbeBinding, ProbeBufferLayout, ProbeInputs, ReflectionExtractor,
};

#[cfg(all(test, not(target_family = "wasm")))]
pub(super) use {
    cache::IblCache, capture::FILTERED_CUBE_BYTES,
    reflections::capture_cache_restarts_both_modes_on_a_domain_change_and_retries,
};

/// Shares baked products across submissions, but packs a fresh probe table per target.
#[derive(Default)]
pub(super) struct IblRenderer {
    cache: cache::IblCache,
    batch_pinned: bool,
    probes: reflections::ProbeBuffer,
}

impl IblRenderer {
    pub(super) fn set_capture_budget(&mut self, bytes: u64) {
        self.cache.capture_budget = Some(bytes);
    }

    pub(super) fn begin_frame(&mut self) {
        self.batch_pinned = false;
        self.cache.begin_frame();
    }

    pub(super) fn pin_batch<'a>(
        &mut self,
        device: &wgpu::Device,
        scenes: impl Iterator<Item = &'a super::scene::CapturedScene>,
    ) {
        if self.batch_pinned {
            return;
        }
        // Graph planning has frozen every target's atmospheric selection before the first bake.
        for scene in scenes {
            let environments = scene.environments(device, Some(self));
            self.cache
                .batch_keys
                .extend(environments.keys().iter().cloned());
        }
        self.batch_pinned = true;
    }

    pub(super) fn begin_target(&mut self) {
        self.probes.clear_target();
    }

    pub(super) fn abort_frame(&mut self) {
        self.batch_pinned = false;
        self.cache.abort_frame();
        self.probes.clear_target();
    }

    pub(super) fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if submitted {
            self.cache.submitted(frame);
        } else {
            self.discard(
                frame.target().logical_id(),
                Some(frame.presentation_stamp()),
            );
        }
    }

    pub(super) fn discard(&mut self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        self.cache.discard(target, stamp);
    }

    pub(super) fn discard_matching(&mut self, predicate: impl FnMut(RenderTarget) -> bool) {
        self.cache.discard_matching(predicate);
    }

    pub(super) fn bake_environments<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scratch: &wgpu::Texture,
        environments: &'a Environments,
        camera: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
    ) -> GpuResult {
        for source in environments.sources(camera) {
            self.cache
                .bake(context, source, scratch, environments.keys())?;
        }
        Ok(())
    }

    /// Restore completed captures before assigning cluster indices. Upload uses the same order.
    pub(super) fn resolve_probes<'a>(
        &'a mut self,
        context: &mut RenderPassContext<'_>,
        environments: &'a Environments,
    ) -> GpuResult<impl Iterator<Item = &'a Probe> + Clone + use<'a>> {
        for request in environments.captures() {
            self.cache
                .restore_capture(context, request.key(), environments.keys())?;
        }
        Ok(environments.ready_probes(&self.cache))
    }

    pub(super) fn view_bindings<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: RenderViewId,
        inputs: ProbeInputs<'a>,
        enabled: bool,
        camera: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
    ) -> GpuResult<(IblBindings, ProbeBinding)> {
        let probes = self
            .probes
            .upload(context, &mut self.cache, inputs, &camera)?;
        Ok((self.cache.bindings(context, camera(view), enabled)?, probes))
    }

    pub(super) fn ambient_coverage(&self, view: usize) -> (usize, bool) {
        (
            self.probes.ambient_counts[view],
            self.probes.ambient_dropped & (1 << view) != 0,
        )
    }

    /// LOD selection and pass planning must use the same origin locked across amortized faces.
    pub(super) fn planned_captures<'a>(
        renderer: Option<&'a Self>,
        probes: impl Iterator<Item = &'a Probe>,
    ) -> impl Iterator<Item = (CaptureRequest, Vec3, std::ops::Range<u32>)> {
        let cache = renderer.map(|ibl| &ibl.cache);
        probes
            .filter_map(Probe::dynamic_capture)
            .filter_map(move |capture| {
                let (request, faces) = cache::IblCache::plan_capture(cache, capture.request())?;
                Some((
                    request,
                    capture.local_origin(request.absolute_origin()),
                    faces,
                ))
            })
    }

    pub(super) fn prepare_captures(
        &mut self,
        context: &mut RenderPassContext<'_>,
        environments: &Environments,
    ) -> Vec<(CaptureWork, Vec3)> {
        environments
            .probes()
            .filter_map(Probe::dynamic_capture)
            .filter_map(|capture| {
                let work = self.cache.prepare_capture(context, capture.request())?;
                let origin = capture.local_origin(work.request.absolute_origin());
                Some((work, origin))
            })
            .collect()
    }

    /// Capture faces never sample the target atlas or other probes.
    pub(super) fn capture_bindings(
        &mut self,
        context: &mut RenderPassContext<'_>,
    ) -> GpuResult<(IblBindings, ProbeBinding)> {
        Ok((
            self.cache.capture_bindings(context)?,
            self.probes.empty(context),
        ))
    }

    pub(super) fn finish_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        work: CaptureWork,
        scratch: &wgpu::Texture,
    ) -> GpuResult {
        self.cache.finish_capture(context, &work, scratch)
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn cache_mut(&mut self) -> &mut IblCache {
        &mut self.cache
    }
}
