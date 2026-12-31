//! Exercise Krisix settlement through the public networking and physics APIs.
use nara::ai::{krisix::prelude::*, *};
use nara_app::CoreStage;
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut, World};
use nara_input::FixedActionState;
use nara_net::{
    NetError,
    participant::{AuthorityDomain, SettledHostEffect, SettlementHook},
    reelback_core::{BeforeFrame, ChecksumBasis, CompletedTick, RollbackBackend, SettledPrefixLog},
    sync_test::{SyncFailure, SyncLog, SyncTest},
};
use nara_physics3d::Velocity3d;

#[path = "ai_net_pressure/duel.rs"]
mod duel;
#[path = "ai_net_pressure/fixture.rs"]
mod fixture;
#[path = "ai_net_pressure/owners.rs"]
mod owners;
#[path = "ai_net_pressure/runtime.rs"]
mod runtime;
use fixture::*;

fn effect(tick: u64, slot: IntentSlot) -> SettledHostEffect {
    let TargetKey::Entity(target) = slot.target else {
        panic!("missing duel target")
    };
    SettledHostEffect {
        source: "ai",
        settled_nara_tick: tick,
        ordinal: slot.key.agent.0 as u32,
        payload: [slot.key.activation.0, slot.key.execution.0, target]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect(),
    }
}
struct PublishAi {
    through: std::sync::atomic::AtomicU64,
}
impl PublishAi {
    fn new(through: u64) -> Self {
        Self {
            through: through.into(),
        }
    }
}
impl SettlementHook for PublishAi {
    fn id(&self) -> &'static str {
        "arena.ai"
    }
    fn settle(
        &self,
        w: &mut World,
        tick: u64,
        _: u64,
        _: AuthorityDomain,
    ) -> Result<Vec<SettledHostEffect>, NetError> {
        let mut rt = w.resource_mut::<AiRuntime>();
        let digest = rt.checkpoint().unwrap().simulation_digest();
        let effects = rt.settle_and_publish(Tick(tick)).unwrap();
        assert_eq!(rt.checkpoint().unwrap().simulation_digest(), digest);
        self.through
            .store(tick, std::sync::atomic::Ordering::Relaxed);
        Ok(effects
            .into_iter()
            .map(|e| {
                assert_eq!(e.delivery, EffectDelivery::DeferredUntilSettlement);
                assert!(e.tick.0 <= tick);
                effect(e.tick.0, e.slot)
            })
            .collect())
    }
    fn reconcile_after_restore(&self, w: &mut World, generation: u64) -> Result<(), NetError> {
        let tick = self.through.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            self.settle(w, tick, generation, AuthorityDomain::ArenaCommitted)?
                .is_empty()
        );
        Ok(())
    }
}
fn setup() -> (nara_net::rollback::RollbackWorldRunner, Vec<Entity>) {
    let (mut r, ids) = runner(|app| {
        app.add_plugin(AiPlugin).unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (
                (|actions: Res<FixedActionState>, mut view: ResMut<AiReadView>| {
                    let target = if actions.pressed("thrust") { 2 } else { 1 };
                    for i in 1..=8 {
                        view.set_candidates(AgentId(i), ActionId(0), [TargetKey::Entity(target)]);
                    }
                })
                .before(AiSet),
                (|ai: Option<Res<AiRuntime>>, mut agents: Query<(&AiAgent, &mut Velocity3d)>| {
                    let Some(ai) = ai else { return };
                    for (agent, mut v) in &mut agents {
                        if let Some(s) = ai
                            .kernel()
                            .committed_slots()
                            .iter()
                            .find(|s| s.key.agent == agent.id)
                        {
                            v.linear.x = if s.target == TargetKey::Entity(1) {
                                1.
                            } else {
                                -1.
                            };
                        }
                    }
                })
                .after(AiSet)
                .before(nara_app::FixedSimSet::GameplayIntent),
            ),
        )
        .unwrap();
    });
    let origin = r.tick().unwrap();
    let w = r.app_mut().world_mut().unwrap();
    let agents: Vec<_> = (1..=8)
        .map(|i| AiAgent::new(AgentId(i), PhaseSlot(0)))
        .collect();
    for (&id, &a) in ids[AGENT..].iter().zip(&agents) {
        w.entity_mut(id).insert(a);
    }
    w.insert_resource(runtime::runtime(&agents, origin));
    r.register_settlement(PublishAi::new(origin)).unwrap();

    (r, ids)
}
fn scene() -> (Sim, Vec<Entity>) {
    let (r, ids) = setup();
    (Sim::new(r).unwrap(), ids)
}
fn simulation() -> Sim {
    scene().0
}
fn digest(sim: &Sim) -> [u8; 32] {
    world(sim)
        .resource::<AiRuntime>()
        .checkpoint()
        .unwrap()
        .simulation_digest()
}
// The oracle reads raw enter events, before any settlement or deduplication.
fn direct() -> (SyncLog, Vec<SettledHostEffect>) {
    let mut sim = simulation();
    let origin = sim.tick().unwrap();
    let mut expected = vec![];
    let mut samples = vec![];
    for f in 0..TICKS {
        sim.step_standalone(BeforeFrame(origin.0 + f), &script(f))
            .unwrap();
        samples.push((CompletedTick(origin.0 + f), sim.state_digest().unwrap()));
        let rt = world(&sim).resource::<AiRuntime>();
        assert!(rt.effects().is_empty());
        for &event in rt.kernel().committed_events() {
            if let IntentEvent::Enter(slot, EffectDelivery::DeferredUntilSettlement) = event {
                expected.push(effect(origin.0 + f + 1, slot));
            }
        }
    }
    expected.sort_by_key(|e| (e.settled_nara_tick, e.ordinal));
    // Ensure the barrier actually withheld non-empty AI work on the migration tick.
    assert!(
        expected
            .iter()
            .any(|e| e.settled_nara_tick == origin.0 + 181)
    );
    assert!(
        expected
            .windows(2)
            .all(|pair| (pair[0].settled_nara_tick, pair[0].ordinal)
                != (pair[1].settled_nara_tick, pair[1].ordinal))
    );
    (
        SyncLog {
            basis: ChecksumBasis::new(SEED, origin),
            samples,
        },
        expected,
    )
}
fn verify(log: Option<SyncLog>, effects: Vec<SettledHostEffect>) {
    let (reference, expected) = direct();
    if let Some(log) = log {
        SyncTest::new(SEED, TICKS as usize)
            .compare(&reference, &log)
            .unwrap();
    }
    let ai: Vec<_> = effects.into_iter().filter(|e| e.source == "ai").collect();
    assert_eq!(ai.len(), expected.len());
    for (a, b) in ai.iter().zip(expected) {
        assert_eq!(*a, b);
    }
    eprintln!("settled AI effects={} duplicates=0 missed=0", ai.len());
}
#[test]
fn mode_a_chaos() {
    duel::chaos();
}
#[test]
fn mode_b_authoritative() {
    let (sim, ids) = scene();
    let (log, effects) = owners::authoritative(sim, &ids);
    verify(Some(log), effects);
}
#[test]
fn mode_c_relay() {
    let (sim, ids) = scene();
    let (log, effects) = owners::relay(sim, ids[AGENT]);
    verify(Some(log), effects);
}
#[cfg(not(target_family = "wasm"))]
#[test]
fn native_udp_duel() {
    duel::loopback();
}
#[test]
fn ai_crowd_input_diverges_at_tick_137() {
    use nara::ai::krisix_crowd::prelude::CrowdUnitId;
    let mut peers = [simulation(), simulation()];
    let origin = peers[0].tick().unwrap();
    assert!(origin.0 < 136);
    let basis = ChecksumBasis::new(SEED, origin);
    let mut logs = [0, 1].map(|_| SyncLog {
        basis,
        samples: vec![],
    });
    let mut prefixes = [0, 1].map(|_| SettledPrefixLog::new(TICKS as usize));
    let mut remote = vec![];
    for relative in 0..TICKS {
        let i = origin.0 + relative;
        if i == 136 {
            world_mut(&mut peers[1])
                .resource_mut::<AiRuntime>()
                .crowd_mut()
                .unwrap()
                .set_velocity(CrowdUnitId(100), [-3., 1.])
                .unwrap();
        }
        for (j, p) in peers.iter_mut().enumerate() {
            p.step_standalone(BeforeFrame(i), &script(relative))
                .unwrap();
            let d = p.state_digest().unwrap();
            let t = CompletedTick(i);
            logs[j].samples.push((t, d));
            let entry = prefixes[j].record_settled(t, d, basis.token).unwrap();
            if j == 1 {
                remote.push((t, entry.cumulative_prefix));
            }
        }
        if i < 136 {
            assert_eq!(digest(&peers[0]), digest(&peers[1]));
        } else if i == 136 {
            assert_eq!(
                world(&peers[1]).resource::<nara_app::FixedTime>().tick(),
                137
            );
            assert_ne!(digest(&peers[0]), digest(&peers[1]));
        }
    }
    assert!(matches!(
        SyncTest::new(SEED, TICKS as usize).compare(&logs[0], &logs[1]),
        Err(SyncFailure::Diverged(CompletedTick(136)))
    ));
    assert_eq!(
        prefixes[0].locate_first_divergence(basis.token, &remote),
        Some(CompletedTick(136))
    );
}

