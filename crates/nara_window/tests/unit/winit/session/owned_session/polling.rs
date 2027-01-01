use super::*;
use nara_app::{
    CoreStage, FixedCatchUpPolicy, FixedTime, RenderTime, RuntimeFaultReporter,
    RuntimeTimeSettings, ScaledTimeRemainder, VirtualTime,
};
use nara_ecs::{Res, ResMut, Resource};

#[cfg(not(target_os = "ios"))]
mod android;
mod cadence;
mod maintenance_wake;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Resource)]
struct FrameCounts {
    tasks: u64,
    fixed: u64,
    last: u64,
}

fn counted_app(paused: bool) -> App {
    let mut app = window_app();
    app.insert_resource(RuntimeTimeSettings::default().with_paused(paused))
        .unwrap();
    app.init_resource::<FrameCounts>().unwrap();
    app.add_systems(CoreStage::TaskUpdate, |mut counts: ResMut<FrameCounts>| {
        counts.tasks += 1;
    })
    .unwrap();
    app.add_systems(CoreStage::FixedUpdate, |mut counts: ResMut<FrameCounts>| {
        counts.fixed += 1;
    })
    .unwrap();
    app.add_systems(CoreStage::Last, |mut counts: ResMut<FrameCounts>| {
        counts.last += 1;
    })
    .unwrap();
    app
}

fn counted_time_app(paused: bool) -> App {
    let mut app = counted_app(paused);
    app.insert_resource(FixedTime::new(Duration::from_millis(20)).unwrap())
        .unwrap();
    app
}

fn cpu_session(app: App, control_flow: WinitControlFlow) -> WinitSession {
    let mut state = platform_app(start_runtime(app));
    state.control_flow = control_flow;
    WinitSession {
        app: Some(state),
        event_loop: None,
        executed: false,
    }
}

#[test]
fn suspend_blocks_redraw_and_presentation_until_resume() {
    for flow in [WinitControlFlow::Poll, WinitControlFlow::Wait] {
        let app = counted_app(false);
        let handles = app.world().resource::<BackendWindowHandles>().clone();
        let driver = TestPresentation::new(handles);
        let observations = driver.observations.clone();
        let mut session = cpu_session(app, flow);
        let state = session.app.as_mut().unwrap();
        state.presentation = Box::new(driver);
        assert!(state.frame_requested);

        state.set_native_resumed(false);
        assert!(!state.frame_requested);
        state.request_frame();
        state
            .handle_mapped_window_event(WindowId::PRIMARY, WinitWindowEvent::RedrawRequested)
            .unwrap();
        assert!(!state.frame_requested);
        assert!(
            state
                .runtime
                .world()
                .resource::<WindowEvents>()
                .as_slice()
                .is_empty()
        );
        let now = Instant::now();
        assert_eq!(state.pump_timeout(now), None);
        assert_eq!(
            state.service_boundary_transition(now),
            EventLoopDirective::Wait
        );
        assert_eq!(state.maintain_transition(now), EventLoopDirective::Wait);
        assert!(observations.borrow().maintained_states.is_empty());
        assert_eq!(counts(&session), FrameCounts::default());

        let state = session.app.as_mut().unwrap();
        state.set_native_resumed(true);
        assert!(state.frame_requested);
        assert_eq!(state.pump_timeout(now), Some(Duration::ZERO));
        assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
        assert_eq!(counts(&session).last, 1);
        assert_eq!(
            observations.borrow().maintained_states,
            [RuntimeState::Running]
        );
        session.request_close();
        assert_eq!(session.execute(), WinitRunProgress::Retired);
    }
}

#[test]
fn os_owned_and_retained_loops_share_frame_suspend_and_retirement_transitions() {
    let exercise = |app: &mut WinitApp, os_owned| {
        assert_eq!(app.os_owned, os_owned);
        // Exercise identical elapsed time regardless of scheduling between the two loops.
        let now = app.last_frame + FixedTime::DEFAULT_TIMESTEP;
        app.service_boundary_transition(now);
        app.suspend_native(now).unwrap();
        assert_eq!(
            app.service_boundary_transition(now),
            EventLoopDirective::Wait
        );
        app.set_native_resumed(true);
        let resumed = app.last_frame + FixedTime::DEFAULT_TIMESTEP;
        app.service_boundary_transition(resumed);
        let mut directive = app.begin_shutdown_transition(resumed);
        for _ in 0..8 {
            if directive == EventLoopDirective::Exit {
                break;
            }
            directive = app.service_boundary_transition(resumed);
        }
        assert_eq!(directive, EventLoopDirective::Exit);
    };
    for flow in [WinitControlFlow::Wait, WinitControlFlow::Poll] {
        let mut owned = cpu_session(counted_app(false), flow);
        let mut retained = cpu_session(counted_app(false), flow);
        let progress = owned.run_owned_with(|app| {
            exercise(app, true);
            Ok(())
        });
        let pumped = retained.poll_with(|app, _, _| {
            exercise(app, false);
            false
        });
        assert_eq!(progress, WinitRunProgress::Retired);
        assert_eq!(progress, pumped);
        assert_eq!(counts(&owned).last, 2);
        // The default Freeze policy makes the resume frame display-only.
        assert_eq!(counts(&owned).fixed, 1);
        assert_eq!(counts(&owned), counts(&retained));
        assert_eq!(
            owned.into_retired().unwrap().result,
            retained.into_retired().unwrap().result
        );
    }
}

fn poll_cpu(session: &mut WinitSession) -> WinitRunProgress {
    poll_cpu_at(session, Instant::now())
}

fn poll_cpu_at(session: &mut WinitSession, now: Instant) -> WinitRunProgress {
    session.poll_with(|app, event_loop, _first_native_pump| {
        assert!(event_loop.is_none());
        app.service_boundary_transition(now);
        false
    })
}

fn time_resources(session: &WinitSession) -> (RealTime, VirtualTime, FixedTime, RenderTime) {
    let world = session.runtime().world();
    (
        *world.resource::<RealTime>(),
        *world.resource::<VirtualTime>(),
        *world.resource::<FixedTime>(),
        *world.resource::<RenderTime>(),
    )
}

fn continuation(session: &WinitSession, pending: Duration) -> RuntimeTimeContinuation {
    let world = session.runtime().world();
    RuntimeTimeContinuation::new(
        world.resource::<RuntimeTimeSettings>(),
        world.resource::<FixedTime>(),
        pending,
        ScaledTimeRemainder::ZERO,
    )
    .unwrap()
}

fn counts(session: &WinitSession) -> FrameCounts {
    *session.runtime().world().resource::<FrameCounts>()
}

