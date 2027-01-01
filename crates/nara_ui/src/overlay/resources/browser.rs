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

    fn poll(
        &mut self,
        current: &Arc<UiResources>,
        waker: &Waker,
    ) -> Poll<Result<StagedResources, WgpuRenderError>> {
        let mut cx = Context::from_waker(waker);
        self.future.as_mut().poll(&mut cx).map(|result| {
            result.map(|mut staged| {
                staged.snapshot = current.clone();
                staged
            })
        })
    }
    #[cfg(target_family = "wasm")]
    pub(super) fn new(
        mut staged: StagedResources,
        renderer: &WgpuUiRenderer,
        context: &RenderPassContext<'_>,
        admission: RenderAdmission,
    ) -> Result<Self, WgpuRenderError> {
        // The async transaction borrows its renderer across WebGPU validation. Keep the live
        // renderer and its pass states available while validation owns a candidate renderer.
        // Shader-only reloads probe staged pipelines against the live layout after polling.
        if staged.textures.is_some() {
            let mut candidate = admission
                .budget
                .create_renderer(context.device, context.adapter)?;
            apply_renderer_policy(
                context.device,
                &mut candidate,
                admission.settings,
                admission.budget,
            );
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

#[cfg(target_family = "wasm")]
impl RenderResources {
    pub(super) fn poll_validation(
        &mut self,
        context: &RenderPassContext<'_>,
        mut pending: PendingResources,
        current: &Arc<UiResources>,
    ) -> Result<Option<StagedResources>, WgpuRenderError> {
        let waker = context.gpu_context().callbacks().redraw_waker();
        match pending.poll(current, waker.as_ref().unwrap_or(Waker::noop())) {
            Poll::Ready(result) => result.map(Some),
            Poll::Pending => {
                self.validating.push(pending);
                Err(WgpuRenderError::TargetsBusy)
            }
        }
    }
}

#[cfg(target_family = "wasm")]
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

#[test]
fn pending_validation_completes_under_continuous_frame_rotation() {
    let target = PassTargetKey::new(wgpu::TextureFormat::Rgba8Unorm);
    let snapshot = Arc::new(UiResources::default());
    let mut staged = Some(StagedResources {
        reset_materials: true,
        snapshot: snapshot.clone(),
        targets: HashSet::from([target]),
        pipelines: Vec::new(),
        textures: None,
        renderer: None,
    });
    let mut polls = 0;
    let mut pending = PendingResources {
        snapshot: snapshot.clone(),
        targets: HashSet::from([target]),
        future: Box::pin(std::future::poll_fn(move |_| {
            polls += 1;
            if polls < 8 {
                Poll::Pending
            } else {
                Poll::Ready(Ok(staged.take().unwrap()))
            }
        })),
    };
    let mut resources = RenderResources {
        snapshot: Some(snapshot.clone()),
        targets: pending.targets.clone(),
        ..Default::default()
    };
    let mut current = snapshot.clone();
    for i in 1..=8 {
        let dynamic = Arc::make_mut(&mut current);
        dynamic.frames.insert(
            "camera".into(),
            nara_render_core::RenderImage2d::allocate_handle().unwrap(),
        );
        dynamic.frame_version = Arc::new(());
        assert!(pending.matches_snapshot(&current));
        assert!(resources.refresh_frames(&current, target));
        assert!(Arc::ptr_eq(resources.snapshot.as_ref().unwrap(), &current));
        assert!(Arc::ptr_eq(
            &snapshot.static_resources,
            &current.static_resources
        ));
        match pending.poll(&current, Waker::noop()) {
            Poll::Pending => assert!(i < 8),
            Poll::Ready(result) => {
                assert_eq!(i, 8);
                let stage = result.unwrap();
                assert!(stage.pipelines.is_empty() && stage.textures.is_none());
                assert!(Arc::ptr_eq(&stage.snapshot, &current));
            }
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
impl SurfaceGpu {
    pub(in crate::overlay) fn publish_after_pending_validation(
        &mut self,
        candidate: WgpuUiRenderer,
        target: PassTargetKey,
        updated_budget: crate::overlay::FretBudget,
    ) {
        let snapshot = Arc::new(UiResources::default());
        let mut staged = Some(StagedResources {
            reset_materials: true,
            snapshot: snapshot.clone(),
            targets: HashSet::from([target]),
            pipelines: vec![],
            textures: None,
            renderer: Some(candidate),
        });
        let mut first = true;
        let mut pending = PendingResources {
            snapshot: snapshot.clone(),
            targets: HashSet::from([target]),
            future: Box::pin(std::future::poll_fn(move |_| {
                if std::mem::take(&mut first) {
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(staged.take().unwrap()))
                }
            })),
        };
        assert!(pending.poll(&snapshot, Waker::noop()).is_pending());
        self.apply_settings(Default::default(), updated_budget);
        assert!(self.resources.snapshot.is_none());
        let Poll::Ready(stage) = pending.poll(&snapshot, Waker::noop()) else {
            panic!("validation did not finish")
        };
        let mut doc = UiDocument::from_fretb(
            include_bytes!("../../../tests/fixtures/overlay_text.fretb"),
            "Hud",
        )
        .unwrap();
        self.publish_resources(&mut doc, Some(stage.unwrap()), None)
            .unwrap();
    }
}
