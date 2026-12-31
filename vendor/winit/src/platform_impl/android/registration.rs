// Reserve the process event loop until initialization fails or an Activity ends.
use super::EventLoopError;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) struct LoopRegistration<'a> {
    created: &'a AtomicBool,
    release_on_drop: bool,
}

impl<'a> LoopRegistration<'a> {
    pub(crate) fn build<T>(
        created: &'a AtomicBool,
        activity_scoped: bool,
        init: impl FnOnce() -> Result<T, EventLoopError>,
    ) -> Result<(T, Self), EventLoopError> {
        if created.swap(true, Ordering::Acquire) {
            return Err(EventLoopError::RecreationAttempt);
        }
        let mut registration = Self { created, release_on_drop: true };
        let platform = init()?;
        registration.release_on_drop = activity_scoped;
        Ok((platform, registration))
    }
}

impl Drop for LoopRegistration<'_> {
    fn drop(&mut self) {
        if self.release_on_drop {
            self.created.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    #[test]
    fn failed_build_releases_only_its_own_reservation() {
        let created = AtomicBool::new(false);
        let failed = LoopRegistration::build(&created, false, || {
            Err::<(), _>(EventLoopError::ExitFailure(1))
        });
        assert!(matches!(failed, Err(EventLoopError::ExitFailure(1))));
        let build = || LoopRegistration::build(&created, true, || Ok(()));
        let unwind = std::panic::catch_unwind(|| {
            let _ = LoopRegistration::build(&created, true, || -> Result<(), _> { panic!("init") });
        });
        assert!(unwind.is_err());
        let first = build().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(matches!(build(), Err(EventLoopError::RecreationAttempt))));
        });
        for _ in 0..2 {
            assert!(matches!(build(), Err(EventLoopError::RecreationAttempt)));
        }
        drop(first);
        drop(build().unwrap());
        drop(LoopRegistration::build(&created, false, || Ok(())).unwrap());
        assert!(matches!(build(), Err(EventLoopError::RecreationAttempt)));
    }
}