fn accepted(result: RuntimeControlRequestResult) -> RuntimeControlTicket {
    match result {
        RuntimeControlRequestResult::Accepted(ticket) => ticket,
        rejected => panic!("expected accepted control, got {rejected:?}"),
    }
}

#[cfg(not(target_os = "ios"))]
struct ReleaseOnDrop(Arc<AtomicBool>);

#[cfg(not(target_os = "ios"))]
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn repeated_poll_boundaries_keep_the_original_live_runtime_and_driver() {
    for control_flow in [WinitControlFlow::Poll, WinitControlFlow::Wait] {
        let app = counted_app(false);
        let handles = app.world().resource::<BackendWindowHandles>().clone();
        let driver = TestPresentation::new(handles);
        let observations = driver.observations.clone();
        let mut session = cpu_session(app, control_flow);
        session.app.as_mut().unwrap().presentation = Box::new(driver);
        let generation = session.runtime().generation();
        for iteration in 0..5 {
            assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
            assert_eq!(session.runtime().generation(), generation);
            assert_eq!(session.runtime().state(), RuntimeState::Running);
            assert!(!session.is_retired());
            assert!(!session.paused_frame_complete());
            assert_eq!(observations.borrow().maintained_states.len(), iteration + 1);
            assert!(observations.borrow().retired_states.is_empty());
            assert_eq!(session.app.as_ref().unwrap().retirement_deadline, None);
        }
        assert_eq!(
            counts(&session).last,
            if control_flow == WinitControlFlow::Poll {
                5
            } else {
                1
            }
        );
        session.request_close();
        assert_eq!(session.execute(), WinitRunProgress::Retired);
        assert_eq!(
            session.into_retired().unwrap().result,
            Ok(AppExit::Requested)
        );
    }
}

#[cfg(not(target_os = "ios"))]
#[test]
fn unexecuted_start_retains_admission_failure_until_the_first_poll() {
    let calls = Rc::new(Cell::new(0));
    struct StartDriver(Rc<Cell<usize>>);
    impl WinitPresentationDriver for StartDriver {
        fn maintain(
            &mut self,
            _: &mut RuntimeInstance,
            _: &BackendWindowHandles,
            _: Instant,
        ) -> Result<WinitPresentationProgress, AppRunError> {
            self.0.set(self.0.get() + 1);
            Ok(WinitPresentationProgress::default())
        }

        fn retire(
            &mut self,
            _: &mut RuntimeInstance,
            _: &BackendWindowHandles,
            ids: &[WindowId],
            _: Instant,
        ) -> Result<bool, AppRunError> {
            assert!(ids.is_empty());
            Ok(true)
        }
    }
    let runtime = start_runtime(App::new());
    let generation = runtime.generation();
    let mut session = WinitRunner::default()
        .with_initial_visibility(false)
        .start_with_presentation_on(
            runtime,
            Box::new(StartDriver(calls.clone())),
            Duration::from_secs(1),
            None,
        );
    assert_eq!(session.runtime().generation(), generation);
    assert_eq!(session.runtime().state(), RuntimeState::Running);
    assert_eq!(calls.get(), 0);
    assert!(!session.executed);
    assert!(session.event_loop.is_none());
    assert!(!session.app.as_ref().unwrap().initial_visibility);
    assert!(session.reveal().is_err());
    assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Retired);
    assert!(calls.get() > 0);
    assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Retired);
    let retired = session.into_retired().unwrap();
    assert_eq!(retired.runtime.generation(), generation);
    assert_eq!(
        retired.result,
        Err(AppRunError::runner("backend window authority is missing"))
    );
}

