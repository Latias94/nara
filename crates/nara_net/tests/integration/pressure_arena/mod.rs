//! The same Baryx arena exercises rollback, authoritative projection and relay ownership.
mod authority;
mod duel;
mod fixture;
mod relay;
mod smoothing;
mod transfer;
#[cfg(all(feature = "udp", not(target_family = "wasm")))]
mod udp;

use fixture::*;
use nara_net::{
    reelback_core::*,
    sync_test::{SyncFailure, SyncLog, SyncTest},
};
use nara_physics3d::PhysicsWorld3d;
use nara_scene_data::spatial;
use transfer::{catch_up, checkpoint};

fn simulation() -> Sim {
    Sim::new(build()).unwrap()
}
fn build() -> nara_net::rollback::RollbackWorldRunner {
    runner(|_| {}).0
}

#[test]
fn pressure_mode_a_arena_360_ticks_chaos() {
    let (log, _, bytes) = duel::chaos(simulation, &checkpoint());
    catch_up(&log, &bytes);
}

#[cfg(all(feature = "udp", not(target_family = "wasm")))]
#[test]
fn pressure_native_udp_360_ticks_loopback() {
    let (log, _, bytes) = udp::loopback(simulation, &checkpoint());
    catch_up(&log, &bytes);
}

#[test]
fn pressure_synctest_360_ticks_and_tick_137_negative_divergence() {
    let sync = SyncTest::new(SEED, TICKS as usize);
    let inputs: Vec<_> = (0..TICKS).map(script).collect();
    let direct = sync.run(simulation, &inputs).unwrap().direct;
    sync.compare(&direct, &duel::chaos(simulation, &[]).0)
        .unwrap();
    let mut good = simulation();
    let mut bad = simulation();
    let mut control = simulation();
    // Fault localization uses absolute fixed ticks including the settling steps.
    let origin = good.inner.tick().unwrap();
    assert!(origin.0 < 136);
    for sim in [&mut good, &mut bad, &mut control] {
        world_mut(sim)
            .resource_mut::<PhysicsWorld3d>()
            .set_networked_determinism_log(true)
            .unwrap();
    }
    let mut logs = [Vec::new(), Vec::new()];
    for relative in 0..TICKS {
        let i = origin.0 + relative;
        control
            .inner
            .step_standalone(BeforeFrame(i), &script(relative))
            .unwrap();
        for (j, sim) in [&mut good, &mut bad].into_iter().enumerate() {
            if i == 136 && j == 1 {
                world_mut(sim)
                    .resource_mut::<PhysicsWorld3d>()
                    .set_gravity(nara_core::Vec3::NEG_Y)
                    .unwrap();
            }
            sim.inner
                .step_standalone(BeforeFrame(i), &script(relative))
                .unwrap();
            logs[j].push((CompletedTick(i), sim.state_digest().unwrap()));
        }
        let [a, b, reference] = [&good, &bad, &control].map(|sim| {
            world(sim)
                .resource::<PhysicsWorld3d>()
                .networked_host()
                .unwrap()
        });
        let step = i + 1;
        assert_eq!(a.world().step_index(), step);
        assert_eq!(b.world().step_index(), step);
        // Baryx advances the world to i + 1. Reelback labels its stages with completed tick i.
        SyncTest::verify_diagnostics(i, a, reference).unwrap();
        if i < 136 {
            SyncTest::verify_diagnostics(i, a, b).unwrap();
        }
        if i == 136 {
            assert_eq!(b.stage_digests().len(), 6);
            for (stage, d) in b.stage_digests().iter().enumerate() {
                assert_eq!((d.stage_id, d.step_index), (stage as u8, i));
            }
            assert!(matches!(
                SyncTest::verify_diagnostics(i, a, b),
                Err(SyncFailure::Stage { .. })
            ));
        }
    }
    let [a, b] = logs.map(|samples| SyncLog {
        samples,
        basis: ChecksumBasis::new(SEED, origin),
    });
    assert!(matches!(
        sync.compare(&a, &b),
        Err(SyncFailure::Diverged(CompletedTick(136)))
    ));
}

#[test]
fn pressure_mode_b_authoritative_360_ticks_aoi_and_zero_wake() {
    let (r, ids) = runner(|_| {});
    authority::run(Sim::new(r).unwrap(), &ids);
}

#[test]
fn pressure_mode_c_relay_360_ticks_migration_and_convergence() {
    let (r, ids) = runner(|_| {});
    relay::run(Sim::new(r).unwrap(), ids[PLAYER], |_| {});
}

#[test]
fn pressure_presentation_smoothing_refresh_rate_parity() {
    let headless = smoothing::sample(0);
    for hz in [30, 60, 144] {
        assert_eq!(smoothing::sample(hz), headless);
    }
}
