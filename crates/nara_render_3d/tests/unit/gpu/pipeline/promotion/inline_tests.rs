#[cfg(feature = "shader-reflect")]
use std::{
    cell::RefCell,
    future::poll_fn,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Wake, Waker},
};

#[cfg(feature = "shader-reflect")]
use crate::material::{MaterialParameters, ShaderMaterial3d};

use super::*;

#[cfg(feature = "shader-reflect")]
#[derive(Clone, Debug, PartialEq, MaterialParameters)]
struct Parameters {
    #[material(id = "surface.tint")]
    tint: f32,
}

#[cfg(feature = "shader-reflect")]
#[derive(Default)]
struct Signal {
    ready: bool,
    waker: Option<Waker>,
}

#[cfg(feature = "shader-reflect")]
#[derive(Default)]
struct Redraws(AtomicUsize);

#[cfg(feature = "shader-reflect")]
impl Wake for Redraws {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn parameter_edits_keep_the_pending_pipeline_and_promote_the_latest_values() {
    let mut material = ShaderMaterial3d::from_parameters(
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
    let mut validation = ValidationState::pending(digest, Box::pin(future));
    for tint in [0.25, 0.5, 0.75] {
        material.set_parameters(&Parameters { tint }).unwrap();
        assert_eq!(material.digest(), digest);
        let _ = validation.poll(0, Some(&waker));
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
    // The shared validation waker forwards completion to the latest redraw request.
    registered.wake();
    assert_eq!(redraws.0.load(Ordering::Relaxed), 1);
    assert!(
        matches!(validation.poll(1,Some(&waker)), Poll::Ready(Ok(key)) if *key == material.digest())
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
