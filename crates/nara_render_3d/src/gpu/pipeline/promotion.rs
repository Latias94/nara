use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use nara_ecs::Entity;
use nara_render_core::gpu::{GpuEpoch, WgpuRenderError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fence {
    pub epoch: GpuEpoch,
    pub entity: Entity,
    pub generation: u64,
    pub digest: [u8; 32],
}

pub(super) type Validation = Pin<Box<dyn Future<Output = Result<(), WgpuRenderError>>>>;

struct Pending<T> {
    fence: Fence,
    group: T,
    validation: Validation,
}

pub(super) struct Promotion<T> {
    latest: Option<Fence>,
    pub active: Option<(Fence, T)>,
    pending: Option<Pending<T>>,
    pub rejection: Option<WgpuRenderError>,
}

impl<T> Default for Promotion<T> {
    fn default() -> Self {
        Self {
            latest: None,
            active: None,
            pending: None,
            rejection: None,
        }
    }
}

impl<T> Promotion<T> {
    pub fn request(&mut self, fence: Fence) {
        if self.latest == Some(fence) {
            return;
        }
        if self
            .latest
            .is_some_and(|old| old.epoch != fence.epoch || old.entity != fence.entity)
        {
            self.active = None;
        }
        self.latest = Some(fence);
        self.pending = None;
        self.rejection = None;
    }

    pub fn needs_candidate(&mut self, covers: impl Fn(&T) -> bool) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !covers(&pending.group))
        {
            self.pending = None;
        }
        self.pending.is_none()
            && self.rejection.is_none()
            && !self
                .active
                .as_ref()
                .is_some_and(|(fence, group)| self.latest == Some(*fence) && covers(group))
    }

    #[cfg(any(target_family = "wasm", test))]
    pub fn start(&mut self, fence: Fence, group: T, validation: Validation) {
        if self.latest == Some(fence) {
            self.pending = Some(Pending {
                fence,
                group,
                validation,
            });
        }
    }

    pub fn poll(&mut self) -> bool {
        let Some(mut pending) = self.pending.take() else {
            return false;
        };
        let mut context = Context::from_waker(Waker::noop());
        match pending.validation.as_mut().poll(&mut context) {
            Poll::Pending => {
                self.pending = Some(pending);
                false
            }
            Poll::Ready(result) => self.finish(pending.fence, result.map(|()| pending.group)),
        }
    }

    pub fn finish(&mut self, fence: Fence, result: Result<T, WgpuRenderError>) -> bool {
        if self.latest != Some(fence) {
            return false;
        }
        match result {
            Ok(group) => {
                self.active = Some((fence, group));
                true
            }
            Err(error) => {
                self.rejection = Some(error);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, future::poll_fn, rc::Rc};

    use nara_render_core::{gpu::DeviceLifecycle, material::MaterialLayoutTier};

    use super::*;

    const PASSES: [&str; 4] = ["mesh", "depth", "shadow", "outline"];
    type Group = [(&'static str, u64); PASSES.len()];

    fn group(generation: u64) -> Group {
        PASSES.map(|pass| (pass, generation))
    }

    fn epoch() -> GpuEpoch {
        DeviceLifecycle::default().begin_request().unwrap()
    }

    fn fence(epoch: GpuEpoch, generation: u64) -> Fence {
        Fence {
            epoch,
            entity: Entity::PLACEHOLDER,
            generation,
            digest: [generation as u8; 32],
        }
    }

    fn validation() -> (Validation, Rc<Cell<Poll<bool>>>) {
        let status = Rc::new(Cell::new(Poll::<bool>::Pending));
        let signal = Rc::clone(&status);
        let future = poll_fn(move |_| {
            signal.get().map(|success| {
                success
                    .then_some(())
                    .ok_or_else(|| WgpuRenderError::Validation("pipeline group failed".into()))
            })
        });
        (Box::pin(future), status)
    }

    #[test]
    fn first_load_uses_fallback_then_publishes_all_passes_together() {
        for tier in [
            MaterialLayoutTier::FullPbr,
            MaterialLayoutTier::LeanPbr,
            MaterialLayoutTier::UnlitCustom,
        ] {
            let mut state = Promotion::default();
            let request = fence(epoch(), 1);
            let (validation, status) = validation();
            state.request(request);
            state.start(request, group(1).map(|pass| (pass, tier)), validation);
            assert!(!state.poll());
            assert_eq!(state.active, None);
            assert_eq!(
                super::super::fallback_source(tier),
                match tier {
                    MaterialLayoutTier::FullPbr =>
                        nara_render_core::shader::builtin::PBR_FALLBACK_FULL,
                    MaterialLayoutTier::LeanPbr =>
                        nara_render_core::shader::builtin::PBR_FALLBACK_LEAN,
                    MaterialLayoutTier::UnlitCustom =>
                        nara_render_core::shader::builtin::PBR_FALLBACK_UNLIT,
                }
            );

            status.set(Poll::Ready(true));
            assert!(state.poll());
            assert_eq!(
                state.active,
                Some((request, group(1).map(|pass| (pass, tier))))
            );
        }
    }

    #[test]
    fn failure_keeps_last_good_and_caches_rejection() {
        let mut state = Promotion::default();
        let epoch = epoch();
        let first = fence(epoch, 1);
        state.request(first);
        assert!(state.finish(first, Ok(group(1))));
        let second = fence(epoch, 2);
        let (validation, status) = validation();
        state.request(second);
        state.start(second, group(2), validation);
        assert!(!state.poll());
        assert_eq!(state.active, Some((first, group(1))));
        status.set(Poll::Ready(false));
        assert!(!state.poll());
        state.request(second);
        assert!(!state.needs_candidate(|_| true));
        assert!(matches!(
            state.rejection,
            Some(WgpuRenderError::Validation(_))
        ));
        assert_eq!(state.active, Some((first, group(1))));
    }

    #[test]
    fn superseded_completion_cannot_publish_after_new_generation_starts() {
        let mut state = Promotion::default();
        let epoch = epoch();
        let (future, status) = validation();
        let second = fence(epoch, 2);
        let third = fence(epoch, 3);
        state.request(second);
        state.start(second, group(2), future);
        assert!(!state.poll());
        state.request(third);
        assert!(state.finish(third, Ok(group(3))));
        status.set(Poll::Ready(true));
        assert!(!state.poll());
        assert!(!state.finish(second, Ok(group(2))));
        assert_eq!(state.active, Some((third, group(3))));
    }

    #[test]
    fn epoch_change_drops_pending_active_and_rejected_state() {
        let mut state = Promotion::default();
        let old = epoch();
        let first = fence(old, 1);
        state.request(first);
        assert!(state.finish(first, Ok(group(1))));
        let second = fence(old, 2);
        state.request(second);
        assert!(!state.finish(second, Err(WgpuRenderError::DeviceLost)));
        let third = fence(old, 3);
        state.request(third);
        let (validation, status) = validation();
        state.start(third, group(3), validation);
        let next = fence(epoch(), 3);
        state.request(next);
        status.set(Poll::Ready(true));
        assert!(!state.poll());
        assert!(!state.finish(third, Ok(group(3))));
        assert_eq!(state.active, None);
        assert!(state.rejection.is_none());
        assert!(state.needs_candidate(|_| true));
    }
}