#[test]
fn different_confirmation_delays_preserve_every_ai_digest() {
    use nara_net::{
        reelback_core::ConfirmedEffectQueue,
        rooms::{ArenaBackend, SettlementCoordinator},
    };
    let domain = AuthorityDomain::ArenaCommitted;
    let mut peers = [0, 7].map(|delay| {
        let mut sim = simulation();
        let mut c = SettlementCoordinator::new(domain, sim.tick().unwrap().0);
        sim.register_host(&duel::manifest(), &mut c).unwrap();
        (delay, sim, c, ConfirmedEffectQueue::default(), Vec::new())
    });
    let origin = peers[0].1.tick().unwrap().0;
    for frame in 0..TICKS {
        for (delay, sim, c, queue, out) in &mut peers {
            sim.step_standalone(sim.tick().unwrap(), &script(frame))
                .unwrap();
            let through = if frame == TICKS - 1 {
                Some(frame)
            } else {
                frame.checked_sub(*delay)
            };
            if let Some(t) = through {
                let t = origin + t;
                c.settle(
                    world_mut(sim),
                    Some(domain),
                    CompletedTick(t),
                    0,
                    queue,
                    |batch| {
                        out.extend_from_slice(batch);
                        Ok(())
                    },
                )
                .unwrap();
            }
        }
        assert_eq!(digest(&peers[0].1), digest(&peers[1].1));
        if frame == 5 {
            assert!(!peers[0].4.is_empty() && peers[1].4.is_empty());
        }
    }
    assert_eq!(peers[0].4, peers[1].4);
    verify(None, peers[0].4.clone());
}
