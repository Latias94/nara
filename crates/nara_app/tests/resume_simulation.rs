use ResumeSimulationPolicy::*;
use nara_app::*;
use std::{num::NonZeroU32, time::Duration};
const DAY: Duration = Duration::from_secs(86400);
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn runtime(policy: ResumeSimulationPolicy, scale: f32) -> RuntimeInstance {
    let mut app = App::new();
    app.insert_resource(
        FixedTime::new(ms(10))
            .unwrap()
            .with_max_steps_per_frame(5)
            .unwrap()
            .with_max_debt_steps(5)
            .unwrap()
            .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
    )
    .unwrap();
    app.insert_resource(RuntimeTimeSettings::new(false, scale, ms(100)).unwrap())
        .unwrap();
    app.insert_resource(ResumeSimulationSettings {
        policy,
        ..Default::default()
    })
    .unwrap();
    RuntimeInstance::start(app).unwrap()
}
fn drive(r: &mut RuntimeInstance, delta: Duration) -> RuntimeFrameStatus {
    r.drive_elapsed(delta).unwrap().frame().unwrap().status
}
fn resume(r: &mut RuntimeInstance, d: Duration) {
    r.suspend_simulation().unwrap();
    r.resume_simulation(d).unwrap();
}
fn report(r: &RuntimeInstance) -> ResumeSimulationReport {
    *r.world().resource::<ResumeSimulationReport>()
}
#[test]
fn freeze_rebases_real_and_virtual_clocks() {
    let mut r = runtime(Freeze, 1.);
    let gap = Duration::from_secs(1800);
    drive(&mut r, ms(5));
    resume(&mut r, gap);
    let s = drive(&mut r, gap);
    assert_eq!(
        (s.real_delta, s.virtual_delta, s.fixed_remainder),
        (Duration::ZERO, Duration::ZERO, ms(5))
    );
    assert_eq!(r.world().resource::<RealTime>().elapsed(), ms(5));
    assert_eq!(report(&r).discarded_duration, gap);
    assert_eq!(drive(&mut r, ms(5)).fixed_tick, 1);
}
#[test]
fn freeze_preserves_legal_debt() {
    let mut r = runtime(Freeze, 1.);
    drive(&mut r, ms(95));
    resume(&mut r, DAY);
    let s = drive(&mut r, DAY);
    assert_eq!(
        (s.fixed_steps, s.fixed_debt, s.fixed_remainder),
        (0, ms(40), ms(5))
    );
    assert_eq!(drive(&mut r, ms(0)).fixed_steps, 4);
}
#[test]
fn day_is_bounded() {
    let mut r = runtime(BoundedCatchUp, 1.);
    resume(&mut r, DAY);
    assert_eq!(drive(&mut r, DAY).fixed_steps, 3);
    assert_eq!(report(&r).discarded_duration, DAY - ms(50));
}
#[test]
fn fast_scaled_resume_discards_excess() {
    let mut r = runtime(BoundedCatchUp, 10.);
    resume(&mut r, DAY);
    assert_eq!(drive(&mut r, DAY).virtual_delta, ms(30));
    assert_eq!(report(&r).discarded_virtual_delta, ms(470));
    assert_eq!(drive(&mut r, ms(0)).fixed_steps, 0);
}
#[test]
fn existing_debt_obeys_local_limit() {
    let mut r = runtime(BoundedCatchUp, 10.);
    drive(&mut r, ms(10));
    resume(&mut r, DAY);
    let s = drive(&mut r, DAY);
    assert_eq!(
        (s.fixed_steps, s.fixed_debt, s.virtual_delta),
        (3, ms(20), ms(0))
    );
    assert_eq!(drive(&mut r, ms(0)).fixed_steps, 2);
}
#[test]
fn partial_debt_reduces_headroom() {
    let mut r = runtime(BoundedCatchUp, 1.);
    drive(&mut r, ms(65));
    resume(&mut r, DAY);
    let s = drive(&mut r, DAY);
    assert_eq!(
        (s.fixed_steps, s.fixed_debt, s.virtual_delta),
        (3, ms(0), ms(15))
    );
}
#[test]
fn zero_scale_admits_nothing() {
    let mut r = runtime(BoundedCatchUp, 0.);
    resume(&mut r, DAY);
    assert_eq!(drive(&mut r, DAY).virtual_delta, ms(0));
}
#[test]
fn pause_is_independent() {
    let mut r = runtime(BoundedCatchUp, 1.);
    r.request_control(RuntimeControl::Pause);
    r.suspend_simulation().unwrap();
    drive(&mut r, DAY);
    assert_eq!(
        r.simulation_availability(),
        SimulationAvailability::Suspended
    );
    r.resume_simulation(DAY).unwrap();
    assert_eq!(drive(&mut r, DAY).fixed_tick, 0);
    assert_eq!(r.state(), RuntimeState::Paused);
    assert_eq!(
        r.simulation_availability(),
        SimulationAvailability::UserPaused
    );
}
#[test]
fn duplicates_do_not_admit_twice() {
    let mut r = runtime(BoundedCatchUp, 1.);
    r.suspend_simulation().unwrap();
    resume(&mut r, ms(10));
    r.resume_simulation(DAY).unwrap();
    assert_eq!(drive(&mut r, DAY).fixed_tick, 1);
    r.resume_simulation(DAY).unwrap();
    assert_eq!(drive(&mut r, ms(0)).fixed_tick, 1);
    assert_eq!(report(&r).resume_serial, 1);
}
#[test]
fn external_maintenance_and_ack() {
    let mut r = runtime(ExternalAuthoritativeTime, 1.);
    resume(&mut r, DAY);
    assert_eq!(drive(&mut r, DAY).fixed_tick, 0);
    assert_eq!(drive(&mut r, ms(50)).fixed_tick, 0);
    assert_eq!(r.world().resource::<RealTime>().elapsed(), ms(50));
    r.acknowledge_authoritative_resume(report(&r).resume_serial)
        .unwrap();
    assert_eq!(drive(&mut r, ms(10)).fixed_tick, 1);
    assert!(!report(&r).awaiting_authority);
}
#[test]
fn stale_and_duplicate_ack_rejected() {
    let mut r = runtime(ExternalAuthoritativeTime, 1.);
    resume(&mut r, DAY);
    resume(&mut r, DAY);
    assert_eq!(
        r.acknowledge_authoritative_resume(1),
        Err(ResumeSimulationError::StaleSerial)
    );
    r.acknowledge_authoritative_resume(2).unwrap();
    assert_eq!(
        r.acknowledge_authoritative_resume(2),
        Err(ResumeSimulationError::StaleSerial)
    );
}
#[test]
fn close_seals_pending_resume() {
    let mut r = runtime(ExternalAuthoritativeTime, 1.);
    resume(&mut r, DAY);
    r.request_control(RuntimeControl::Stop);
    assert_eq!(
        r.acknowledge_authoritative_resume(1),
        Err(ResumeSimulationError::Closing)
    );
    assert!(r.drive_elapsed(DAY).unwrap().frame().is_none());
    assert_eq!(r.simulation_availability(), SimulationAvailability::Closing);
}
#[test]
fn exact_replay_ignores_policy() {
    let replay = |policy| {
        let mut a = App::new();
        a.insert_resource(ResumeSimulationSettings {
            policy,
            ..Default::default()
        })
        .unwrap();
        a.step_fixed(ms(5)).unwrap();
        a.replay_fixed_frame(ms(7), NonZeroU32::new(6).unwrap())
            .unwrap()
            .status
    };
    let baseline = replay(Freeze);
    assert_eq!(baseline.fixed_elapsed, ms(47));
    assert_eq!(baseline, replay(BoundedCatchUp));
    assert_eq!(baseline, replay(ExternalAuthoritativeTime));
}