#[test]
fn reused_resumed_pump_services_a_prepoll_pause_in_wait_mode() {
    let app = WinitApp::new(
        start_runtime(counted_app(false)),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    let mut session = WinitSession {
        app: Some(app),
        event_loop: None,
        executed: false,
    };
    let pause = accepted(session.request_control(RuntimeControl::Pause));
    assert_eq!(
        session.poll_with(|app, _, first_native_pump| {
            // The reused physical loop spends this poll draining stale events by itself.
            assert!(first_native_pump);
            assert!(!app.native_resumed);
            assert!(!app.frame_requested);
            false
        }),
        WinitRunProgress::Running
    );
    assert_eq!(
        session.control_status(pause),
        Some(RuntimeControlStatus::Pending)
    );

    assert_eq!(
        session.poll_with(|app, _, first_native_pump| {
            assert!(!first_native_pump);
            assert_eq!(
                app.prepare_native_pump(true, first_native_pump, None, true),
                Some(Duration::ZERO)
            );
            app.service_boundary_transition(Instant::now());
            false
        }),
        WinitRunProgress::Running
    );
    assert_eq!(
        session.control_status(pause),
        Some(RuntimeControlStatus::Applied)
    );
    assert!(session.paused_frame_complete());
    assert_eq!(counts(&session).last, 1);
    assert_eq!(
        session
            .app
            .as_mut()
            .unwrap()
            .prepare_native_pump(true, false, None, true),
        None
    );
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn pause_and_exact_step_require_distinct_full_paused_frames_and_wake_wait() {
    let mut session = cpu_session(counted_app(false), WinitControlFlow::Wait);
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    let before_pause = counts(&session);
    assert_eq!(
        session.app.as_ref().unwrap().pump_timeout(Instant::now()),
        None
    );
    let pause = accepted(session.request_control(RuntimeControl::Pause));
    assert_eq!(
        session.control_status(pause),
        Some(RuntimeControlStatus::Pending)
    );
    assert!(!session.paused_frame_complete());
    assert_eq!(
        session.app.as_ref().unwrap().pump_timeout(Instant::now()),
        Some(Duration::ZERO)
    );
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(
        session.control_status(pause),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(session.runtime().state(), RuntimeState::Paused);
    assert!(session.paused_frame_complete());
    let paused = counts(&session);
    assert_eq!(paused.tasks, before_pause.tasks + 1);
    assert_eq!(paused.last, before_pause.last + 1);
    assert_eq!(paused.fixed, before_pause.fixed);
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(counts(&session), paused);
    assert!(session.paused_frame_complete());
    assert!(matches!(
        session.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Rejected(_)
    ));
    assert!(session.paused_frame_complete());
    let step = accepted(session.request_control(RuntimeControl::StepFixedTick));
    assert!(!session.paused_frame_complete());
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(
        session.control_status(step),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(
        counts(&session),
        FrameCounts {
            tasks: paused.tasks + 1,
            fixed: paused.fixed + 1,
            ..paused
        }
    );
    assert!(!session.paused_frame_complete());
    assert_eq!(
        session.app.as_ref().unwrap().running_directive(),
        EventLoopDirective::Poll
    );
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(
        counts(&session),
        FrameCounts {
            tasks: paused.tasks + 2,
            fixed: paused.fixed + 1,
            last: paused.last + 1,
        }
    );
    assert!(session.paused_frame_complete());
    let resume = accepted(session.request_control(RuntimeControl::Resume));
    assert!(!session.paused_frame_complete());
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(session.runtime().state(), RuntimeState::Running);
    assert!(!session.paused_frame_complete());
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn resume_settles_a_long_paused_wait_and_preserves_the_next_tick_phase() {
    let mut session = cpu_session(counted_time_app(false), WinitControlFlow::Wait);
    let now = session.app.as_ref().unwrap().last_frame + Duration::from_millis(13);
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    let pause = accepted(session.request_control(RuntimeControl::Pause));
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    assert_eq!(
        session.control_status(pause),
        Some(RuntimeControlStatus::Applied)
    );
    let phase = session.capture_time_continuation().unwrap();
    assert_eq!(phase.pending(), Duration::from_millis(13));
    let before = time_resources(&session);
    let paused = counts(&session);
    assert_eq!(before.0.elapsed, Duration::from_millis(13));
    assert_eq!(before.1.elapsed, Duration::from_millis(13));
    assert_eq!(before.3.interpolation_alpha(), 0.65);
    assert!(matches!(
        session.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Rejected(RuntimeControlRejection::InvalidState { .. })
    ));
    assert!(session.paused_frame_complete());
    for seconds in [20, 40, 60] {
        assert_eq!(
            poll_cpu_at(&mut session, now + Duration::from_secs(seconds)),
            WinitRunProgress::Running
        );
        assert_eq!(time_resources(&session), before);
        assert_eq!(counts(&session), paused);
        assert_eq!(session.capture_time_continuation().unwrap(), phase);
        assert_eq!(session.app.as_ref().unwrap().last_frame, now);
    }

    let resume = accepted(session.request_control(RuntimeControl::Resume));
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Pending)
    );
    assert_eq!(
        session.request_control(RuntimeControl::Resume),
        RuntimeControlRequestResult::Rejected(RuntimeControlRejection::Busy)
    );
    let resumed_at = now + Duration::from_secs(60);
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(session.runtime().state(), RuntimeState::Running);
    assert!(!session.paused_frame_complete());
    let resumed = time_resources(&session);
    assert_eq!(resumed.0.delta, Duration::from_secs(60));
    assert_eq!(
        resumed.0.elapsed,
        before.0.elapsed + Duration::from_secs(60)
    );
    assert_eq!(resumed.0.frame, before.0.frame + 1);
    assert_eq!(resumed.1.delta, Duration::ZERO);
    assert_eq!(resumed.1.elapsed, before.1.elapsed);
    assert_eq!(resumed.1.frame, before.1.frame + 1);
    assert_eq!(resumed.2, before.2);
    assert_eq!(resumed.3, before.3);
    assert_eq!(
        counts(&session),
        FrameCounts {
            tasks: paused.tasks + 1,
            last: paused.last + 1,
            ..paused
        }
    );
    assert_eq!(session.app.as_ref().unwrap().last_frame, resumed_at);
    assert!(!session.app.as_ref().unwrap().frame_requested);
    assert!(matches!(
        session.capture_time_continuation(),
        Err(RuntimeTimeContinuationError::Rejected(
            RuntimeTimeContinuationRejection::Unavailable {
                state: RuntimeState::Running
            }
        ))
    ));

    session.app.as_mut().unwrap().request_frame();
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at + Duration::from_millis(7)),
        WinitRunProgress::Running
    );
    let next = time_resources(&session);
    assert_eq!(next.0.delta, Duration::from_millis(7));
    assert_eq!(next.1.elapsed, Duration::from_millis(20));
    assert_eq!(next.2.tick(), 1);
    assert_eq!(next.2.steps_this_frame(), 1);
    assert_eq!(next.2.remainder(), Duration::ZERO);
    assert_eq!(next.2.debt(), Duration::ZERO);
    assert_eq!(counts(&session).fixed, paused.fixed + 1);
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn elapsed_native_wait_retains_the_fraction_needed_by_the_next_frame() {
    let mut app = counted_time_app(false);
    app.insert_resource(RuntimeTimeSettings::default().with_time_scale(0.5).unwrap())
        .unwrap();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    let first = session.app.as_ref().unwrap().last_frame + Duration::from_nanos(39_999_999);
    assert_eq!(poll_cpu_at(&mut session, first), WinitRunProgress::Running);
    accepted(session.request_control(RuntimeControl::Pause));
    assert_eq!(poll_cpu_at(&mut session, first), WinitRunProgress::Running);
    let phase = session.capture_time_continuation().unwrap();
    assert_eq!(phase.pending(), Duration::from_nanos(19_999_999));
    assert_eq!(phase.scaled_remainder().words(), [0, 0, 1 << 20]);

    let resumed_at = first + Duration::from_secs(10);
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    assert_eq!(session.capture_time_continuation().unwrap(), phase);
    accepted(session.request_control(RuntimeControl::Resume));
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    let (real, virtual_time, fixed, _) = time_resources(&session);
    assert_eq!(real.delta, Duration::from_secs(10));
    assert_eq!(virtual_time.delta, Duration::ZERO);
    assert_eq!(fixed.tick(), 0);

    session.app.as_mut().unwrap().request_frame();
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at + Duration::from_nanos(1)),
        WinitRunProgress::Running
    );
    let (_, virtual_time, fixed, _) = time_resources(&session);
    assert_eq!(virtual_time.delta, Duration::from_nanos(1));
    assert_eq!(fixed.tick(), 1);
    assert_eq!(fixed.remainder(), Duration::ZERO);
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn hidden_paused_restore_preserves_refusal_eligibility_and_requires_original_maintenance() {
    let mut session = cpu_session(counted_time_app(true), WinitControlFlow::Wait);
    session.app.as_mut().unwrap().initial_visibility = false;
    let now = session.app.as_ref().unwrap().last_frame;
    let phase = continuation(&session, Duration::from_millis(13));
    let incomplete = RuntimeTimeContinuationError::Rejected(
        RuntimeTimeContinuationRejection::IncompletePausedFrame,
    );
    assert_eq!(session.capture_time_continuation(), Err(incomplete.clone()));
    assert_eq!(
        session.restore_time_continuation(phase),
        Err(incomplete.clone())
    );
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    let before = time_resources(&session);
    let paused = counts(&session);
    let mismatched = RuntimeTimeContinuation::new(
        &RuntimeTimeSettings::default()
            .with_max_delta(Duration::from_millis(1))
            .unwrap(),
        &before.2,
        phase.pending(),
        phase.scaled_remainder(),
    )
    .unwrap();
    let error = session.restore_time_continuation(mismatched).unwrap_err();
    assert_eq!(
        error,
        RuntimeTimeContinuationError::Rejected(RuntimeTimeContinuationRejection::PolicyMismatch)
    );
    assert!(!error.applied());
    assert_eq!(error.fault(), None);
    assert!(session.paused_frame_complete());
    assert!(!session.app.as_ref().unwrap().frame_requested);
    assert_eq!(session.app.as_ref().unwrap().last_frame, now);
    assert_eq!(time_resources(&session), before);
    assert_eq!(counts(&session), paused);
    assert_eq!(
        session.capture_time_continuation().unwrap(),
        session.runtime().capture_time_continuation().unwrap()
    );

    let generation = session.runtime().generation();
    session.restore_time_continuation(phase).unwrap();
    assert_eq!(session.runtime().generation(), generation);
    assert!(!session.paused_frame_complete());
    assert!(session.app.as_ref().unwrap().frame_requested);
    assert_eq!(session.app.as_ref().unwrap().last_frame, now);
    assert_eq!(session.capture_time_continuation(), Err(incomplete));
    let restored = time_resources(&session);
    assert_eq!(restored.0, before.0);
    assert_eq!(restored.1, before.1);
    assert_eq!(restored.2.tick(), before.2.tick());
    assert_eq!(restored.2.elapsed(), before.2.elapsed());
    assert_eq!(restored.2.remainder(), phase.pending());
    assert_eq!(restored.3.remainder(), phase.pending());
    assert_eq!(restored.3.interpolation_alpha(), 0.65);
    assert_eq!(counts(&session), paused);
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    assert!(session.paused_frame_complete());
    assert_eq!(session.capture_time_continuation().unwrap(), phase);
    assert_eq!(counts(&session).last, paused.last + 1);
    let before_wait = time_resources(&session);
    let before_wait_counts = counts(&session);
    let resumed_at = now + Duration::from_secs(60);
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    assert_eq!(time_resources(&session), before_wait);
    assert_eq!(counts(&session), before_wait_counts);
    let resume = accepted(session.request_control(RuntimeControl::Resume));
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Applied)
    );
    let resumed = time_resources(&session);
    assert_eq!(resumed.0.elapsed, Duration::from_secs(60));
    assert_eq!(resumed.1.elapsed, Duration::ZERO);
    assert_eq!(resumed.2, before_wait.2);
    assert_eq!(resumed.3, before_wait.3);
    assert_eq!(counts(&session).last, before_wait_counts.last + 1);
    session.app.as_mut().unwrap().request_frame();
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at + Duration::from_millis(7)),
        WinitRunProgress::Running
    );
    assert_eq!(time_resources(&session).2.tick(), 1);
    assert_eq!(time_resources(&session).2.remainder(), Duration::ZERO);
    assert!(!session.app.as_ref().unwrap().initial_visibility);
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn exact_step_and_elapsed_resume_preserve_legal_fixed_debt() {
    let mut app = counted_time_app(false);
    app.insert_resource(
        FixedTime::new(Duration::from_millis(20))
            .unwrap()
            .with_max_steps_per_frame(1)
            .unwrap()
            .with_max_debt_steps(3)
            .unwrap()
            .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
    )
    .unwrap();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    let now = session.app.as_ref().unwrap().last_frame + Duration::from_millis(73);
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    accepted(session.request_control(RuntimeControl::Pause));
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    let phase = session.capture_time_continuation().unwrap();
    assert_eq!(phase.pending(), Duration::from_millis(53));
    assert_eq!(phase.debt(), Duration::from_millis(40));
    assert_eq!(phase.remainder(), Duration::from_millis(13));
    let before = time_resources(&session);
    let step = accepted(session.request_control(RuntimeControl::StepFixedTick));
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    assert_eq!(
        session.control_status(step),
        Some(RuntimeControlStatus::Applied)
    );
    assert!(!session.paused_frame_complete());
    assert!(matches!(
        session.capture_time_continuation(),
        Err(RuntimeTimeContinuationError::Rejected(
            RuntimeTimeContinuationRejection::IncompletePausedFrame
        ))
    ));
    let stepped = time_resources(&session);
    assert_eq!(stepped.2.tick(), before.2.tick() + 1);
    assert_eq!(stepped.2.debt(), phase.debt());
    assert_eq!(stepped.2.remainder(), phase.remainder());
    assert_eq!(stepped.3, before.3);
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    assert_eq!(session.capture_time_continuation().unwrap(), phase);
    let paused = time_resources(&session);
    let resumed_at = now + Duration::from_secs(60);
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    let resume = accepted(session.request_control(RuntimeControl::Resume));
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at),
        WinitRunProgress::Running
    );
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Applied)
    );
    let resumed = time_resources(&session);
    assert_eq!(
        resumed.0.elapsed,
        paused.0.elapsed + Duration::from_secs(60)
    );
    assert_eq!(resumed.1.elapsed, paused.1.elapsed);
    assert_eq!(resumed.2, paused.2);
    assert_eq!(resumed.3, paused.3);
    session.app.as_mut().unwrap().request_frame();
    assert_eq!(
        poll_cpu_at(&mut session, resumed_at + Duration::from_millis(7)),
        WinitRunProgress::Running
    );
    let next = time_resources(&session);
    assert_eq!(next.2.tick(), paused.2.tick() + 1);
    assert_eq!(next.2.steps_this_frame(), 1);
    assert_eq!(next.2.debt(), Duration::from_millis(40));
    assert_eq!(next.2.remainder(), Duration::ZERO);
    assert_eq!(next.2.discarded_this_frame(), Duration::ZERO);
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn restore_applied_before_fault_invalidates_the_original_paused_frame() {
    let mut app = counted_time_app(true);
    let fault = RuntimeFault::engine(
        RuntimeFaultKind::RuntimeAuthority,
        "test.winit-time-continuation-applied",
    );
    let reported = fault.clone();
    app.register_runtime_validator(
        PluginId::new("test.winit-time-continuation"),
        Arc::new(move |world, _| {
            if world.resource::<FixedTime>().remainder() == Duration::from_millis(13) {
                Err(reported.clone())
            } else {
                Ok(())
            }
        }),
    )
    .unwrap();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    let now = session.app.as_ref().unwrap().last_frame;
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    let before = time_resources(&session);
    let paused = counts(&session);
    let phase = continuation(&session, Duration::from_millis(13));
    let error = session.restore_time_continuation(phase).unwrap_err();
    assert!(error.applied());
    assert_eq!(error.fault(), Some(&fault));
    assert_eq!(session.runtime().fault(), Some(&fault));
    let state = session.app.as_ref().unwrap();
    assert!(!state.paused_frame_complete);
    assert!(state.frame_requested);
    assert_eq!(state.last_frame, now);
    let restored = time_resources(&session);
    assert_eq!(restored.0, before.0);
    assert_eq!(restored.1, before.1);
    assert_eq!(restored.2.tick(), before.2.tick());
    assert_eq!(restored.2.remainder(), phase.pending());
    assert_eq!(restored.3.interpolation_alpha(), 0.65);
    assert_eq!(counts(&session), paused);
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert_eq!(counts(&session), paused);
    assert_eq!(
        session.into_retired().unwrap().result,
        Err(runtime_fault_error(&fault))
    );
}

