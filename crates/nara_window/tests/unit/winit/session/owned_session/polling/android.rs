use super::*;
use winit::{error::EventLoopError, event_loop::ControlFlow};

// Exercise the pinned implementation under workspace nextest on desktop hosts.
mod lifecycle {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/winit/src/platform_impl/android/lifecycle.rs"
    ));
}
mod registration {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/winit/src/platform_impl/android/registration.rs"
    ));
}
use lifecycle::{Action, Change::*, Lifecycle};

#[test]
fn default_runner_parks_poll_without_losing_the_native_window() {
    let mut session = cpu_session(counted_app(false), WinitRunner::default().control_flow);
    let app = session.app.as_mut().unwrap();
    app.set_native_resumed(false);
    let mut activity = Lifecycle::default();
    for (change, active) in [
        (InitWindow, false),
        (Resume, true),
        (Pause, false),
        (Stop, false),
        (Resume, true),
        (TerminateWindow, false),
    ] {
        match activity.transition(change) {
            Action::Resume => app.set_native_resumed(true),
            Action::Suspend => app.suspend_native(Instant::now()).unwrap(),
            Action::None => {}
            Action::Exit { .. } => unreachable!(),
        }
        assert_eq!(activity.drives_frames(), active);
        for bound in [None, Some(Duration::ZERO), Some(Duration::from_millis(40))] {
            let timeout =
                app.prepare_native_pump(app.native_resumed, false, bound, activity.drives_frames());
            assert_eq!(
                activity.timeout(timeout, ControlFlow::Poll, Instant::now(), true, false),
                if active { Some(Duration::ZERO) } else { bound }
            );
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

#[test]
fn android_destroy_finishes_retirement_without_another_pump() {
    for events in [
        &[Destroy][..],
        &[InitWindow, Resume, TerminateWindow, Destroy],
        &[InitWindow, Resume, Destroy],
    ] {
        let mut session = cpu_session(counted_app(false), WinitControlFlow::Poll);
        let mut activity = Lifecycle::default();
        let rounds = Rc::new(Cell::new(0));
        let mut provider = None;
        let progress = session.poll_with(|app, _, _| {
            app.set_native_resumed(false);
            app.presentation = Box::new(DelayedRetirement(rounds.clone()));
            for &change in events {
                match activity.transition(change) {
                    Action::Resume => {
                        app.set_native_resumed(true);
                        let id = WindowId::PRIMARY;
                        provider = Some(register_test_provider(&app.backend_windows, id));
                        app.owned_window_ids.insert(id);
                        app.nara_windows_by_winit.insert(WinitWindowId::dummy(), id);
                    }
                    Action::Suspend => app.suspend_native(Instant::now()).unwrap(),
                    Action::None => {}
                    Action::Exit { suspend } => {
                        if suspend {
                            app.suspend_native(Instant::now()).unwrap();
                        }
                        return app.handle_pump_exit(0, activity.destroyed());
                    }
                }
            }
            unreachable!()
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
