use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use super::*;

pub(super) struct PendingResources {
    snapshot: Arc<UiResources>,
    pub(super) targets: HashSet<PassTargetKey>,
    future: Pin<Box<dyn Future<Output = Result<StagedResources, WgpuRenderError>>>>,
}

impl PendingResources {
    pub(super) fn matches_snapshot(&self, snapshot: &Arc<UiResources>) -> bool {
        self.snapshot.same_static_resources(snapshot)
    }

    pub(super) fn new(
        mut staged: StagedResources,
        renderer: &WgpuUiRenderer,
        context: &RenderPassContext<'_>,
        settings: crate::UiTextRenderSettings,
    ) -> Result<Self, WgpuRenderError> {
        // The async transaction borrows its renderer across WebGPU validation. Keep the live
        // renderer and its pass states available while validation owns a candidate renderer.
        if staged.textures.is_some() {
            let mut candidate =
                WgpuUiRenderer::new(context.device, context.adapter).map_err(validation)?;
            apply_text_render_settings(&mut candidate, settings);
            staged.renderer = Some(candidate);
        }
        let snapshot = Arc::clone(&staged.snapshot);
        let targets = staged.targets.clone();
        let device = context.device.clone();
        let layout = staged
            .renderer
            .as_ref()
            .unwrap_or(renderer)
            .material_layout()
            .clone();
        let future = Box::pin(validate(staged, device, layout));
        Ok(Self {
            snapshot,
            targets,
            future,
        })
    }
}

impl RenderResources {
    pub(super) fn poll_validation(
        &mut self,
        context: &RenderPassContext<'_>,
        mut pending: PendingResources,
    ) -> Result<Option<StagedResources>, WgpuRenderError> {
        let waker = context.gpu_context().callbacks().redraw_waker();
        let mut cx = Context::from_waker(waker.as_ref().unwrap_or(Waker::noop()));
        match pending.future.as_mut().poll(&mut cx) {
            Poll::Ready(result) => result.map(Some),
            Poll::Pending => {
                self.validating.push(pending);
                Err(WgpuRenderError::TargetsBusy)
            }
        }
    }
}

async fn validate(
    mut staged: StagedResources,
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
) -> Result<StagedResources, WgpuRenderError> {
    if let (Some(renderer), Some(textures)) = (&mut staged.renderer, &staged.textures) {
        let mut transaction = renderer.texture_transaction();
        for (id, desc) in textures.descriptors() {
            transaction
                .stage_async(id, Some(desc))
                .await
                .map_err(validation)?;
        }
        transaction.commit().map_err(validation)?;
    }
    if !staged.snapshot.shaders.is_empty() {
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        staged.pipelines = staged.create_pipelines(&device, &layout);
        let validation = validation.pop();
        let internal = internal.pop();
        let memory = memory.pop();
        if let Some(error) = validation.await.or(internal.await).or(memory.await) {
            return Err(super::validation(error));
        }
    }
    Ok(staged)
}
