use super::*;

#[test]
fn default_runner_parks_poll_without_losing_the_native_window() {
    let mut session = cpu_session(counted_app(false), WinitRunner::default().control_flow);
    let app = session.app.as_mut().unwrap();
    app.set_native_resumed(false);

    // Mirror Android Activity lifecycle transitions:
    // InitWindow (window present, not yet resumed) -> Resume (drives frames)
    // -> Pause / Stop (window still owned, must not busy-spin) -> Resume -> TerminateWindow.
    for (resumed_delta, drives_frames) in [
        (Some(true), false), // InitWindow: native surface exists, activity not yet active
        (None, true),        // Resume: active foreground window
        (None, false),       // Pause: window retained, frame driving paused
        (None, false),       // Stop: window retained, frame driving stopped
        (None, true),        // Resume: active again
        (Some(false), false), // TerminateWindow: native surface suspended
    ] {
        match resumed_delta {
            Some(true) => app.set_native_resumed(true),
            Some(false) => app.suspend_native(Instant::now()).unwrap(),
            None => {}
        }
        for bound in [None, Some(Duration::ZERO), Some(Duration::from_millis(40))] {
            let timeout = app.prepare_native_pump(app.native_resumed, false, bound, drives_frames);
            let expected = if drives_frames {
                Some(Duration::ZERO)
            } else {
                bound
            };
            assert_eq!(timeout, expected);
        }
    }
}

struct DelayedRetirement(Rc<Cell<usize>>);
impl WinitPresentationDriver for DelayedRetirement {
    fn maintain(
        &mut self,
        _: &mut RuntimeInstance,
        _: &BackendWindowHandles,
        _: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        Ok(WinitPresentationProgress::default())
    }
    fn retire(
        &mut self,
        _: &mut RuntimeInstance,
        _: &BackendWindowHandles,
        _: &[WindowId],
        _: Instant,
    ) -> Result<bool, AppRunError> {
        self.0.set(self.0.get() + 1);
        Ok(self.0.get() >= 3)
    }
}

#[derive(Clone, Copy)]
enum AndroidScenario {
    DestroyBeforeInitWindow,
    TerminateWindowThenDestroy,
    DestroyWhileHoldingWindow,
}

#[test]
fn android_destroy_finishes_retirement_without_another_pump() {
    for scenario in [
        AndroidScenario::DestroyBeforeInitWindow,
        AndroidScenario::TerminateWindowThenDestroy,
        AndroidScenario::DestroyWhileHoldingWindow,
    ] {
        let mut session = cpu_session(counted_app(false), WinitControlFlow::Poll);
        let rounds = Rc::new(Cell::new(0));
        let mut provider = None;
        let progress = session.poll_with(|app, _, _| {
            app.set_native_resumed(false);
            app.presentation = Box::new(DelayedRetirement(rounds.clone()));
            match scenario {
                AndroidScenario::DestroyBeforeInitWindow => {}
                AndroidScenario::TerminateWindowThenDestroy => {
                    app.set_native_resumed(true);
                    let id = WindowId::PRIMARY;
                    provider = Some(register_test_provider(&app.backend_windows, id));
                    app.owned_window_ids.insert(id);
                    app.nara_windows_by_winit.insert(WinitWindowId::dummy(), id);
                    app.suspend_native(Instant::now()).unwrap();
                }
                AndroidScenario::DestroyWhileHoldingWindow => {
                    app.set_native_resumed(true);
                    let id = WindowId::PRIMARY;
                    provider = Some(register_test_provider(&app.backend_windows, id));
                    app.owned_window_ids.insert(id);
                    app.nara_windows_by_winit.insert(WinitWindowId::dummy(), id);
                }
            }
            app.handle_pump_exit(0, true)
        });
        assert_eq!(progress, WinitRunProgress::Retired);
        assert_eq!(rounds.get(), 3);
        if let Some(log) = provider {
            assert_eq!(*log.lock().unwrap(), ["provider"]);
        }
        let retired = session.into_retired().unwrap();
        assert_eq!(retired.runtime.state(), RuntimeState::Stopped);
        retired.result.unwrap();
    }
}

#[test]
fn unexpected_exit_and_nonzero_destroy_still_fail() {
    for (code, destroyed) in [(0, false), (1, true), (1, false)] {
        let mut session = cpu_session(counted_app(false), WinitControlFlow::Poll);
        session.poll_with(|app, _, _| app.handle_pump_exit(code, destroyed));
        session.execute();
        let error = session.into_retired().unwrap().result.unwrap_err();
        assert!(error.to_string().contains(&format!("code {code}")));
    }
}