#[test]
fn fault_after_elapsed_resume_retains_applied_control_and_unconsumed_phase() {
    let mut app = counted_time_app(false);
    let fault = RuntimeFault::engine(
        RuntimeFaultKind::RequiredService,
        "test.winit-elapsed-resume-fault",
    );
    let reported = fault.clone();
    app.add_systems(
        CoreStage::TaskUpdate,
        move |real: Res<RealTime>, reporter: Res<RuntimeFaultReporter>| {
            if real.delta == Duration::from_secs(60) {
                reporter.report(reported.clone());
            }
        },
    )
    .unwrap();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    let now = session.app.as_ref().unwrap().last_frame + Duration::from_millis(13);
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    accepted(session.request_control(RuntimeControl::Pause));
    assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
    let before = time_resources(&session);
    let resume = accepted(session.request_control(RuntimeControl::Resume));
    assert_eq!(
        poll_cpu_at(&mut session, now + Duration::from_secs(60)),
        WinitRunProgress::Retiring
    );
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(session.runtime().fault(), Some(&fault));
    assert!(!session.paused_frame_complete());
    let failed = time_resources(&session);
    assert_eq!(failed.0.elapsed, before.0.elapsed + Duration::from_secs(60));
    assert_eq!(failed.1.elapsed, before.1.elapsed);
    assert_eq!(failed.2.tick(), before.2.tick());
    assert_eq!(failed.2.debt(), before.2.debt());
    assert_eq!(failed.2.remainder(), Duration::from_millis(13));
    assert_eq!(failed.3, before.3);
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert_eq!(
        session.control_status(resume),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(
        session.into_retired().unwrap().result,
        Err(runtime_fault_error(&fault))
    );
}

#[test]
fn initially_paused_exact_step_cannot_authorize_capture_before_maintenance() {
    let mut session = cpu_session(counted_app(true), WinitControlFlow::Wait);
    assert_eq!(session.runtime().state(), RuntimeState::Paused);
    let step = accepted(session.request_control(RuntimeControl::StepFixedTick));
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(
        session.control_status(step),
        Some(RuntimeControlStatus::Applied)
    );
    assert_eq!(
        counts(&session),
        FrameCounts {
            tasks: 1,
            fixed: 1,
            ..FrameCounts::default()
        }
    );
    assert!(!session.paused_frame_complete());
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(
        counts(&session),
        FrameCounts {
            tasks: 2,
            fixed: 1,
            last: 1,
        }
    );
    assert!(session.paused_frame_complete());
    session.request_close();
    assert!(!session.paused_frame_complete());
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

struct ScopedMaintenance(Rc<Cell<usize>>);

impl WinitPresentationDriver for ScopedMaintenance {
    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        _: &BackendWindowHandles,
        _: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        if matches!(
            runtime.state(),
            RuntimeState::Running | RuntimeState::Paused
        ) {
            let outcome = runtime
                .with_driver_scope(|_| Box::new(7))
                .map_err(runtime_scope_error)?;
            assert_eq!(*outcome.output, 7);
            if let Some(fault) = outcome.post_operation_fault {
                return Err(runtime_fault_error(&fault));
            }
            self.0.set(self.0.get() + 1);
        }
        Ok(WinitPresentationProgress::default())
    }

    fn retire(
        &mut self,
        _: &mut RuntimeInstance,
        _: &BackendWindowHandles,
        _: &[WindowId],
        _: Instant,
    ) -> Result<bool, AppRunError> {
        Ok(true)
    }
}

#[test]
fn presentation_scopes_preserve_readiness_and_external_scopes_request_a_real_frame() {
    let mut session = cpu_session(counted_app(true), WinitControlFlow::Wait);
    let reconciled = Rc::new(Cell::new(0));
    session.app.as_mut().unwrap().presentation = Box::new(ScopedMaintenance(reconciled.clone()));
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert!(session.paused_frame_complete());
    let paused = counts(&session);
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(counts(&session), paused);
    assert_eq!(reconciled.get(), 2);
    assert!(session.paused_frame_complete());
    let output = session
        .with_driver_scope(|_| Box::new("original output".to_owned()))
        .unwrap();
    assert_eq!(*output.output, "original output");
    assert_eq!(output.post_operation_fault, None);
    assert!(!session.paused_frame_complete());
    assert_eq!(
        session.app.as_ref().unwrap().pump_timeout(Instant::now()),
        Some(Duration::ZERO)
    );
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(counts(&session).last, paused.last + 1);
    assert!(session.paused_frame_complete());
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn native_driver_input_invalidates_capture_until_the_original_paused_frame() {
    let mut app = counted_app(true);
    app.add_plugin(InputPlugin).unwrap();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert!(session.paused_frame_complete());
    let phase = session.capture_time_continuation().unwrap();
    assert!(
        session
            .app
            .as_mut()
            .unwrap()
            .apply_physical_keyboard_driver_event(
                RawKeyEvent {
                    physical_key: PhysicalKey::Code(WinitKeyCode::KeyA),
                    state: ElementState::Pressed,
                },
                false,
            )
            .unwrap()
    );
    assert!(!session.paused_frame_complete());
    let incomplete = RuntimeTimeContinuationError::Rejected(
        RuntimeTimeContinuationRejection::IncompletePausedFrame,
    );
    assert_eq!(session.capture_time_continuation(), Err(incomplete.clone()));
    assert_eq!(session.restore_time_continuation(phase), Err(incomplete));
    let before = counts(&session);
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(counts(&session).last, before.last + 1);
    assert!(session.paused_frame_complete());
    assert_eq!(session.capture_time_continuation().unwrap(), phase);
    session
        .app
        .as_mut()
        .unwrap()
        .apply_focus_driver_event(WindowId::PRIMARY, false)
        .unwrap();
    assert!(!session.paused_frame_complete());
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert!(session.paused_frame_complete());
    session.request_close();
    assert!(
        !session
            .app
            .as_mut()
            .unwrap()
            .apply_physical_keyboard_driver_event(
                RawKeyEvent {
                    physical_key: PhysicalKey::Code(WinitKeyCode::KeyA),
                    state: ElementState::Released,
                },
                false,
            )
            .unwrap()
    );
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn input_after_the_full_frame_in_the_same_pump_keeps_capture_invalid() {
    let mut app = counted_app(true);
    app.add_plugin(InputPlugin).unwrap();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    let progress = session.poll_with(|app, event_loop, first_native_pump| {
        assert!(event_loop.is_none());
        assert!(first_native_pump);
        app.service_boundary_transition(Instant::now());
        assert!(app.paused_frame_complete);
        app.apply_focus_driver_event(WindowId::PRIMARY, false)
            .unwrap();
        assert!(!app.paused_frame_complete);
        false
    });
    assert_eq!(progress, WinitRunProgress::Running);
    assert_eq!(counts(&session).last, 1);
    assert!(!session.paused_frame_complete());
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Running);
    assert_eq!(counts(&session).last, 2);
    assert!(session.paused_frame_complete());
    session.request_close();
    assert_eq!(session.execute(), WinitRunProgress::Retired);
}

#[test]
fn driver_scope_retains_owned_success_or_rejection_and_the_original_post_fault() {
    for (reject, immediately_close) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let mut session = cpu_session(counted_time_app(true), WinitControlFlow::Wait);
        let now = session.app.as_ref().unwrap().last_frame;
        assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
        let phase = continuation(&session, Duration::from_millis(13));
        session.restore_time_continuation(phase).unwrap();
        assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
        assert!(session.paused_frame_complete());
        let before = counts(&session);
        let before_time = time_resources(&session);
        let fault =
            RuntimeFault::engine(RuntimeFaultKind::RequiredService, "test.winit-scope-output");
        let reporter = session.runtime().fault_reporter();
        let owned = Box::new("original owned result".to_owned());
        let original = std::ptr::from_ref(&*owned);
        let outcome = session
            .with_driver_scope(|_| {
                reporter.report(fault.clone());
                if reject { Err(owned) } else { Ok(owned) }
            })
            .unwrap();
        let returned = match outcome.output {
            Ok(output) => {
                assert!(!reject);
                output
            }
            Err(output) => {
                assert!(reject);
                output
            }
        };
        assert_eq!(std::ptr::from_ref(&*returned), original);
        assert_eq!(outcome.post_operation_fault, Some(fault.clone()));
        assert_eq!(session.runtime().fault(), Some(&fault));
        assert!(!session.paused_frame_complete());
        assert_eq!(time_resources(&session), before_time);
        let unavailable =
            RuntimeTimeContinuationError::Rejected(RuntimeTimeContinuationRejection::Unavailable {
                state: RuntimeState::Faulted,
            });
        assert_eq!(
            session.capture_time_continuation(),
            Err(unavailable.clone())
        );
        assert_eq!(session.restore_time_continuation(phase), Err(unavailable));
        assert!(matches!(
            session.request_control(RuntimeControl::Resume),
            RuntimeControlRequestResult::Rejected(_)
        ));
        if immediately_close {
            session.request_close();
        }
        assert_eq!(poll_cpu(&mut session), WinitRunProgress::Retired);
        assert_eq!(counts(&session), before);
        assert_eq!(time_resources(&session), before_time);
        assert_eq!(
            session.into_retired().unwrap().result,
            Err(runtime_fault_error(&fault))
        );
    }
}

#[cfg(not(target_os = "ios"))]
#[test]
fn accepted_stop_supersedes_pending_control_and_fences_driver_input_before_the_next_poll() {
    for control in [RuntimeControl::Pause, RuntimeControl::Resume] {
        let mut session = cpu_session(counted_time_app(false), WinitControlFlow::Wait);
        let now = session.app.as_ref().unwrap().last_frame + Duration::from_millis(13);
        assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
        if control == RuntimeControl::Resume {
            accepted(session.request_control(RuntimeControl::Pause));
            assert_eq!(poll_cpu_at(&mut session, now), WinitRunProgress::Running);
        }
        let before = counts(&session);
        let before_time = time_resources(&session);
        assert_eq!(before_time.2.remainder(), Duration::from_millis(13));
        let phase = continuation(&session, Duration::from_millis(13));
        let pending = accepted(session.request_control(control));
        let stop = accepted(session.request_control(RuntimeControl::Stop));
        assert_eq!(
            session.control_status(pending),
            Some(RuntimeControlStatus::Failed(
                nara_app::RuntimeControlFailure::SupersededByStop
            ))
        );
        assert!(session.app.as_ref().unwrap().shutdown.is_started());
        assert!(matches!(
            session.with_driver_scope(|_| panic!("closed input must not run")),
            Err(RuntimeScopeError::Unavailable { .. })
        ));
        assert!(matches!(
            session.request_control(RuntimeControl::Resume),
            RuntimeControlRequestResult::Rejected(_)
        ));
        assert!(matches!(
            session.restore_time_continuation(phase),
            Err(RuntimeTimeContinuationError::Rejected(
                RuntimeTimeContinuationRejection::Unavailable { .. }
            ))
        ));
        assert_eq!(session.execute(), WinitRunProgress::Retired);
        assert_eq!(
            session.control_status(stop),
            Some(RuntimeControlStatus::Applied)
        );
        assert_eq!(counts(&session), before);
        assert_eq!(time_resources(&session), before_time);
        session.request_close();
        assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Retired);
        assert_eq!(counts(&session), before);
        assert_eq!(
            session.into_retired().unwrap().result,
            Ok(AppExit::Requested)
        );
    }
}