#[test]
fn accepted_fraction_carries_and_clipped_fraction_does_not() {
    let mut r = runtime(BoundedCatchUp, 0.5);
    let ns = Duration::from_nanos(1);
    resume(&mut r, ns);
    drive(&mut r, ns);
    assert_eq!(drive(&mut r, ns).virtual_delta, ns);
    let mut r = runtime(BoundedCatchUp, 1.5);
    resume(&mut r, ms(20) + ns);
    assert_eq!(drive(&mut r, DAY).virtual_delta, ms(30));
    assert_eq!(drive(&mut r, ns).virtual_delta, ns);
}
#[test]
fn external_wait_masks_pause_without_clearing_it() {
    let mut r = runtime(ExternalAuthoritativeTime, 1.);
    r.request_control(RuntimeControl::Pause);
    drive(&mut r, ms(1));
    resume(&mut r, DAY);
    assert_eq!(
        r.simulation_availability(),
        SimulationAvailability::AwaitingAuthority
    );
    drive(&mut r, DAY);
    r.acknowledge_authoritative_resume(1).unwrap();
    assert_eq!(
        r.simulation_availability(),
        SimulationAvailability::UserPaused
    );
    assert_eq!(drive(&mut r, ms(50)).fixed_tick, 0);
}

fn overloaded(step: Duration, policy: FixedCatchUpPolicy) -> App {
    let mut app = App::new();
    app.insert_resource(
        FixedTime::new(step)
            .unwrap()
            .with_max_steps_per_frame(5)
            .unwrap()
            .with_max_debt_steps(120)
            .unwrap()
            .with_catch_up_policy(policy),
    )
    .unwrap();
    app.insert_resource(RuntimeTimeSettings::new(false, 1., DAY).unwrap())
        .unwrap();
    app
}

