use std::task::{Poll, Waker};
#[cfg(any(target_family = "wasm", test))]
use std::{future::Future, pin::Pin, task::Context};

use nara_render_core::gpu::WgpuRenderError;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;

#[cfg(any(target_family = "wasm", test))]
pub(in crate::gpu) type Validation = Pin<Box<dyn Future<Output = Result<(), WgpuRenderError>>>>;

pub(super) enum ValidationState<T> {
    Ready(Result<T, WgpuRenderError>),
    #[cfg(any(target_family = "wasm", test))]
    Pending(T, Validation),
}

impl<T> ValidationState<T> {
    pub(super) fn start(
        device: &wgpu::Device,
        create: impl FnOnce() -> Result<T, WgpuRenderError>,
    ) -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Ready(validate_custom_pipeline(device, create).and_then(|result| result))
        }
        #[cfg(target_family = "wasm")]
        {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let result = create();
            let validation = scope.pop();
            match result {
                Ok(group) => Self::Pending(
                    group,
                    Box::pin(async move {
                        validation.await.map_or(Ok(()), |error| {
                            Err(WgpuRenderError::Validation(error.to_string()))
                        })
                    }),
                ),
                Err(error) => Self::Ready(Err(error)),
            }
        }
    }

    pub(super) fn poll(self, waker: Option<&Waker>) -> Self {
        match self {
            #[cfg(any(target_family = "wasm", test))]
            Self::Pending(value, mut validation) => {
                let mut context = Context::from_waker(waker.unwrap_or_else(|| Waker::noop()));
                match validation.as_mut().poll(&mut context) {
                    Poll::Pending => Self::Pending(value, validation),
                    Poll::Ready(result) => Self::Ready(result.map(|()| value)),
                }
            }
            ready => {
                let _ = waker;
                ready
            }
        }
    }
}

/// One entity's last draw-ready material. Validation belongs to the shared pipeline cache.
pub(super) struct Promotion<T> {
    pub(super) active: Option<T>,
    pub(super) rejection: Option<WgpuRenderError>,
}

impl<T> Default for Promotion<T> {
    fn default() -> Self {
        Self {
            active: None,
            rejection: None,
        }
    }
}

impl<T> Promotion<T> {
    pub(super) fn apply(&mut self, candidate: Poll<Result<T, WgpuRenderError>>) {
        self.rejection = None;
        match candidate {
            Poll::Ready(Ok(ready)) => self.active = Some(ready),
            Poll::Ready(Err(error)) => self.rejection = Some(error),
            Poll::Pending => {}
        }
    }
}

pub(super) fn resource_readiness<T>(
    result: Result<T, WgpuRenderError>,
) -> Poll<Result<T, WgpuRenderError>> {
    match result {
        Err(WgpuRenderError::TargetsBusy) => Poll::Pending,
        ready => Poll::Ready(ready),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        future::poll_fn,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::Wake,
    };

    use crate::material::{Material3d, MaterialParameters};

    use super::*;

    #[derive(Clone, Debug, PartialEq, MaterialParameters)]
    struct Parameters {
        #[material(id = "surface.tint")]
        tint: f32,
    }

    #[derive(Default)]
    struct Signal {
        ready: bool,
        waker: Option<Waker>,
    }

    #[derive(Default)]
    struct Redraws(AtomicUsize);

    impl Wake for Redraws {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn parameter_edits_keep_the_pending_pipeline_and_promote_the_latest_values() {
        let mut material = Material3d::from_parameters(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(material_parameters.tint); }",
            &Parameters { tint: 0.0 },
        ).unwrap();
        let old = material.clone();
        let digest = material.digest();
        let mut promotion = Promotion {
            active: Some(old.clone()),
            rejection: None,
        };
        let signal = Rc::new(RefCell::new(Signal::default()));
        let future = {
            let signal = Rc::clone(&signal);
            poll_fn(move |cx| {
                let mut signal = signal.borrow_mut();
                if signal.ready {
                    Poll::Ready(Ok(()))
                } else {
                    signal.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
        };
        let redraws = Arc::new(Redraws::default());
        let waker = Waker::from(Arc::clone(&redraws));
        let mut validation = ValidationState::Pending(digest, Box::pin(future));
        for tint in [0.25, 0.5, 0.75] {
            material.set_parameters(&Parameters { tint }).unwrap();
            assert_eq!(material.digest(), digest);
            validation = validation.poll(Some(&waker));
            assert!(matches!(validation, ValidationState::Pending(..)));
            promotion.apply(Poll::Pending);
            assert_eq!(
                promotion.active.as_ref().unwrap().material_gen(),
                old.material_gen()
            );
        }
        signal.borrow_mut().ready = true;
        let registered = signal
            .borrow_mut()
            .waker
            .take()
            .expect("validation registered a waker");
        assert!(registered.will_wake(&waker));
        registered.wake();
        assert_eq!(redraws.0.load(Ordering::Relaxed), 1);
        assert!(
            matches!(validation.poll(Some(&waker)), ValidationState::Ready(Ok(key)) if key == material.digest())
        );
        let latest = material.material_gen();
        promotion.apply(Poll::Ready(Ok(material)));
        let active = promotion.active.unwrap();
        assert_eq!(active.material_gen(), latest);
        assert_eq!(active.read_parameters::<Parameters>().unwrap().tint, 0.75);
    }

    #[test]
    fn staging_holds_last_good_and_permanent_backend_errors_are_recorded() {
        let mut promotion = Promotion {
            active: Some(1),
            rejection: None,
        };
        promotion.apply(resource_readiness(Err(WgpuRenderError::TargetsBusy)));
        assert_eq!(promotion.active, Some(1));
        assert!(promotion.rejection.is_none());
        promotion.apply(resource_readiness(Ok(2)));
        assert_eq!(promotion.active, Some(2));
        promotion.apply(resource_readiness(Err(WgpuRenderError::InvalidTarget(
            "array shape",
        ))));
        assert_eq!(promotion.active, Some(2));
        assert!(matches!(
            promotion.rejection,
            Some(WgpuRenderError::InvalidTarget("array shape"))
        ));
    }
}