#[cfg(not(target_os = "ios"))]
#[test]
fn incomplete_runtime_close_stays_with_the_original_owner_until_explicit_retry() {
    let released = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let runtime = pending_runtime(
        window_app(),
        released.clone(),
        polls.clone(),
        Duration::ZERO,
    );
    let generation = runtime.generation();
    let mut session = WinitSession {
        app: Some(platform_app(runtime)),
        event_loop: None,
        executed: false,
    };
    let _release_on_failure = ReleaseOnDrop(released.clone());
    session.request_close();
    assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Incomplete);
    assert_eq!(session.runtime().state(), RuntimeState::CloseIncomplete);
    let before = polls.load(Ordering::SeqCst);
    let deadline = session.app.as_ref().unwrap().retirement_deadline;
    let original = session.app.as_ref().unwrap().failure();
    released.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Incomplete);
        assert_eq!(polls.load(Ordering::SeqCst), before);
        assert_eq!(session.app.as_ref().unwrap().retirement_deadline, deadline);
    }
    session.request_close();
    assert_eq!(session.app.as_ref().unwrap().retirement_deadline, deadline);
    session = *session.into_retired().unwrap_err();
    assert_eq!(session.runtime().generation(), generation);
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert!(polls.load(Ordering::SeqCst) > before);
    let retired = session.into_retired().unwrap();
    assert_eq!(retired.runtime.generation(), generation);
    assert_eq!(retired.result, Err(original.unwrap()));
}