#[test]
fn sustained_overload_discards_only_the_excess() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::DiscardExcess);
    for frame in 1..=10_000 {
        let s = app.update_with_delta(ms(250)).unwrap().status;
        assert_eq!(
            (s.fixed_steps, s.fixed_tick, s.fixed_discarded, s.fixed_debt),
            (5, frame * 5, ms(200), ms(0))
        );
    }
    let mut app = overloaded(Duration::from_nanos(1), FixedCatchUpPolicy::DiscardExcess);
    let s = app.update_with_delta(DAY).unwrap().status;
    assert_eq!(s.fixed_steps, 5);
    assert_eq!(s.fixed_discarded, DAY - Duration::from_nanos(5));
}

#[test]
fn preserve_debt_rejects_seventh_frame_before_committing() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    for frame in 1..=6 {
        let s = app.update_with_delta(ms(250)).unwrap().status;
        assert_eq!((s.fixed_steps, s.fixed_debt), (5, ms(frame * 200)));
    }
    app.update_with_delta(ms(250)).unwrap_err();
    let fault = app
        .world()
        .resource::<RuntimeFaultReporter>()
        .fault()
        .unwrap();
    assert!(matches!(
        fault.app_error(),
        Some(AppRunError::Time {
            error: TimeFrameError::Fixed(FixedTimeError::CatchUpDebtExceeded {
                pending_steps: 145,
                ..
            })
        })
    ));
    assert_eq!(app.world().resource::<FixedTime>().tick(), 30);
    let mut clock = FixedTime::new(ms(10)).unwrap();
    assert_eq!(
        clock.set_max_steps_per_frame(0),
        Err(TimeSettingsError::ZeroMaxFixedStepsPerFrame)
    );
    assert_eq!(
        clock.set_max_debt_steps(0),
        Err(TimeSettingsError::ZeroMaxFixedDebtSteps)
    );
}

#[test]
fn exact_batch_preserves_elapsed_overload() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.update_with_delta(ms(255)).unwrap();
    let s = app
        .step_fixed_batch(ms(10), NonZeroU32::new(100).unwrap())
        .unwrap()
        .status;
    assert_eq!(
        (s.fixed_steps, s.fixed_tick, s.fixed_debt, s.fixed_remainder),
        (100, 105, ms(200), ms(5))
    );
}

#[test]
fn interrupted_batch_survives_continuation() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.add_fixed_tick_gate(|world| {
        world.resource::<FixedTime>().tick() == 0 || world.resource::<RealTime>().frame > 1
    });
    let mut r = RuntimeInstance::start(app).unwrap();
    let s = drive(&mut r, ms(95));
    assert_eq!(
        (s.fixed_steps, s.fixed_debt, s.fixed_remainder),
        (1, ms(40), ms(5))
    );
    assert_eq!(r.world().resource::<FixedTime>().unfinished_steps(), 4);
    r.request_control(RuntimeControl::Pause);
    drive(&mut r, ms(0));
    let saved = r.capture_time_continuation().unwrap();
    r.restore_time_continuation(saved).unwrap();
    r.request_control(RuntimeControl::Resume);
    assert!(drive(&mut r, DAY).simulation_paused);
    let s = drive(&mut r, ms(0));
    assert_eq!(
        (
            s.fixed_steps,
            s.fixed_tick,
            s.virtual_delta,
            s.fixed_remainder
        ),
        (5, 6, ms(0), ms(5))
    );
    assert_eq!(drive(&mut r, ms(0)).fixed_tick, 9);
}

