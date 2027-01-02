//! HDR effects driven by camera components and the graph's resolved 3D attachments.

mod kernel;
pub use kernel::reconstruction::BuiltinReconstruction;
#[cfg(test)]
#[path = "../../tests/unit/camera_optics.rs"]
mod tests;

use nara_core::Mat4;
use nara_ecs::World;
use nara_render_core::gpu::{ReconstructionMode, RenderDomain, ResolvedViewPlan};
use nara_render_data_3d::{
    DepthOfFieldSettings, MotionBlurSettings, MotionVectors3d, SsrSettings, TaaSettings,
};
use std::sync::Mutex;

use nara_render_core::{
    Extent2d, RenderFramePacket, RenderViewId, ViewDimension, ViewportRect,
    gpu::{
        GpuCapabilitiesSummary, GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext,
        ViewFrameContext3d, WgpuRenderError,
    },
};

use kernel::{CameraTexture, CameraUniform, Kernel, NativeKernel};
use nara_render_core::gpu::post_process::{
    HDR_SCENE_FORMAT, MOTION_VECTORS_DEMAND, PostProcessInvocation, PostProcessPass,
    PostProcessViewScope, PreparedViews,
};

mod depth_of_field;
mod motion_blur;
mod rcas;
mod ssr;

pub use depth_of_field::DepthOfFieldPass;
#[cfg(test)]
use depth_of_field::{coc_radius_scale, tilt_parameters};
pub use motion_blur::MotionBlurPass;
pub use rcas::RcasPass;
pub(crate) use ssr::SsrCommits;
pub use ssr::{SsrPass, SsrRuntimeStatus, SsrTracingBackend};

const SSR_STORAGE_TEXTURE_BINDINGS: u32 = 1;

fn supports_effect(
    kernel: Kernel,
    format: wgpu::TextureFormat,
    capabilities: GpuCapabilitiesSummary,
) -> bool {
    format == HDR_SCENE_FORMAT
        && (!matches!(kernel, Kernel::Ssr)
            || capabilities.supports_compute_storage_textures_count(SSR_STORAGE_TEXTURE_BINDINGS))
}

/// All camera effects share one preparation and recording lifecycle. Only resources needed
/// during recording belong in the per-invocation snapshot.
struct CameraPostAdapter<S, const N: usize, State = ()> {
    labels: [&'static str; N],
    optional: Option<&'static str>,
    prepared: PreparedViews<S>,
    kernel: NativeKernel,
    state: State,
    planned_history: Mutex<Vec<(RenderViewId, Option<Extent2d>)>>,
}

impl<S, const N: usize, State> CameraPostAdapter<S, N, State> {
    const fn build(
        labels: [&'static str; N],
        optional: Option<&'static str>,
        kind: Kernel,
        state: State,
    ) -> Self {
        Self {
            labels,
            optional,
            prepared: PreparedViews::new(),
            kernel: NativeKernel::new(kind),
            state,
            planned_history: Mutex::new(Vec::new()),
        }
    }
}

type Plan = Vec<PooledTextureDescriptor>;
type History = Vec<(&'static str, PooledTextureDescriptor)>;
trait CameraEffect<S> {
    const KIND: Kernel;
    const LABEL: &'static str;
    const DEMANDS: &'static [&'static str] = &[];
    type Settings: nara_ecs::Component + Copy;
    fn resolve<'a>(
        world: &'a World,
        _frame: &'a RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<&'a Self::Settings> {
        world.get::<Self::Settings>(view.camera_entity)
    }
    fn plan_reconstruction(
        &self,
        _world: &World,
        _view: &nara_render_core::ExtractedView,
        _plan: &ResolvedViewPlan,
    ) -> bool {
        true
    }
    fn active(settings: &Self::Settings) -> bool;
    fn capture(world: &World, settings: Self::Settings) -> S;
    fn scratch(
        &self,
        _settings: Self::Settings,
        _extent: Extent2d,
        _gpu: &GpuContext,
    ) -> Option<Plan> {
        Some(Vec::new())
    }
    fn history(_extent: Extent2d) -> History {
        Vec::new()
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: S,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError>;
    fn inputs_available(&self, hdr: bool, depth: bool) -> bool {
        hdr && depth
    }
    fn missing_inputs(&self) {}
    fn abort(&mut self) {}
    fn reset(&mut self) {}
}

impl<S: 'static, State: 'static, const N: usize> PostProcessPass for CameraPostAdapter<S, N, State>
where
    Self: CameraEffect<S> + nara_render_core::gpu::post_process::MaybeSend,
{
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
        Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
    }
    fn overwrites_viewport(&self) -> bool {
        true
    }
    fn required_view_transients(&self) -> &[&'static str] {
        &self.labels
    }
    fn optional_view_transient(&self) -> Option<&'static str> {
        self.optional
    }
    fn view_demands(&self) -> &'static [&'static str] {
        Self::DEMANDS
    }
    fn history_textures(&self, view: &nara_render_core::ExtractedView) -> History {
        lock(&self.planned_history)
            .iter()
            .rev()
            .find(|(id, _)| *id == view.id)
            .map_or(Some(view.viewport.extent()), |(_, size)| *size)
            .map_or_else(Vec::new, Self::history)
    }
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        let velocity = Self::DEMANDS.contains(&MOTION_VECTORS_DEMAND);
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter(|view| {
                    view.dimension() == ViewDimension::ThreeD
                        && Self::resolve(world, frame, view).is_some_and(Self::active)
                        && (!velocity
                            || world
                                .get::<MotionVectors3d>(view.camera_entity)
                                .is_none_or(|m| m.enabled))
                })
                .map(|view| view.id)
                .collect(),
        )
    }
    fn render_domain(&self) -> Option<RenderDomain> {
        Some(if matches!(Self::KIND, Kernel::Ssr) {
            RenderDomain::Render
        } else {
            RenderDomain::Display
        })
    }
    fn plan_resolved_view(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        invocation: PostProcessInvocation<'_>,
        plan: Option<&ResolvedViewPlan>,
    ) -> Result<Option<Plan>, WgpuRenderError> {
        if let (Some(plan), Some(view)) = (plan, invocation.view) {
            if !self.plan_reconstruction(world, view, plan) {
                return Ok(None);
            }
            if matches!(Self::KIND, Kernel::Ssr) {
                lock(&self.planned_history)
                    .push((view.id, Some(plan.resolution.render_allocation)));
            }
        } else if matches!(Self::KIND, Kernel::Rcas) {
            return Ok(None);
        }
        self.plan_view_with_gpu(world, frame, output, gpu, invocation)
    }
    fn plan_view_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Plan>, WgpuRenderError> {
        let Some(view) = invocation.view.filter(|v| v.mapping_3d().is_some()) else {
            return Ok(None);
        };
        let Some(&settings) = Self::resolve(world, frame, view).filter(|s| Self::active(s)) else {
            return Ok(None);
        };
        let hdr = output.sample_count == 1
            && output
                .usage
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            && supports_effect(Self::KIND, output.format, gpu.capabilities());
        if !self.inputs_available(hdr, crate::supports_resolved_depth(gpu))
            || !Self::KIND.supports(gpu)
        {
            return Ok(None);
        }
        Ok(self.scratch(settings, view.viewport.extent(), gpu))
    }
    fn begin_planning(&mut self) {
        self.prepared.clear();
        lock(&self.planned_history).clear();
        self.kernel.begin_planning();
    }
    fn begin_frame(&mut self) {
        self.prepared.clear();
        self.kernel.begin_frame();
    }
    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        if let Some(&settings) = invocation
            .view
            .and_then(|view| Self::resolve(world, frame, view))
        {
            self.prepared
                .push(frame, invocation, Self::capture(world, settings));
        }
    }
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let settings = self.prepared.take(context)?;
        let (id, view) =
            crate::camera_view(context, graph, matches!(Self::KIND, Kernel::Ssr), N != 0)
                .inspect_err(|_| self.missing_inputs())?;
        context.record_scope(Self::LABEL, |context| {
            self.record_view(context, graph, id, settings, view)
        })
    }
    fn abort_frame(&mut self) {
        self.prepared.clear();
        self.kernel.abort_frame();
        self.abort();
    }
    fn clear_caches(&mut self) {
        self.prepared.clear();
        self.kernel.clear();
        self.abort();
        self.reset();
    }
}