#[cfg(not(target_os = "ios"))]
#[test]
fn bounded_presentation_cleanup_is_latched_without_renewing_its_budget() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let driver = TestPresentation::new(handles);
    driver.released.set(false);
    let released = driver.released.clone();
    let observations = driver.observations.clone();
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    {
        let app = session.app.as_mut().unwrap();
        app.presentation = Box::new(driver);
        app.native_retirement_budget = Duration::ZERO;
    }
    session.request_close();
    let progress = session.poll(Duration::ZERO);
    released.set(true);
    assert_eq!(progress, WinitRunProgress::Incomplete);
    assert_eq!(session.runtime().state(), RuntimeState::Stopped);
    let deadline = session.app.as_ref().unwrap().retirement_deadline;
    let retired_calls = observations.borrow().retired_states.len();
    assert_eq!(session.poll(Duration::ZERO), WinitRunProgress::Incomplete);
    assert_eq!(session.app.as_ref().unwrap().retirement_deadline, deadline);
    assert_eq!(observations.borrow().retired_states.len(), retired_calls);
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert!(observations.borrow().retired_states.len() > retired_calls);
    assert_eq!(
        session.into_retired().unwrap().result,
        Err(AppRunError::runner(
            "native session retirement budget expired"
        ))
    );
}