#[test]
fn bounded_resume_uses_local_limit_before_global_cap() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.insert_resource(ResumeSimulationSettings {
        policy: BoundedCatchUp,
        max_steps: NonZeroU32::new(2).unwrap(),
        ..Default::default()
    })
    .unwrap();
    let mut r = RuntimeInstance::start(app).unwrap();
    drive(&mut r, ms(95));
    resume(&mut r, DAY);
    let s = drive(&mut r, DAY);
    assert_eq!(
        (
            s.fixed_steps,
            s.fixed_tick,
            s.virtual_delta,
            s.fixed_remainder
        ),
        (2, 7, ms(0), ms(5))
    );
    assert_eq!(drive(&mut r, ms(0)).fixed_tick, 9);
}

#[test]
fn same_frame_resume_cannot_spend_elapsed_admission_twice() {
    use nara_ecs::{Res, ResMut, Resource};
    #[derive(Resource, Default)]
    struct Snapshot(Option<(FixedTime, RealTime, VirtualTime)>);
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.init_resource::<Snapshot>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |fixed: Res<FixedTime>,
             real: Res<RealTime>,
             virtual_time: Res<VirtualTime>,
             mut saved: ResMut<Snapshot>| {
                if fixed.tick() == 1 {
                    saved.0 = Some((*fixed, *real, *virtual_time));
                }
            },
        )
        .unwrap();
    let full = app.update_with_delta(ms(255)).unwrap().status;
    let (fixed, real, virtual_time) = app.world().resource::<Snapshot>().0.unwrap();
    let mut restored = App::new();
    restored
        .insert_resource(fixed)
        .unwrap()
        .insert_resource(real)
        .unwrap()
        .insert_resource(virtual_time)
        .unwrap();
    assert!(matches!(
        restored.resume_fixed_frame(ms(10), NonZeroU32::new(5).unwrap()),
        Err(AppRunError::Time {
            error: TimeFrameError::Fixed(FixedTimeError::InvalidFrameResume { available: 4, .. })
        })
    ));
    let resumed = restored
        .resume_fixed_frame(ms(10), NonZeroU32::new(4).unwrap())
        .unwrap()
        .status;
    assert_eq!(
        (
            resumed.fixed_steps,
            resumed.fixed_tick,
            resumed.fixed_remainder,
            resumed.fixed_debt
        ),
        (5, 5, ms(5), ms(200))
    );
    assert_eq!(resumed.virtual_delta, full.virtual_delta);
    assert_eq!(
        restored.world().resource::<VirtualTime>(),
        app.world().resource::<VirtualTime>()
    );
}

#[test]
fn interrupted_policy_change_cannot_discard_reserved_ticks() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_max_debt_steps(1)
        .unwrap();
    app.add_fixed_tick_gate(|world| {
        let frame = world.resource::<RealTime>().frame;
        frame > 2 || world.resource::<FixedTime>().tick() < frame.max(1)
    });
    for delta in [ms(60), ms(50)] {
        assert_eq!(app.update_with_delta(delta).unwrap().status.fixed_steps, 1);
    }
    let before = *app.world().resource::<FixedTime>();
    assert_eq!(before.unfinished_steps(), 8);
    assert_eq!(
        before.try_with_catch_up_policy(FixedCatchUpPolicy::DiscardExcess),
        Err(TimeSettingsError::FixedFrameActive)
    );
    let changed = before.with_catch_up_policy(FixedCatchUpPolicy::DiscardExcess);
    app.world_mut().unwrap().insert_resource(changed);
    let status = app.update_with_delta(Duration::ZERO).unwrap().status;
    assert_eq!(changed, before);
    assert_eq!(status.fixed_steps, 5);
    let parts = app.capture_fixed_clock().unwrap().parts();
    assert_eq!(parts.unfinished_steps, 3);
    assert!(parts.pending >= parts.timestep * parts.unfinished_steps);
    assert_eq!(status.fixed_debt, ms(10));
    FixedClockSnapshot::try_from_parts(parts).unwrap();
}

