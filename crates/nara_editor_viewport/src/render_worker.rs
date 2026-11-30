use std::{
    sync::{Arc, mpsc},
    thread,
    time::Instant,
};

use futures_channel::oneshot;
use nara_ecs::World;
use nara_editor_gizmo::{EditorOverlayPass, OverlayFrame, OverlayState};
use nara_render_2d::{
    gpu::SpriteTilePass,
    sprite_render::{SpriteRenderStats, batching::SpriteBatches},
};
use nara_render_core::gpu::{
    GpuContext, RenderInput, RenderReport, Renderer, TextureCacheStats, WgpuImageOutput,
    WgpuRenderError,
};
use open_gpui_wgpu::SharedWgpuContext;

use super::{NaraDeviceErrors, ViewportError};

pub struct RenderedViewport {
    pub(super) output: WgpuImageOutput,
    pub(super) report: RenderReport,
    pub(super) texture_cache: TextureCacheStats,
    pub(super) extraction: SpriteRenderStats,
    submitted_at: Instant,
}

impl RenderedViewport {
    #[must_use]
    pub const fn submitted_at(&self) -> Instant {
        self.submitted_at
    }
}

struct RenderRequest {
    input: RenderInput,
    sprites: SpriteBatches,
    overlay: OverlayFrame,
    extraction: SpriteRenderStats,
    completion: oneshot::Sender<Result<RenderedViewport, ViewportError>>,
}

pub(super) struct RenderWorker(mpsc::SyncSender<RenderRequest>);

impl RenderWorker {
    pub(super) fn new(shared: SharedWgpuContext) -> Result<Self, ViewportError> {
        let (send, receive) = mpsc::sync_channel::<RenderRequest>(1);
        thread::Builder::new()
            .name("nara-editor-viewport".into())
            .spawn(move || {
                let (mut renderer, overlay) = match create_renderer(&shared) {
                    Ok(renderer) => renderer,
                    Err(error) => {
                        if let Ok(request) = receive.recv() {
                            let _ = request.completion.send(Err(error.into()));
                        }
                        return;
                    }
                };
                let mut world = World::new();
                while let Ok(request) = receive.recv() {
                    // The authored preview currently extracts unlit sprites. The packet captures
                    // view and target settings; these batches are the sprite pass's only input.
                    world.insert_resource(request.sprites);
                    overlay.update(request.overlay);
                    let result = renderer
                        .render_to_image(&world, &request.input)
                        .map(|(output, report)| RenderedViewport {
                            output,
                            report,
                            texture_cache: renderer.texture_cache_stats(),
                            extraction: request.extraction,
                            submitted_at: Instant::now(),
                        })
                        .map_err(|error| match error {
                            WgpuRenderError::TargetsBusy => ViewportError::TargetsBusy,
                            error => error.into(),
                        });
                    let _ = request.completion.send(result);
                }
            })
            .map_err(ViewportError::StartRenderer)?;
        Ok(Self(send))
    }

    pub(super) fn render(
        &self,
        input: RenderInput,
        sprites: SpriteBatches,
        overlay: OverlayFrame,
        extraction: SpriteRenderStats,
    ) -> Result<impl Future<Output = Result<RenderedViewport, ViewportError>> + use<>, ViewportError>
    {
        let (completion, result) = oneshot::channel();
        self.0
            .try_send(RenderRequest {
                input,
                sprites,
                overlay,
                extraction,
                completion,
            })
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => ViewportError::RenderAlreadyQueued,
                mpsc::TrySendError::Disconnected(_) => ViewportError::RendererClosed,
            })?;
        Ok(async move { result.await.map_err(|_| ViewportError::RendererClosed)? })
    }
}

fn create_renderer(
    shared: &SharedWgpuContext,
) -> Result<(Renderer, OverlayState), WgpuRenderError> {
    let mut renderer = Renderer::new(GpuContext::from_shared(
        shared.instance_handle().clone(),
        shared.adapter().clone(),
        shared.device().clone(),
        shared.queue().clone(),
        Arc::new(NaraDeviceErrors(Arc::clone(shared.errors()))),
    ));
    SpriteTilePass::register(renderer.passes_mut())?;
    let (pass, overlay) = EditorOverlayPass::new();
    pass.register(renderer.passes_mut())?;
    Ok((renderer, overlay))
}