macro_rules! delegate_camera_post_pass {
    ($ty:ty) => {
        impl PostProcessPass for $ty {
            #[cfg(not(target_family = "wasm"))]
            fn pipelined_transfer(
                &self,
            ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
                Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
            }
            fn overwrites_viewport(&self) -> bool {
                self.0.overwrites_viewport()
            }
            fn required_view_transients(&self) -> &[&'static str] {
                self.0.required_view_transients()
            }
            fn optional_view_transient(&self) -> Option<&'static str> {
                self.0.optional_view_transient()
            }
            fn view_demands(&self) -> &'static [&'static str] {
                self.0.view_demands()
            }
            fn history_textures(&self, view: &nara_render_core::ExtractedView) -> History {
                self.0.history_textures(view)
            }
            fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
                self.0.view_scope(world, frame)
            }
            fn render_domain(&self) -> Option<RenderDomain> {
                self.0.render_domain()
            }
            fn plan_resolved_view(
                &self,
                world: &World,
                frame: &RenderFramePacket,
                output: PooledTextureDescriptor,
                gpu: &GpuContext,
                invocation: PostProcessInvocation<'_>,
                plan: Option<&ResolvedViewPlan>,
            ) -> Result<Option<Plan>, WgpuRenderError> {
                self.0
                    .plan_resolved_view(world, frame, output, gpu, invocation, plan)
            }
            fn plan_view_with_gpu(
                &self,
                world: &World,
                frame: &RenderFramePacket,
                output: PooledTextureDescriptor,
                gpu: &GpuContext,
                invocation: PostProcessInvocation<'_>,
            ) -> Result<Option<Plan>, WgpuRenderError> {
                self.0
                    .plan_view_with_gpu(world, frame, output, gpu, invocation)
            }
            fn begin_planning(&mut self) {
                self.0.begin_planning();
            }
            fn begin_frame(&mut self) {
                self.0.begin_frame();
            }
            fn prepare_view(
                &mut self,
                world: &World,
                frame: &RenderFramePacket,
                invocation: PostProcessInvocation<'_>,
            ) {
                self.0.prepare_view(world, frame, invocation);
            }
            fn record(
                &mut self,
                context: &mut RenderPassContext<'_>,
                graph: GraphPass<'_>,
            ) -> Result<(), WgpuRenderError> {
                self.0.record(context, graph)
            }
            fn abort_frame(&mut self) {
                self.0.abort_frame();
            }
            fn clear_caches(&mut self) {
                self.0.clear_caches();
            }
        }
    };
}
use delegate_camera_post_pass;

fn lock<T: Default>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| {
        let mut guard = error.into_inner();
        *guard = T::default();
        mutex.clear_poison();
        guard
    })
}

fn bounded(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        min
    }
}
