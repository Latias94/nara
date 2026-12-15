use std::{
    cell::RefCell,
    future::poll_fn,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, Wake, Waker},
};

use nara_render_core::gpu::WgpuRenderError;

use super::super::promotion::ValidationState;

#[derive(Default)]
struct Completion {
    polls: u32,
    result: Option<Result<(), WgpuRenderError>>,
    waker: Option<Waker>,
}

impl Completion {
    fn pending(value: u32) -> (Rc<RefCell<Self>>, ValidationState<u32>) {
        let completion = Rc::new(RefCell::new(Self::default()));
        let signal = Rc::clone(&completion);
        let validation = poll_fn(move |context| {
            let mut signal = signal.borrow_mut();
            signal.polls += 1;
            if let Some(result) = signal.result.take() {
                Poll::Ready(result)
            } else {
                signal.waker = Some(context.waker().clone());
                Poll::Pending
            }
        });
        (
            completion,
            ValidationState::pending(value, Box::pin(validation)),
        )
    }

    fn settle(completion: &RefCell<Self>, result: Result<(), WgpuRenderError>) {
        let waker = {
            let mut completion = completion.borrow_mut();
            completion.result = Some(result);
            completion.waker.take().unwrap()
        };
        waker.wake();
    }
}

#[derive(Default)]
struct Redraws(AtomicUsize);

impl Wake for Redraws {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn pending_validation_waits_for_completion_and_uses_the_latest_redraw_waker() {
    let (signal, mut state) = Completion::pending(42);
    let first = Arc::new(Redraws::default());
    let latest = Arc::new(Redraws::default());
    let first_waker = Waker::from(Arc::clone(&first));
    let latest_waker = Waker::from(Arc::clone(&latest));

    assert!(matches!(state.poll(0, None), Poll::Pending));
    assert!(matches!(state.poll(0, Some(&first_waker)), Poll::Pending));
    assert!(matches!(state.poll(0, Some(&latest_waker)), Poll::Pending));
    assert_eq!(signal.borrow().polls, 1);
    Completion::settle(&signal, Ok(()));
    assert_eq!(first.0.load(Ordering::Relaxed), 0);
    assert_eq!(latest.0.load(Ordering::Relaxed), 1);
    assert!(matches!(
        state.poll(0, Some(&latest_waker)),
        Poll::Ready(Ok(&42))
    ));
    assert!(matches!(state.poll(0, None), Poll::Ready(Ok(&42))));
}

#[test]
fn rejected_async_candidate_never_becomes_draw_ready() {
    let (signal, mut state) = Completion::pending(42);
    let redraws = Arc::new(Redraws::default());
    let waker = Waker::from(Arc::clone(&redraws));

    assert!(matches!(state.poll(0, Some(&waker)), Poll::Pending));
    Completion::settle(
        &signal,
        Err(WgpuRenderError::Validation("invalid candidate".into())),
    );
    assert_eq!(redraws.0.load(Ordering::Relaxed), 1);
    for _ in 0..3 {
        assert!(matches!(
            state.poll(0, Some(&waker)),
            Poll::Ready(Err(WgpuRenderError::Validation(message))) if message == "invalid candidate"
        ));
    }
}