#[test]
fn debt_reconfiguration_preserves_portable_clock() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_max_debt_steps(4)
        .unwrap();
    assert_eq!(
        app.update_with_delta(ms(95)).unwrap().status.fixed_debt,
        ms(40)
    );
    let original = app.capture_fixed_clock().unwrap();
    for shrink_step in [false, true] {
        let mut clock = app.world_mut().unwrap().resource_mut::<FixedTime>();
        let result = if shrink_step {
            clock.set_timestep(ms(1))
        } else {
            clock.set_max_debt_steps(1)
        };
        let snapshot = app.capture_fixed_clock().unwrap();
        assert_eq!(
            FixedClockSnapshot::try_from_parts(snapshot.parts()).unwrap(),
            original
        );
        assert!(result.is_err());
    }
}

#[test]
fn blocked_step_ticket_survives_until_commit_or_stop() {
    for stop in [false, true] {
        let mut app = App::new();
        app.add_fixed_tick_gate(|world| world.resource::<RealTime>().frame >= 3);
        let mut r = RuntimeInstance::start(app).unwrap();
        r.request_control(RuntimeControl::Pause);
        drive(&mut r, ms(0));
        let RuntimeControlRequestResult::Accepted(ticket) =
            r.request_control(RuntimeControl::StepFixedTick)
        else {
            panic!()
        };
        assert_eq!(drive(&mut r, ms(10)).fixed_steps, 0);
        assert_eq!(
            r.control_status(ticket),
            Some(RuntimeControlStatus::Pending)
        );
        assert_eq!(r.pending_control(), Some(RuntimeControl::StepFixedTick));
        if stop {
            assert!(matches!(
                r.request_control(RuntimeControl::Stop),
                RuntimeControlRequestResult::Accepted(_)
            ));
            assert_eq!(
                r.control_status(ticket),
                Some(RuntimeControlStatus::Failed(
                    RuntimeControlFailure::SupersededByStop
                ))
            );
            assert_eq!(
                r.drive(Duration::ZERO).unwrap().state(),
                RuntimeState::Stopping
            );
        } else {
            assert_eq!(drive(&mut r, ms(10)).fixed_steps, 1);
            assert_eq!(
                r.control_status(ticket),
                Some(RuntimeControlStatus::Applied)
            );
            assert_eq!(r.pending_control(), None);
        }
    }
}

#[test]
fn timeline_restore_immediately_projects_managed_pause() {
    for paused in [false, true] {
        let mut r = runtime(Freeze, 1.0);
        if paused {
            r.request_control(RuntimeControl::Pause);
        }
        drive(&mut r, ms(0));
        let snapshot = r.capture_fixed_timeline().unwrap();
        let control = if paused {
            RuntimeControl::Resume
        } else {
            RuntimeControl::Pause
        };
        r.request_control(control);
        drive(&mut r, ms(0));
        assert_ne!(r.state() == RuntimeState::Paused, paused);
        r.restore_fixed_timeline(&snapshot).unwrap();
        assert_eq!(
            r.state(),
            if paused {
                RuntimeState::Paused
            } else {
                RuntimeState::Running
            }
        );
        assert_eq!(
            r.world()
                .resource::<EffectivePauseState>()
                .simulation_paused,
            paused
        );
        let availability = if paused {
            SimulationAvailability::UserPaused
        } else {
            SimulationAvailability::Active
        };
        assert_eq!(r.simulation_availability(), availability);
        assert_eq!(
            *r.world().resource::<SimulationAvailability>(),
            availability
        );
        if paused {
            assert!(matches!(
                r.capture_time_continuation(),
                Err(RuntimeTimeContinuationError::Rejected(
                    RuntimeTimeContinuationRejection::IncompletePausedFrame
                ))
            ));
        }
        assert!(matches!(
            r.request_control(control),
            RuntimeControlRequestResult::Accepted(_)
        ));
    }
}

#[test]
fn bounded_resume_blocked_after_admission_has_a_portable_zero_step_clock() {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.insert_resource(ResumeSimulationSettings {
        policy: BoundedCatchUp,
        max_steps: NonZeroU32::new(2).unwrap(),
        ..Default::default()
    })
    .unwrap();
    // The gate opens for planning, then closes before the first resumed tick.
    app.add_fixed_tick_gate(|world| world.resource::<RealTime>().frame < 2);
    let mut r = RuntimeInstance::start(app).unwrap();
    drive(&mut r, ms(95));
    resume(&mut r, DAY);
    let status = drive(&mut r, DAY);
    assert_eq!(status.fixed_steps, 0);
    assert_eq!(status.fixed_tick, 5);
    r.capture_fixed_timeline().unwrap();
    assert!(!status.fixed_steps_capped);
}