#[test]
fn paused_frame_with_a_presentation_exit_never_authorizes_capture() {
    let app = counted_app(true);
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let mut driver = TestPresentation::new(handles);
    driver.exit = Some(AppExit::Requested);
    let mut session = cpu_session(app, WinitControlFlow::Wait);
    session.app.as_mut().unwrap().presentation = Box::new(driver);
    assert_eq!(poll_cpu(&mut session), WinitRunProgress::Retiring);
    assert!(!session.paused_frame_complete());
    assert_eq!(counts(&session).last, 1);
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert_eq!(
        session.into_retired().unwrap().result,
        Ok(AppExit::Requested)
    );
}

#[test]
fn pump_wait_caps_preserve_immediate_work_and_earlier_owner_deadlines() {
    let cap = Duration::from_millis(5);
    assert_eq!(bounded_pump_timeout(None, Some(cap)), Some(cap));
    assert_eq!(
        bounded_pump_timeout(Some(Duration::from_secs(1)), Some(cap)),
        Some(cap)
    );
    assert_eq!(
        bounded_pump_timeout(Some(Duration::from_millis(1)), Some(cap)),
        Some(Duration::from_millis(1))
    );
    assert_eq!(
        bounded_pump_timeout(Some(Duration::ZERO), Some(cap)),
        Some(Duration::ZERO)
    );
    assert_eq!(bounded_pump_timeout(None, None), None);
    assert_eq!(bounded_pump_timeout(Some(cap), None), Some(cap));
}

#[test]
fn wait_uses_the_live_recovery_clock_and_cancels_on_close() {
    use crate::{ApplicationPhase, LifecycleEvent as Event, LifecycleStateMachine};
    let mut state = platform_app(start_runtime(window_app()));
    state.control_flow = WinitControlFlow::Wait;
    state.frame_requested = false;
    let now = Instant::now();
    let lifecycle = |state: &WinitApp| {
        state
            .runtime
            .world()
            .resource::<LifecycleStateMachine>()
            .application()
    };
    assert_eq!(lifecycle(&state), ApplicationPhase::Active);
    let machine = state.runtime.world().resource::<LifecycleStateMachine>();
    machine.record(Event::DeviceRequestFailed).unwrap();
    let expected = EventLoopDirective::WaitUntil(now + Duration::from_millis(100));
    assert_eq!(state.maintain_transition(now), expected);
    assert_eq!(
        state.maintain_transition(now + Duration::from_millis(30)),
        expected
    );
    state.set_native_resumed(false);
    assert_eq!(lifecycle(&state), ApplicationPhase::Suspended);
    assert_eq!(state.maintain_transition(now), EventLoopDirective::Wait);
    state.set_native_resumed(true);
    state.frame_requested = false;
    assert_eq!(state.maintain_transition(now), expected);
    state.begin_shutdown_transition(now);
    for _ in 0..8 {
        if state.shutdown == WinitShutdownState::Complete {
            break;
        }
        state.poll_native_shutdown_once(now);
    }
    assert_eq!(lifecycle(&state), ApplicationPhase::Closed);
    assert_eq!(
        state
            .runtime
            .world()
            .resource::<LifecycleStateMachine>()
            .next_wake(),
        None
    );
    finish_unit_app(state);
}

#[cfg(not(target_os = "ios"))]
#[test]
fn handoff_replays_original_warning_times_once_after_resume() {
    use crate::{MemoryPressureLevel::*, PlatformServiceState};
    let mut app = platform_app(start_runtime(window_app()));
    let now = Instant::now();
    let mut warnings = vec![now, now + Duration::from_secs(6)];
    app.replay_memory_warnings(&mut warnings).unwrap();
    assert!(warnings.is_empty());
    app.service_boundary_transition(now);
    assert_eq!(
        app.runtime
            .world()
            .resource::<PlatformServiceState>()
            .memory_pressure,
        Warning
    );
    app.deliver_memory_warning(now + Duration::from_secs(11))
        .unwrap();
    app.service_boundary_transition(now);
    assert_eq!(
        app.runtime
            .world()
            .resource::<PlatformServiceState>()
            .memory_pressure,
        Critical
    );
    finish_unit_app(app);
}

#[test]
fn os_owned_budget_expiry_keeps_a_bounded_deadline_for_late_retirement() {
    let mut state = platform_app(start_runtime(window_app()));
    state.os_owned = true;
    state.native_retirement_budget = Duration::ZERO;
    let driver = TestPresentation::new(state.backend_windows.clone());
    driver.released.set(false);
    let released = driver.released.clone();
    state.presentation = Box::new(driver);
    let now = Instant::now();
    state.begin_shutdown_transition(now);
    assert!(
        matches!(state.about_to_wait_transition(now), EventLoopDirective::WaitUntil(at) if at > now)
    );
    let deadline = state.retirement_deadline.unwrap();
    assert!(!state.cleanup_incomplete);
    assert!(matches!(
        state.about_to_wait_transition(now + RUNTIME_CLOSE_POLL_INTERVAL),
        EventLoopDirective::WaitUntil(_)
    ));
    assert_eq!(state.retirement_deadline, Some(deadline));
    assert_eq!(
        state.about_to_wait_transition(deadline),
        EventLoopDirective::Exit
    );
    assert!(state.cleanup_incomplete);
    assert_eq!(state.shutdown, WinitShutdownState::Retiring);
    released.set(true);
    state.finish_os_shutdown();
    assert_eq!(state.shutdown, WinitShutdownState::Complete);
    assert!(
        state
            .failure()
            .unwrap()
            .to_string()
            .contains("budget expired")
    );
}

