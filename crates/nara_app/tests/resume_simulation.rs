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