#[test]
fn blocked_step_delivers_service_exit_without_retrying_the_ticket() {
    let mut app = App::new();
    app.add_fixed_tick_gate(|_| false);
    app.add_systems(CoreStage::TaskUpdate, |world: &mut nara_ecs::World| {
        if world.resource::<RealTime>().frame == 2 {
            world.resource_mut::<AppExitRequests>().request_exit();
        }
    })
    .unwrap();
    let mut r = RuntimeInstance::start(app).unwrap();
    r.request_control(RuntimeControl::Pause);
    drive(&mut r, ms(0));
    let RuntimeControlRequestResult::Accepted(ticket) =
        r.request_control(RuntimeControl::StepFixedTick)
    else {
        panic!()
    };
    let outcome = r.drive_elapsed(ms(10)).unwrap();
    let frame = outcome.frame().unwrap();
    assert_eq!(frame.status.fixed_steps, 0);
    assert_eq!(frame.exit, Some(AppExit::Requested));
    assert_eq!(r.pending_control(), None);
    assert_eq!(
        r.control_status(ticket),
        Some(RuntimeControlStatus::Failed(
            RuntimeControlFailure::Cancelled
        ))
    );
}

#[test]
fn timeline_restore_preserves_host_availability_and_faults() {
    let mut r = runtime(ExternalAuthoritativeTime, 1.0);
    let saved = r.capture_fixed_timeline().unwrap();
    r.suspend_simulation().unwrap();
    for expected in [
        SimulationAvailability::Suspended,
        SimulationAvailability::AwaitingAuthority,
    ] {
        r.restore_fixed_timeline(&saved).unwrap();
        assert_eq!(r.simulation_availability(), expected);
        assert_eq!(*r.world().resource::<SimulationAvailability>(), expected);
        if expected == SimulationAvailability::Suspended {
            r.resume_simulation(DAY).unwrap();
        }
    }
    r.fault_reporter()
        .report(RuntimeFault::engine(RuntimeFaultKind::AppFrame, "test"));
    assert_eq!(
        r.restore_fixed_timeline(&saved),
        Err(FixedCheckpointError::RuntimeUnavailable)
    );
    assert_eq!(r.state(), RuntimeState::Faulted);
    assert_eq!(r.simulation_availability(), SimulationAvailability::Closing);
    r.request_control(RuntimeControl::Stop);
    assert_eq!(
        r.drive(Duration::ZERO).unwrap().state(),
        RuntimeState::Stopping
    );
    assert_eq!(
        r.restore_fixed_timeline(&saved),
        Err(FixedCheckpointError::RuntimeUnavailable)
    );
    assert_eq!(r.state(), RuntimeState::Stopping);
    assert_eq!(r.simulation_availability(), SimulationAvailability::Closing);
}

#[test]
fn switching_to_preserve_rejects_retained_work_above_the_debt_cap() {
    let app = App::new();
    let mut parts = app.capture_fixed_clock().unwrap().parts();
    parts.max_debt_steps = NonZeroU32::MIN;
    parts.pending = parts.timestep * 2;
    let original = *FixedClockSnapshot::try_from_parts(parts).unwrap().time();
    let mut clock = original;
    assert!(
        clock
            .set_catch_up_policy(FixedCatchUpPolicy::PreserveDebt)
            .is_err()
    );
    assert_eq!(clock, original);
    assert_eq!(
        clock.with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
        original
    );
    clock.set_max_debt_steps(2).unwrap();
    assert!(
        clock
            .try_with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt)
            .is_ok()
    );
}

#[derive(nara_ecs::Resource, Default)]
struct Gate(std::sync::atomic::AtomicBool);

fn gated_runtime() -> RuntimeInstance {
    let mut app = overloaded(ms(10), FixedCatchUpPolicy::PreserveDebt);
    app.insert_resource(ResumeSimulationSettings {
        policy: BoundedCatchUp,
        max_steps: NonZeroU32::new(2).unwrap(),
        ..Default::default()
    })
    .unwrap();
    app.init_resource::<Gate>().unwrap();
    app.add_fixed_tick_gate(|world| {
        world
            .resource::<Gate>()
            .0
            .load(std::sync::atomic::Ordering::Relaxed)
    });
    RuntimeInstance::start(app).unwrap()
}

fn open_gate(r: &RuntimeInstance) {
    r.world()
        .resource::<Gate>()
        .0
        .store(true, std::sync::atomic::Ordering::Relaxed);
}