#[test]
fn os_owned_retries_close_without_renewing_the_deadline() {
    let released = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let mut state = platform_app(pending_runtime(
        window_app(),
        released.clone(),
        polls.clone(),
        Duration::ZERO,
    ));
    state.os_owned = true;
    let now = Instant::now();
    state.begin_shutdown_transition(now);
    let deadline = state.retirement_deadline;
    assert!(
        matches!(state.about_to_wait_transition(now), EventLoopDirective::WaitUntil(at) if at > now)
    );
    assert_eq!(state.runtime.state(), RuntimeState::CloseIncomplete);
    let before = polls.load(Ordering::SeqCst);
    released.store(true, Ordering::SeqCst);
    for _ in 0..4 {
        if state.about_to_wait_transition(now) == EventLoopDirective::Exit {
            break;
        }
    }
    assert!(polls.load(Ordering::SeqCst) > before);
    assert_eq!(state.retirement_deadline, deadline);
    assert_eq!(state.shutdown, WinitShutdownState::Complete);
    assert_eq!(state.runtime.state(), RuntimeState::Stopped);
}

#[test]
fn destroyed_then_exiting_finishes_without_another_wait_boundary() {
    exercise_final_close(WinitApp::finish_os_shutdown);
}

fn exercise_final_close(exit: impl FnOnce(&mut WinitApp)) {
    let released = Arc::new(AtomicBool::new(false));
    let runtime = pending_runtime(
        window_app(),
        released.clone(),
        Arc::default(),
        Duration::ZERO,
    );
    let mut state = platform_app(runtime);
    state.os_owned = true;
    let id = WindowId::PRIMARY;
    let native = WinitWindowId::dummy();
    let events = register_test_provider(&state.backend_windows, id);
    let mut driver = TestPresentation::new(state.backend_windows.clone());
    driver.add_surface(id, events.clone());
    driver.released.set(false);
    let ready = driver.released.clone();
    state.presentation = Box::new(driver);
    state.owned_window_ids.insert(id);
    state.nara_windows_by_winit.insert(native, id);
    state
        .handle_destroyed_window(native, Instant::now())
        .unwrap();
    assert_eq!(state.shutdown, WinitShutdownState::Retiring);
    ready.set(true);
    released.store(true, Ordering::SeqCst);
    exit(&mut state);
    assert_eq!(state.runtime.state(), RuntimeState::Stopped);
    assert_eq!(state.shutdown, WinitShutdownState::Complete);
    assert_eq!(*events.lock().unwrap(), vec!["surface", "provider"]);
}

#[test]
fn synthetic_and_real_destruction_share_one_accessibility_close() {
    struct Accessibility(Rc<Cell<usize>>);
    impl crate::WindowAccessibilityHost for Accessibility {
        fn closed(&self, id: WindowId) {
            assert_eq!(id, WindowId::PRIMARY);
            self.0.set(self.0.get() + 1);
        }
        fn poll(&self, _: &mut crate::WindowAccessibilityState) {}
        fn flush(&self, _: &nara_ecs::World) {}
    }
    for synthetic_first in [false, true] {
        let calls = Rc::new(Cell::new(0));
        let mut app = window_app();
        crate::register_accessibility_host(app.world_mut().unwrap(), Accessibility(calls.clone()));
        let mut state = platform_app(start_runtime(app));
        let id = WindowId::PRIMARY;
        let native = WinitWindowId::dummy();
        register_test_provider(&state.backend_windows, id);
        state.owned_window_ids.insert(id);
        state.accessibility_windows.insert(id);
        state.nara_windows_by_winit.insert(native, id);
        if synthetic_first {
            state.close_accessibility(id);
            assert_eq!(calls.get(), 1);
        }
        state
            .handle_destroyed_window(native, Instant::now())
            .unwrap();
        state.close_accessibility(id);
        finish_unit_app(state);
        assert_eq!(calls.get(), 1);
    }
}

#[cfg(target_os = "windows")]
#[test]
fn os_owned_callbacks_wait_for_delayed_destroyed_and_drain_memory_warnings() {
    use winit::platform::windows::EventLoopBuilderExtWindows;
    // Obtain an actual ActiveEventLoop without creating a visible platform window.
    struct Probe(bool);
    impl ApplicationHandler<WinitUserEvent> for Probe {
        fn resumed(&mut self, _: &ActiveEventLoop) {}
        fn window_event(&mut self, _: &ActiveEventLoop, _: WinitWindowId, _: WinitWindowEvent) {}
        fn about_to_wait(&mut self, active: &ActiveEventLoop) {
            if std::mem::replace(&mut self.0, true) {
                return;
            }
            exercise_final_close(|app| app.exiting(active));
            let mut warnings = Vec::new();
            let mut resumed = true;
            let mut drain = event_loop::WinitHandoffDrain::new(&mut resumed, &mut warnings, None);
            drain.memory_warning(active);
            drain.memory_warning(active);
            assert_eq!(warnings.len(), 2);
            let mut state = platform_app(start_runtime(window_app()));
            state.os_owned = true;
            state.replay_memory_warnings(&mut warnings).unwrap();
            state.about_to_wait(active);
            assert_eq!(
                state
                    .runtime
                    .world()
                    .resource::<crate::PlatformServiceState>()
                    .memory_pressure,
                crate::MemoryPressureLevel::Critical
            );

            let id = WindowId::PRIMARY;
            let native = WinitWindowId::dummy();
            register_test_provider(&state.backend_windows, id);
            state.owned_window_ids.insert(id);
            state.nara_windows_by_winit.insert(native, id);
            state.native_retirement_budget = Duration::ZERO;
            state.begin_shutdown_transition(Instant::now());
            state.about_to_wait(active);
            assert!(!active.exiting());
            assert!(matches!(active.control_flow(), ControlFlow::WaitUntil(_)));
            assert!(state.providers_released);
            assert_eq!(state.shutdown, WinitShutdownState::Retiring);
            state.window_event(active, native, WinitWindowEvent::Destroyed);
            assert_eq!(state.shutdown, WinitShutdownState::Complete);
            assert!(active.exiting());
            state.exiting(active);
        }
    }
    let mut event_loop = EventLoop::<WinitUserEvent>::with_user_event()
        .with_any_thread(true)
        .build()
        .unwrap();
    let mut probe = Probe(false);
    event_loop.pump_app_events(Some(Duration::ZERO), &mut probe);
    assert!(probe.0);
}
