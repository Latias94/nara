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