#[test]
fn timeline_restore_does_not_apply_abandoned_step_ticket() {
    let mut r = gated_runtime();
    let saved = r.capture_fixed_timeline().unwrap();
    r.request_control(RuntimeControl::Pause);
    drive(&mut r, ms(0));
    let RuntimeControlRequestResult::Accepted(ticket) =
        r.request_control(RuntimeControl::StepFixedTick)
    else {
        panic!()
    };
    assert_eq!(drive(&mut r, ms(10)).fixed_steps, 0);
    assert_eq!(
        r.control_status(ticket),
        Some(RuntimeControlStatus::Pending)
    );
    r.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(
        r.control_status(ticket),
        Some(RuntimeControlStatus::Failed(
            RuntimeControlFailure::Cancelled
        ))
    );
    assert_eq!(r.state(), RuntimeState::Running);
    assert_eq!(r.pending_control(), None);
    open_gate(&r);
    let outcome = r.drive_elapsed(ms(20)).unwrap();
    assert_eq!(outcome.frame_kind(), Some(RuntimeFrameKind::FullFrame));
    assert_eq!(outcome.frame().unwrap().status.fixed_steps, 2);
    assert_eq!(r.world().resource::<FixedTime>().tick(), 2);
}

#[test]
fn timeline_restore_cancels_pause_and_resume_but_keeps_stop() {
    let mut r = gated_runtime();
    let saved = r.capture_fixed_timeline().unwrap();
    for control in [
        RuntimeControl::Pause,
        RuntimeControl::Resume,
        RuntimeControl::Stop,
    ] {
        if control == RuntimeControl::Resume {
            r.request_control(RuntimeControl::Pause);
            drive(&mut r, ms(0));
        }
        let RuntimeControlRequestResult::Accepted(ticket) = r.request_control(control) else {
            panic!()
        };
        if control == RuntimeControl::Stop {
            let generation = *r.world().resource::<FixedRestoreGeneration>();
            assert_eq!(
                r.restore_fixed_timeline(&saved),
                Err(FixedCheckpointError::RuntimeUnavailable)
            );
            assert_eq!(*r.world().resource::<FixedRestoreGeneration>(), generation);
            assert_eq!(
                r.control_status(ticket),
                Some(RuntimeControlStatus::Pending)
            );
            assert_eq!(
                r.drive_elapsed(ms(0)).unwrap().state(),
                RuntimeState::Stopping
            );
            assert_eq!(
                r.drive_elapsed(ms(0)).unwrap().state(),
                RuntimeState::Stopped
            );
            assert_eq!(
                r.restore_fixed_timeline(&saved),
                Err(FixedCheckpointError::RuntimeUnavailable)
            );
            assert_eq!(*r.world().resource::<FixedRestoreGeneration>(), generation);
        } else {
            r.restore_fixed_timeline(&saved).unwrap();
            assert_eq!(
                r.control_status(ticket),
                Some(RuntimeControlStatus::Failed(
                    RuntimeControlFailure::Cancelled
                ))
            );
        }
    }
}

#[test]
fn initially_blocked_bounded_resume_preserves_nonzero_admission() {
    let mut r = gated_runtime();
    resume(&mut r, ms(20));
    let pending = report(&r);
    for delta in [DAY, ms(10)] {
        assert_eq!(drive(&mut r, delta).fixed_steps, 0);
        assert_eq!(r.world().resource::<VirtualTime>().elapsed(), ms(0));
        assert_eq!(report(&r), pending);
        assert_eq!(
            r.simulation_availability(),
            SimulationAvailability::ResumePending
        );
    }
    assert_eq!(r.world().resource::<RealTime>().elapsed(), ms(10));
    open_gate(&r);
    let status = drive(&mut r, ms(0));
    assert_eq!((status.fixed_steps, status.virtual_delta), (2, ms(20)));
    assert_eq!(r.world().resource::<VirtualTime>().elapsed(), ms(20));
    assert_eq!(report(&r).admitted_virtual_delta, ms(20));
    assert_eq!(report(&r).discarded_duration, ms(0));
    assert_eq!(report(&r).resume_serial, pending.resume_serial);
    assert_eq!(r.simulation_availability(), SimulationAvailability::Active);
    assert_eq!(drive(&mut r, ms(0)).fixed_steps, 0);
}
