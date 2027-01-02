use crate::*;
use krisix::{
    brain::{IndexRange, OwnedBrainSpec, ScopeDef},
    prelude::*,
};
use std::sync::Arc;
fn brain(delivery: ActionDeliveryPolicy, targeted: bool) -> Arc<CompiledBrain<'static>> {
    channel_brain(delivery, targeted, 1)
}
fn channel_brain(
    delivery: ActionDeliveryPolicy,
    targeted: bool,
    channels: u8,
) -> Arc<CompiledBrain<'static>> {
    policy_brain(&vec![delivery; channels.into()], targeted)
}
fn policy_brain(policies: &[ActionDeliveryPolicy], targeted: bool) -> Arc<CompiledBrain<'static>> {
    let channels = policies.len() as u8;
    let delivery = policies[0];
    let action = ActionDef {
        id: ActionId(0),
        channel: ChannelId(0),
        priority: 1,
        resources: ResourceMask::NONE,
        targeted,
        aggregation: Aggregation::Product,
        weight: UtilityValue::ONE,
        hysteresis_multiplier: UtilityValue::ONE,
        hysteresis_additive: UtilityValue::ZERO,
        considerations: IndexRange::new(0, 0),
        min_commit_ticks: TickDelta(0),
        cooldown_ticks: TickDelta(0),
        max_duration_ticks: None,
        quota_bindings: QuotaBindings::NONE,
        cooldown_group: None,
        quota_lease_ticks: TickDelta(0),
        delivery,
    };
    let scope = ScopeDef {
        id: ScopeId(0),
        parent: None,
        depth: 0,
        actions: IndexRange::new(0, u32::from(channels)),
        transitions: IndexRange::new(0, 0),
        unhandled_completion: UnhandledCompletionPolicy::Stay,
        failure_target: None,
    };
    Arc::new(
        CompiledBrain::bind_owned(OwnedBrainSpec {
            num_channels: channels,
            root_scope: ScopeId(0),
            default_cadence_period: 1,
            scopes: Box::new([scope]),
            scope_actions: (0..channels).map(|i| ActionId(i.into())).collect(),
            actions: (0..channels)
                .map(|i| ActionDef {
                    id: ActionId(i.into()),
                    channel: ChannelId(i),
                    delivery: policies[i as usize],
                    ..action
                })
                .collect(),
            considerations: Box::new([]),
            lut_table: Box::new([]),
            transitions: Box::new([]),
            slot_writes: Box::new([]),
            transient_slots: Box::new([]),
            persistent_slots: Box::new([]),
            group_slots: Box::new([]),
            num_cooldown_groups: 0,
            quota_pools: Box::new([]),
        })
        .unwrap(),
    )
}
fn runtime(workers: usize, capacity: usize, delivery: ActionDeliveryPolicy) -> AiRuntime {
    let b = brain(delivery, false);
    let cfg = KernelConfig::for_brain(&b, 64, 8);
    AiRuntime::new(b, cfg, workers, capacity).unwrap()
}
pub(crate) fn simple() -> AiRuntime {
    runtime(2, 8, ActionDeliveryPolicy::Continuous)
}
pub(crate) fn agent(id: u64) -> AiAgent {
    AiAgent::new(AgentId(id), PhaseSlot(0))
}
fn step(rt: &mut AiRuntime, t: u64) -> [u8; 32] {
    rt.step(Tick(t), &AiReadView::default(), &mut AiInputs::default())
        .unwrap()
        .summary(None, None)
        .summary
        .digest
}
#[test]
fn workers_trace_and_archetype_order_are_observational() {
    let b = brain(ActionDeliveryPolicy::Continuous, true);
    let config = KernelConfig::for_brain(&b, 64, 8);
    let mut one = AiRuntime::new(b.clone(), config, 1, 4).unwrap();
    let mut many = AiRuntime::new(b, config, 6, 4).unwrap();
    one.sync_agents((0..60).map(agent)).unwrap();
    many.sync_agents((0..60).rev().map(agent)).unwrap();
    many.trace.set_capacity(9);
    let mut v = AiReadView::default();
    for i in 0..60 {
        v.set_candidates(
            AgentId(i),
            ActionId(0),
            [
                TargetKey::Entity(8),
                TargetKey::Entity(1),
                TargetKey::Entity(1),
            ],
        );
    }
    for t in 0..8 {
        let run = |r: &mut AiRuntime| {
            r.step(Tick(t), &v, &mut AiInputs::default())
                .unwrap()
                .summary(None, None)
        };
        let a = run(&mut one);
        let b = run(&mut many);
        assert_eq!(a, b);
        assert!(one.trace.stage_digests().is_empty());
        let stages = many.trace.stage_digests();
        assert_eq!(stages.len(), StageDigestBuffer::STAGES_PER_TICK);
        assert!(stages.iter().all(|s| s.step_index == t));
        assert_eq!(stages[5].stage_id, StageId::AtomicCommit);
        assert_eq!(stages[5].digest, one.kernel().canonical_digest());
        assert_eq!(stages[6].stage_id, StageId::IntentPublication);
        assert_eq!(stages[6].digest, one.kernel().intent_digest());
        assert_eq!(a.entries[0].1.decisions[0].target_entity, Some(1));
        assert_eq!(
            one.kernel().committed_slots(),
            many.kernel().committed_slots()
        );
    }
    assert_eq!(one.trace.events().len(), 0);
    assert_eq!(many.trace.events().len(), 9);
    many.trace.set_capacity(0);
    assert!(many.trace.stage_digests().is_empty());
}
#[test]
fn leases_survive_both_branch_histories_and_recycle_only_on_last_drop() {
    let mut r = runtime(1, 32, ActionDeliveryPolicy::Continuous);
    r.sync_agents([agent(1)]).unwrap();
    let mut history = Vec::new();
    for t in 0..16 {
        step(&mut r, t);
        history.push(r.checkpoint().unwrap());
    }
    r.restore(&history[0]).unwrap();
    let mut branch = Vec::new();
    for t in 1..=16 {
        step(&mut r, t);
        branch.push(r.checkpoint().unwrap());
    }
    assert_eq!(branch[0].digest, history[1].digest);
    assert_ne!(branch[0].generation, history[1].generation);
    let pin = history.pop().unwrap();
    assert!(matches!(r.capture(), Err(AiError::SnapshotPoolExhausted)));
    drop(pin);
    assert!(r.capture().is_ok());
    r.restore(&history[2]).unwrap();
    assert_eq!(step(&mut r, 3), history[3].digest);
}
#[test]
fn abandoned_callback_is_rejected_on_exact_execution_reuse() {
    let mut r = simple();
    r.sync_agents([agent(1)]).unwrap();
    let initial = r.capture().unwrap();
    step(&mut r, 0);
    let key = r.kernel().committed_slots()[0].key;
    let old = r.callback(key).unwrap();
    let foreign = simple().checkpoint().unwrap();
    assert_eq!(r.restore(&foreign), Err(AiError::InvalidSnapshot));
    assert_eq!(r.host_branch_epoch(), 0);
    assert_eq!(r.callback(key), Some(old));
    r.restore(&initial).unwrap();
    assert_eq!(r.host_branch_epoch(), 1);
    step(&mut r, 0);
    assert_eq!(r.kernel().committed_slots()[0].key, key);
    assert_ne!(r.callback(key).unwrap(), old);
    assert!(!r.effects().is_empty());
    let mut inputs = AiInputs::default();
    let current = r.callback(key).unwrap();
    inputs
        .push_feedback(&r, current, TaskStatus::Success)
        .unwrap();
    inputs.feedback.push((old, TaskStatus::Success));
    inputs.events.push(AgentEvent {
        agent: AgentId(1),
        event_code: 7,
    });
    let before = r.kernel().canonical_digest();
    assert_eq!(
        r.step(Tick(1), &AiReadView::default(), &mut inputs)
            .unwrap_err(),
        AiError::StaleCallback
    );
    assert_eq!(r.kernel().canonical_digest(), before);
    assert_eq!(
        inputs.feedback,
        [(current, TaskStatus::Success), (old, TaskStatus::Success)]
    );
    assert_eq!(inputs.events.len(), 1);
    assert!(r.effects().is_empty());
    step(&mut r, 1);
}
#[test]
fn effect_delivery_replay_and_inclusive_settlement() {
    for policy in [
        ActionDeliveryPolicy::Continuous,
        ActionDeliveryPolicy::DeduplicatedEdge,
        ActionDeliveryPolicy::DeferredUntilSettlement,
    ] {
        let mut r = runtime(1, 5, policy);
        r.sync_agents([agent(1)]).unwrap();
        let start = r.capture().unwrap();
        let first = step(&mut r, 5);
        assert_eq!(
            r.effects().len(),
            usize::from(policy != ActionDeliveryPolicy::DeferredUntilSettlement)
        );
        step(&mut r, 6);
        assert_eq!(
            r.effects().len(),
            usize::from(policy == ActionDeliveryPolicy::Continuous)
        );
        r.restore(&start).unwrap();
        assert_eq!(first, step(&mut r, 5));
        assert_eq!(
            r.effects().len(),
            usize::from(policy == ActionDeliveryPolicy::Continuous)
        );
        assert!(r.settle_and_publish(Tick(4)).unwrap().is_empty());
        assert_eq!(
            r.settle_and_publish(Tick(5)).unwrap().len(),
            usize::from(policy == ActionDeliveryPolicy::DeferredUntilSettlement)
        );
        assert_eq!(
            r.settle_and_publish(Tick(6)).unwrap_err(),
            AiError::FutureSettlement(Tick(6))
        );
    }
}
#[test]
fn duplicate_admissions_have_identical_digests_across_permutations() {
    let simulate = |seed| {
        let mut rng = nara_core::DeterministicRng::from_seed(seed);
        let mut r = simple();
        r.sync_agents((0..4).map(agent)).unwrap();
        step(&mut r, 0);
        let mut inputs = AiInputs::default();
        for slot in r.kernel().committed_slots() {
            let cb = r.callback(slot.key).unwrap();
            for i in 0..16 {
                inputs.events.push(AgentEvent {
                    agent: cb.key.agent,
                    event_code: i % 2,
                });
                inputs.feedback.push((
                    cb,
                    if i % 2 == 0 {
                        TaskStatus::Running
                    } else {
                        TaskStatus::Success
                    },
                ));
                inputs.invalidations.push(AgentInvalidation {
                    agent: cb.key.agent,
                    channel: (i % 2 == 0).then_some(ChannelId(0)),
                });
            }
        }
        assert_eq!(inputs.feedback.len(), 64);
        rng.shuffle(&mut inputs.events);
        rng.shuffle(&mut inputs.feedback);
        rng.shuffle(&mut inputs.invalidations);
        let digest = r
            .step(Tick(1), &AiReadView::default(), &mut inputs)
            .unwrap()
            .summary(None, None)
            .summary
            .digest;
        assert!(
            inputs.events.is_empty()
                && inputs.feedback.is_empty()
                && inputs.invalidations.is_empty()
        );
        [digest, step(&mut r, 2)]
    };
    let baseline = simulate(0);
    for seed in 1..=8 {
        assert_eq!(simulate(seed), baseline);
    }
}

#[test]
fn overload_preserves_accepted_prefix_and_rejected_tail() {
    let mut r = simple();
    r.sync_agents([agent(1)]).unwrap();
    let mut expected = simple();
    expected.sync_agents([agent(1)]).unwrap();
    let n = r.kernel.config().mandatory.max_events_and_invalidations;
    let event = |i: u32| AgentEvent {
        agent: AgentId(1),
        event_code: i / 3,
    };
    let mut inputs = AiInputs::default();
    inputs.events.extend((0..n + 19).map(event));
    nara_core::DeterministicRng::from_seed(122).shuffle(&mut inputs.events);
    for i in 0..n {
        expected.kernel.push_event(event(i)).unwrap();
    }
    assert_eq!(
        r.step(Tick(0), &AiReadView::default(), &mut inputs)
            .unwrap_err(),
        AiError::Core(KrisixError::MandatoryOverload)
    );
    assert_eq!(r.watermarks().events, n as usize);
    assert_eq!(inputs.events, (n..n + 19).map(event).collect::<Vec<_>>());
    assert_eq!(
        r.kernel().canonical_digest(),
        expected.kernel().canonical_digest()
    );
    assert_eq!(r.kernel.min_next_tick(), Tick(0));
}

#[test]
fn feedback_overload_splits_duplicate_keys_at_the_exact_capacity() {
    let ready = || {
        let mut r = simple();
        r.sync_agents([agent(1), agent(2)]).unwrap();
        step(&mut r, 0);
        r
    };
    let mut r = ready();
    let mut expected = ready();
    let n = r.kernel.config().mandatory.max_feedback as usize;
    let mut sorted = Vec::new();
    for slot in r.kernel.committed_slots() {
        let cb = r.callback(slot.key).unwrap();
        for status in [
            TaskStatus::Running,
            TaskStatus::Success,
            TaskStatus::Failure,
        ] {
            sorted.extend(std::iter::repeat_n((cb, status), n / 4 + 1));
        }
    }
    for &(cb, status) in &sorted[..n] {
        expected
            .kernel
            .push_feedback(ActionFeedback {
                key: cb.key,
                status,
            })
            .unwrap();
    }
    let mut inputs = AiInputs {
        feedback: sorted.clone(),
        ..Default::default()
    };
    nara_core::DeterministicRng::from_seed(27).shuffle(&mut inputs.feedback);
    assert_eq!(
        r.step(Tick(1), &AiReadView::default(), &mut inputs)
            .unwrap_err(),
        AiError::Core(KrisixError::MandatoryOverload)
    );
    assert_eq!(inputs.feedback, sorted[n..]);
    assert_eq!(
        r.kernel().canonical_digest(),
        expected.kernel().canonical_digest()
    );
}

#[test]
fn shared_event_budget_truncates_invalidations_in_canonical_order() {
    let mut r = simple();
    let mut expected = simple();
    let mut inputs = AiInputs::default();
    let n = r.kernel.config().mandatory.max_events_and_invalidations as usize;
    let event = AgentEvent {
        agent: AgentId(2),
        event_code: 7,
    };
    inputs.events.push(event);
    expected.kernel.push_event(event).unwrap();
    let invalidations: Vec<_> = (0..n + 9)
        .map(|i| AgentInvalidation {
            agent: AgentId((i / 4) as u64),
            channel: (i % 4 >= 2).then_some(ChannelId(0)),
        })
        .collect();
    for &inv in &invalidations[..n - 1] {
        expected.kernel.push_invalidation(inv).unwrap();
    }
    inputs.invalidations.extend(invalidations.iter().rev());
    assert_eq!(
        r.step(Tick(0), &AiReadView::default(), &mut inputs)
            .unwrap_err(),
        AiError::Core(KrisixError::MandatoryOverload)
    );
    assert!(inputs.events.is_empty());
    assert_eq!(inputs.invalidations, &invalidations[n - 1..]);
    assert_eq!(
        r.kernel().canonical_digest(),
        expected.kernel().canonical_digest()
    );
}
#[test]
fn plugin_admits_and_replays_actual_timeline() {
    use nara_app::App;
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    assert!(app.rollback_admission().admitted);
    app.world_mut().unwrap().insert_resource(simple());
    app.world_mut().unwrap().spawn(agent(1));
    let dt = std::time::Duration::from_millis(16);
    app.step_fixed(dt).unwrap();
    let anchor = app.capture_fixed_timeline().unwrap();
    app.step_fixed(dt).unwrap();
    let digest = app
        .world()
        .resource::<AiRuntime>()
        .checkpoint()
        .unwrap()
        .digest;
    app.restore_fixed_timeline(&anchor).unwrap();
    assert_eq!(app.world().resource::<AiRuntime>().host_branch_epoch(), 1);
    assert_eq!(
        app.world()
            .resource::<AiObserveSnapshotSource>()
            .summary(None, None)
            .summary
            .total_agents,
        0
    );
    #[cfg(feature = "debug-draw")]
    assert_eq!(
        app.world()
            .resource::<nara_render_frame::AiOverlaySnapshot>()
            .tick,
        0
    );
    app.step_fixed(dt).unwrap();
    assert_eq!(
        app.world()
            .resource::<AiRuntime>()
            .checkpoint()
            .unwrap()
            .digest,
        digest
    );
}
#[test]
fn missing_publication_fails_digest() {
    use nara_app::{FixedBytes, FixedDigestError, FixedResourceCheckpoint};
    let mut w = nara_ecs::World::new();
    let mut rt = simple();
    rt.sync_agents([agent(1)]).unwrap();
    w.insert_resource(rt);
    let mut bytes = FixedBytes::new(&|_| None);
    w.resource::<AiRuntime>().encode(&w, &mut bytes);
    assert!(matches!(
        bytes.try_finish(),
        Err(FixedDigestError::Encoding(_))
    ));
}
#[cfg(feature = "cooked")]
fn bundle(brain: &CompiledBrain<'_>, extra: Option<(SectionKind, Vec<u8>)>) -> Vec<u8> {
    let mut bytes = vec![0; 4096];
    let mut w =
        SectionWriter::new(&mut bytes, KRISIXBN_MAGIC, 1 + u32::from(extra.is_some())).unwrap();
    w.push(
        SectionKind::CORE,
        1,
        SectionFlags::REQUIRED,
        &krisix::wire_codec::encode_brain_payload_owned(brain).unwrap(),
    )
    .unwrap();
    if let Some((k, data)) = extra {
        w.push(k, 1, SectionFlags::REQUIRED, &data).unwrap();
    }
    w.finish().unwrap().to_vec()
}
#[cfg(feature = "cooked")]
#[test]
fn bundle_loader_rejects_corruption_truncation_and_size() {
    use nara_asset::AssetLoader;
    let mut loader = AiBundleLoader::default();
    assert_eq!(loader.cooked_kind(), Some(AI_BUNDLE_KIND));
    let b = brain(ActionDeliveryPolicy::Continuous, false);
    let mut bytes = bundle(&b, None);
    assert_eq!(loader.decode(&bytes).unwrap().brain.hash(), b.hash());
    for i in 0..bytes.len() {
        assert!(loader.decode(&bytes[..i]).is_err());
    }
    loader.limits.max_bytes = 1;
    assert!(matches!(
        loader.decode(&bytes),
        Err(AiError::Wire(WireError::LimitExceeded))
    ));
    loader.limits = WireLimits::default();
    bytes[0] = 0;
    assert!(loader.decode(&bytes).is_err());
    bytes[0] = b'K';
    *bytes.last_mut().unwrap() ^= 1;
    assert!(loader.decode(&bytes).is_err());
}
#[test]
fn portable_core_retains_unsettled_effect_and_rejects_corruption() {
    let mut r = runtime(1, 5, ActionDeliveryPolicy::DeferredUntilSettlement);
    r.sync_agents([agent(3)]).unwrap();
    let digest = step(&mut r, 0);
    let intent = r.kernel().intent_digest();
    let mut s = AiSnapshot::capture(&r).unwrap();
    assert_eq!(r.settle_and_publish(Tick(0)).unwrap().len(), 1);
    s.restore(&mut r).unwrap();
    assert_eq!(r.checkpoint().unwrap().digest, digest);
    assert!(r.settle_and_publish(Tick(0)).unwrap().is_empty());
    // An independent host has not settled the saved edge.
    let mut r = runtime(1, 5, ActionDeliveryPolicy::DeferredUntilSettlement);
    s.restore(&mut r).unwrap();
    assert_eq!(r.checkpoint().unwrap().digest, digest);
    assert_eq!(r.kernel().intent_digest(), intent);
    s.payload_words[8] ^= 1;
    assert!(s.restore(&mut r).is_err());
    assert_eq!(r.host_branch_epoch(), 1);
    assert_eq!(r.settle_and_publish(Tick(0)).unwrap().len(), 1);
}

#[cfg(feature = "htn")]
mod htn {
    use super::*;
    use krisix_htn::prelude::*;
    fn domain(action: u16, target: TargetKey) -> Arc<CompiledDomain<'static>> {
        domain_with_default(action, target, false)
    }
    fn domain_with_default(
        action: u16,
        target: TargetKey,
        default: bool,
    ) -> Arc<CompiledDomain<'static>> {
        let task = TaskDef::Primitive {
            action: ActionId(action),
            default_target: target,
            target_fact: None,
            precond_start: 0,
            precond_len: 0,
            exec_cond_start: 0,
            exec_cond_len: 0,
            effect_start: 0,
            effect_len: 0,
        };
        Arc::new(
            CompiledDomain::bind_owned(DomainSpec {
                facts: &[FactDef {
                    kind: FactKind::Bool,
                    default: FactValue::Bool(default),
                }],
                tasks: &[task],
                methods: &[],
                subtasks: &[],
                conditions: &[],
                effects: &[],
            })
            .unwrap(),
        )
    }
    #[cfg(feature = "cooked")]
    #[test]
    fn swapped_valid_domain_is_rejected_by_loader() {
        let b = brain(ActionDeliveryPolicy::Continuous, false);
        for (action, target, err) in [
            (1, TargetKey::None, AiError::UnknownAction(ActionId(1))),
            (0, TargetKey::Entity(5), AiError::InvalidTarget(ActionId(0))),
        ] {
            let d = domain(action, target);
            let bytes = bundle(
                &b,
                Some((
                    SectionKind::HTN_DOMAIN,
                    krisix_htn::wire_section::encode_domain_payload_owned(&d).unwrap(),
                )),
            );
            assert_eq!(AiBundleLoader::default().decode(&bytes).unwrap_err(), err);
        }
        assert_eq!(
            planning::validate(
                &brain(ActionDeliveryPolicy::Continuous, true),
                &domain(0, TargetKey::None)
            ),
            Err(AiError::InvalidTarget(ActionId(0)))
        );
    }
    #[test]
    fn rejected_target_does_not_cancel_another_agents_step() {
        let b = brain(ActionDeliveryPolicy::Continuous, true);
        let cfg = KernelConfig::for_brain(&b, 4, 4);
        let mut r = AiRuntime::new(b, cfg, 2, 5).unwrap();
        r.sync_agents([agent(2), agent(1)]).unwrap();
        r.configure_htn(
            domain(0, TargetKey::Entity(8)),
            PlannerLimits {
                max_depth: 4,
                max_frames: 8,
                max_facts: 1,
                max_expansions: 16,
                max_plan_steps: 4,
                max_undo_entries: 4,
            },
        )
        .unwrap();
        for id in [AgentId(1), AgentId(2)] {
            r.planner_mut(id)
                .unwrap()
                .begin_plan(TaskId(0), Tick(0), TickDelta(12), ReplanMode::Replace)
                .unwrap();
        }
        let mut v = AiReadView::default();
        v.set_candidates(AgentId(1), ActionId(0), [TargetKey::Entity(1)]);
        let mut scores = Vec::new();
        for tick in 0..3 {
            let page = r
                .step(Tick(tick), &v, &mut AiInputs::default())
                .unwrap()
                .decision(Some(2), None);
            scores.extend(page.entries.into_iter().filter_map(|(_, d)| d.score));
        }
        assert_eq!(scores, [1.0]);
        let first = r.planner(AgentId(1)).unwrap();
        assert_eq!(first.last_outcome(), Some(PlanOutcome::Rejected));
        assert!(!first.is_active_step_in_flight());
        assert!(r.planner(AgentId(2)).unwrap().is_active_step_in_flight());
    }
    #[test]
    fn slot_quota_validates_defaults_and_all_dynamic_writes() {
        use krisix::brain::{BrainSpec, QuotaPoolDef};
        let base = brain(ActionDeliveryPolicy::Continuous, true);
        let actions = [ActionDef {
            quota_bindings: QuotaBindings::from_single(Some(PoolId(0))),
            quota_lease_ticks: TickDelta(8),
            ..base.actions()[0]
        }];
        let pools = [QuotaPoolDef {
            id: PoolId(0),
            capacity: 1,
            keying: QuotaKeying::ByTargetSlot,
        }];
        let b = CompiledBrain::bind(BrainSpec {
            actions: &actions,
            quota_pools: &pools,
            ..base.as_spec()
        })
        .unwrap();
        let check = |default, write, unused, copied| {
            let task = TaskDef::Primitive {
                action: ActionId(0),
                default_target: unused,
                target_fact: Some(FactKey(0)),
                precond_start: 0,
                precond_len: 0,
                exec_cond_start: 0,
                exec_cond_len: 0,
                effect_start: 0,
                effect_len: 4,
            };
            let fact = |target| FactDef {
                kind: FactKind::Target,
                default: FactValue::Target(target),
            };
            let effect = |dst, op| FactEffect {
                key: FactKey(dst),
                op,
                effect_type: EffectType::PlanAndExecute,
            };
            let d = CompiledDomain::bind_owned(DomainSpec {
                facts: &[fact(default), fact(TargetKey::None), fact(copied)],
                tasks: &[task],
                methods: &[],
                subtasks: &[],
                conditions: &[],
                effects: &[
                    effect(0, FactEffectOp::Set(FactValue::Target(write))),
                    effect(1, FactEffectOp::CopyFact(FactKey(2))),
                    effect(0, FactEffectOp::CopyFact(FactKey(1))),
                    effect(2, FactEffectOp::CopyFact(FactKey(0))),
                ],
            })
            .unwrap();
            planning::validate(&b, &d)
        };
        let slot = TargetKey::Slot(SlotId(2));
        let bad = TargetKey::Entity(5);
        assert!(check(slot, slot, bad, slot).is_ok());
        assert!(check(TargetKey::None, slot, TargetKey::None, slot).is_ok());
        assert_eq!(
            check(bad, slot, TargetKey::None, slot),
            Err(AiError::InvalidTarget(ActionId(0)))
        );
        assert_eq!(
            check(slot, bad, TargetKey::None, slot),
            Err(AiError::InvalidTarget(ActionId(0)))
        );
        assert_eq!(
            check(slot, slot, TargetKey::None, bad),
            Err(AiError::InvalidTarget(ActionId(0)))
        );
    }
    #[test]
    fn vantage_quota_validates_defaults_and_all_dynamic_writes() {
        use krisix::brain::{BrainSpec, QuotaPoolDef};
        for keying in [
            QuotaKeying::ByVantageCell,
            QuotaKeying::ByGroupAndVantageCell,
        ] {
            let base = brain(ActionDeliveryPolicy::Continuous, true);
            let actions = [ActionDef {
                quota_bindings: QuotaBindings::from_single(Some(PoolId(0))),
                quota_lease_ticks: TickDelta(8),
                ..base.actions()[0]
            }];
            let pools = [QuotaPoolDef {
                id: PoolId(0),
                capacity: 1,
                keying,
            }];
            let b = CompiledBrain::bind(BrainSpec {
                actions: &actions,
                quota_pools: &pools,
                ..base.as_spec()
            })
            .unwrap();
            let check = |default, write, unused, copied| {
                let task = TaskDef::Primitive {
                    action: ActionId(0),
                    default_target: unused,
                    target_fact: Some(FactKey(0)),
                    precond_start: 0,
                    precond_len: 0,
                    exec_cond_start: 0,
                    exec_cond_len: 0,
                    effect_start: 0,
                    effect_len: 4,
                };
                let fact = |target| FactDef {
                    kind: FactKind::Target,
                    default: FactValue::Target(target),
                };
                let effect = |dst, op| FactEffect {
                    key: FactKey(dst),
                    op,
                    effect_type: EffectType::PlanAndExecute,
                };
                let d = CompiledDomain::bind_owned(DomainSpec {
                    facts: &[fact(default), fact(TargetKey::None), fact(copied)],
                    tasks: &[task],
                    methods: &[],
                    subtasks: &[],
                    conditions: &[],
                    effects: &[
                        effect(0, FactEffectOp::Set(FactValue::Target(write))),
                        effect(1, FactEffectOp::CopyFact(FactKey(2))),
                        effect(0, FactEffectOp::CopyFact(FactKey(1))),
                        effect(2, FactEffectOp::CopyFact(FactKey(0))),
                    ],
                })
                .unwrap();
                planning::validate(&b, &d)
            };
            let cell_key = CellKey {
                chunk_x: 1,
                chunk_y: -2,
                floor: 0,
                local_x: 3,
                local_y: 4,
            };
            let cell = TargetKey::Cell(cell_key);
            let positioned = TargetKey::positioned(cell_key, 9);
            let bad_slot = TargetKey::Slot(SlotId(2));
            let bad_entity = TargetKey::Entity(5);
            assert!(check(cell, positioned, bad_entity, cell).is_ok());
            assert!(check(TargetKey::None, cell, TargetKey::None, positioned).is_ok());
            assert_eq!(
                check(bad_slot, cell, TargetKey::None, cell),
                Err(AiError::InvalidTarget(ActionId(0)))
            );
            assert_eq!(
                check(cell, bad_entity, TargetKey::None, cell),
                Err(AiError::InvalidTarget(ActionId(0)))
            );
            assert_eq!(
                check(cell, cell, TargetKey::None, bad_slot),
                Err(AiError::InvalidTarget(ActionId(0)))
            );
            let static_task = |default_target| {
                let d = CompiledDomain::bind_owned(DomainSpec {
                    facts: &[FactDef {
                        kind: FactKind::Bool,
                        default: FactValue::Bool(false),
                    }],
                    tasks: &[TaskDef::Primitive {
                        action: ActionId(0),
                        default_target,
                        target_fact: None,
                        precond_start: 0,
                        precond_len: 0,
                        exec_cond_start: 0,
                        exec_cond_len: 0,
                        effect_start: 0,
                        effect_len: 0,
                    }],
                    methods: &[],
                    subtasks: &[],
                    conditions: &[],
                    effects: &[],
                })
                .unwrap();
                planning::validate(&b, &d)
            };
            assert!(static_task(cell).is_ok());
            assert!(static_task(positioned).is_ok());
            assert_eq!(
                static_task(bad_slot),
                Err(AiError::InvalidTarget(ActionId(0)))
            );
        }
    }
    #[test]
    fn empty_planner_config_is_part_of_checkpoint_identity() {
        let make = |max_depth, default| {
            let mut rt = simple();
            rt.configure_htn(
                domain_with_default(0, TargetKey::None, default),
                PlannerLimits {
                    max_depth,
                    max_frames: 8,
                    max_facts: 1,
                    max_expansions: 16,
                    max_plan_steps: 4,
                    max_undo_entries: 4,
                },
            )
            .unwrap();
            rt.capture().unwrap();
            rt
        };
        let src = make(4, false);
        let portable = AiSnapshot::capture(&src).unwrap();
        for mut dst in [simple(), make(5, false), make(4, true)] {
            let before = dst.checkpoint().unwrap();
            assert_ne!(
                before.simulation_digest(),
                src.checkpoint().unwrap().simulation_digest()
            );
            assert_eq!(portable.restore(&mut dst), Err(AiError::InvalidSnapshot));
            assert!(Arc::ptr_eq(&before, &dst.checkpoint().unwrap()));
        }
        portable.restore(&mut make(4, false)).unwrap();
    }
    fn start(r: &mut AiRuntime) {
        let id = AgentId(1);
        r.sync_agents([agent(1)]).unwrap();
        r.configure_htn(
            domain(0, TargetKey::None),
            PlannerLimits {
                max_depth: 4,
                max_frames: 8,
                max_facts: 1,
                max_expansions: 16,
                max_plan_steps: 4,
                max_undo_entries: 4,
            },
        )
        .unwrap();
        r.planner_mut(id)
            .unwrap()
            .begin_plan(TaskId(0), Tick(0), TickDelta(12), ReplanMode::Replace)
            .unwrap();
        step(r, 0);
        assert!(r.planner(id).unwrap().current_step().is_none());
        step(r, 1);
        assert!(r.planner(id).unwrap().current_step().is_some());
        step(r, 2);
        assert!(r.planner(id).unwrap().is_active_step_in_flight());
    }
    #[test]
    fn joint_exit_cancels_without_a_lag_and_rollback_recreates_planner() {
        let mut r = simple();
        let id = AgentId(1);
        start(&mut r);
        let lease = r.checkpoint().unwrap();
        let mut inputs = AiInputs::default();
        inputs.invalidations.push(AgentInvalidation {
            agent: id,
            channel: None,
        });
        r.step(Tick(3), &AiReadView::default(), &mut inputs)
            .unwrap();
        assert!(!r.planner(id).unwrap().is_active_step_in_flight());
        r.despawn_agent(id).unwrap();
        r.restore(&lease).unwrap();
        assert!(r.planner(id).unwrap().is_active_step_in_flight());
        assert_eq!(r.capture().unwrap().digest, lease.digest);
    }
    #[cfg(feature = "cooked")]
    #[test]
    fn portable_live_planner() {
        let mut r = simple();
        start(&mut r);
        let s = AiSnapshot::capture(&r).unwrap();
        let digest = r.checkpoint().unwrap().digest;
        r.despawn_agent(AgentId(1)).unwrap();
        s.restore(&mut r).unwrap();
        assert_eq!(r.checkpoint().unwrap().digest, digest);
    }
}
#[cfg(feature = "spatial")]
pub(crate) fn spatial(side: u16) -> SpatialAiWorld {
    use krisix_spatial::prelude::*;
    let _fp = DeterministicFpGuard::enter();
    let tiles = usize::from(side).pow(2);
    let grid = ChunkedGridField::new_owned(GridConfig {
        layer_params: [None; MAX_LAYERS],
        chunk_size: 16,
        chunks_x: side,
        chunks_y: side,
        floors: 1,
        layers: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        update_policy: UpdatePolicy::EveryTick,
        diffusion: 1.,
        decay: 0.,
        layout_skew: FieldLayoutSkew(0),
        max_portals: 2,
        tile_pool_pages: tiles * 16,
    })
    .unwrap();
    let mut flow = FlowField::new_owned(FlowConfig {
        chunk_size: 16,
        chunks_x: side,
        chunks_y: side,
        floors: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        max_goals: 2,
        max_portals: 2,
        layout_skew: FieldLayoutSkew(0),
        tile_pool_pages: tiles * 16,
    })
    .unwrap();
    flow.set_goal(flow.local_to_cell(0, 0, 8).unwrap()).unwrap();
    let graph = TacticalGraphField::new_owned(
        GraphConfig {
            layer_params: [None; MAX_LAYERS],
            layers: 1,
            update_policy: UpdatePolicy::EveryTick,
            diffusion: 1.,
            decay: 0.5,
        },
        &[TargetKey::Entity(1), TargetKey::Entity(2)],
        &[0, 1, 1],
        &[1],
        &[NormalizedScore::ONE],
    )
    .unwrap();
    SpatialAiWorld::new(grid, flow, graph, EqsPool::new_owned(4, 4).unwrap())
}
#[cfg(feature = "spatial")]
#[test]
fn expired_eqs_queries_enqueue_exact_agent_then_tag_order() {
    use krisix_spatial::prelude::*;
    let _fp = DeterministicFpGuard::enter();
    const COUNT: usize = 2048;
    let s = spatial(1);
    let mut s = SpatialAiWorld::new(
        s.grid,
        s.flow,
        s.graph,
        EqsPool::new_owned(COUNT, 1).unwrap(),
    );
    let mut rng = nara_core::DeterministicRng::from_seed(122);
    let mut wakes = Vec::with_capacity(COUNT);
    for _ in 0..COUNT {
        let agent = AgentId(u64::from(rng.next_u32_bounded(32)));
        let id = s
            .eqs
            .submit(
                EqsRequest {
                    agent,
                    ..EqsRequest::default()
                },
                s.graph.source_stamp(),
                Tick(0),
            )
            .unwrap();
        wakes.push((agent, id.0 as u32));
    }
    let b = brain(ActionDeliveryPolicy::Continuous, false);
    let mut cfg = KernelConfig::for_brain(&b, 64, 8);
    cfg.mandatory.max_extension_mandatory = COUNT as u32;
    let mut actual = Kernel::new_shared(b.clone(), cfg).unwrap();
    let mut expected = Kernel::new_shared(b, cfg).unwrap();
    wakes.sort();
    for (agent, tag) in wakes {
        expected
            .push_extension_mandatory(ExtensionMandatoryItem { agent, tag })
            .unwrap();
    }
    s.advance(Tick(1), &AiReadView::default(), &mut actual)
        .unwrap();
    // The kernel digest includes each pending wake in insertion order.
    assert_eq!(actual.canonical_digest(), expected.canonical_digest());
}

#[cfg(feature = "spatial")]
#[test]
fn mid_search_wall_masks_stale_front_and_agent_despawn_releases_eqs() {
    use krisix_spatial::prelude::*;
    let mut s = spatial(1);
    let start = s.flow.local_to_cell(0, 0, 0).unwrap();
    let wall = s.flow.local_to_cell(0, 0, 1).unwrap();
    s.stage(Tick(0)).unwrap();
    s.publish_front(Tick(1)).unwrap();
    assert!(matches!(
        s.sample_flow(start).unwrap().next,
        FlowNext::Step(FlowDir::E)
    ));
    s.grid.set_wall(wall, true).unwrap();
    assert!(s.sample_flow(start).is_none());
    s.set_cost(wall, 0).unwrap();
    s.flow_budget = 1;
    s.stage(Tick(1)).unwrap();
    assert!(s.sample_flow(start).is_none());
    s.eqs
        .submit(
            EqsRequest {
                agent: AgentId(7),
                timeout: TickDelta(3),
                ..EqsRequest::default()
            },
            s.graph.source_stamp(),
            Tick(1),
        )
        .unwrap();
    let mut r = simple();
    r.attach_spatial(s).unwrap();
    r.sync_agents([agent(7)]).unwrap();
    let saved = r.capture().unwrap();
    r.despawn_agent(AgentId(7)).unwrap();
    assert_eq!(r.spatial().unwrap().eqs.active_count(), 0);
    r.restore(&saved).unwrap();
    assert_eq!(r.spatial().unwrap().eqs.active_count(), 1);
    assert_eq!(r.capture().unwrap().digest, saved.digest);
}
#[cfg(all(feature = "cooked", feature = "spatial"))]
#[test]
fn grid_bundle_uses_local_page_budget() {
    let g = spatial(1);
    let data = krisix_spatial::wire_section::encode_grid_config_owned(&g.grid.config()).unwrap();
    let bytes = bundle(
        &brain(ActionDeliveryPolicy::Continuous, false),
        Some((SectionKind::SPATIAL_GRID, data)),
    );
    assert_eq!(
        AiBundleLoader::default()
            .decode(&bytes)
            .unwrap()
            .grid
            .unwrap()
            .tile_pool_pages,
        4
    );
}
#[cfg(feature = "crowd")]
pub(crate) fn crowd(count: usize, workers: usize) -> CrowdAiWorld {
    use krisix_crowd::prelude::*;
    let cfg = CompiledCrowdConfig::bind_owned(OwnedCrowdConfigSpec {
        archetypes: vec![CrowdArchetypeDef {
            id: CrowdArchetypeId(0),
            actions: IndexRange::new(0, 1),
        }],
        archetype_actions: vec![CrowdActionId(0)],
        actions: vec![CrowdActionDef {
            id: CrowdActionId(0),
            priority: 1,
            aggregation: Aggregation::Product,
            weight: UtilityValue::ONE,
            hysteresis_multiplier: UtilityValue::ONE,
            hysteresis_additive: UtilityValue::ZERO,
            considerations: IndexRange::new(0, 0),
            min_commit_ticks: TickDelta(0),
            cooldown_ticks: TickDelta(0),
        }],
        ..Default::default()
    })
    .unwrap();
    let mut c = CrowdAiWorld::new(
        Arc::new(cfg),
        CrowdWorldConfig::new(count, 8, 8),
        workers,
        0.25,
    )
    .unwrap();
    c.spawn_units(
        (0..count)
            .rev()
            .map(|i| {
                (
                    CrowdUnitId(100 + i as u64),
                    CrowdGroup::Regiment(AgentId(1)),
                    CrowdArchetypeId(0),
                    CrowdMotion {
                        position: [i as f32, 0.],
                        velocity: [1., -1.],
                    },
                )
            })
            .collect(),
    )
    .unwrap();
    c
}
#[cfg(feature = "crowd")]
#[test]
fn crowd_workers_casualties_orders_and_kinematics() {
    use krisix_crowd::prelude::*;
    let mut a = simple();
    let mut b = simple();
    for (r, n) in [(&mut a, 1), (&mut b, 4)] {
        r.sync_agents([agent(1)]).unwrap();
        r.attach_crowd(crowd(1100, n)).unwrap();
    }
    for t in 0..3 {
        assert_eq!(step(&mut a, t), step(&mut b, t));
    }
    let anchor = a.checkpoint().unwrap();
    let mut c = a.crowd_mut().unwrap();
    assert!(c.world().group_order(AgentId(1)).is_some());
    assert_eq!(
        c.kinematics().get(CrowdUnitId(100)).unwrap().position,
        [0.75, -0.75]
    );
    let free = c.world().free_pages();
    c.despawn_units(&mut [CrowdUnitId(990), CrowdUnitId(100)])
        .unwrap();
    assert_eq!(c.world().free_pages(), free);
    a.restore(&anchor).unwrap();
    assert_eq!(a.capture().unwrap().digest, anchor.digest);
}
#[cfg(all(feature = "cooked", feature = "spatial", feature = "crowd"))]
#[test]
fn postcard_256_square_active_flow_and_ten_thousand_units() {
    use nara_reflect::{Schema, SchemaValue};
    let mut r = simple();
    r.attach_spatial(spatial(16)).unwrap();
    use krisix_crowd::prelude::{CrowdGroup, CrowdGroupCadence};
    let mut units = crowd(10_000, 4);
    units
        .world
        .set_group_cadence(
            CrowdGroup::Regiment(AgentId(1)),
            CrowdGroupCadence {
                period: 2,
                phase: 0,
            },
        )
        .unwrap();
    r.attach_crowd(units).unwrap();
    r.sync_agents([agent(1)]).unwrap();
    let expected = step(&mut r, 0);
    let s = AiSnapshot::capture(&r).unwrap();
    assert_eq!(
        r.spatial().unwrap().flow.status(),
        krisix_spatial::prelude::FlowStatus::Searching
    );
    assert_eq!(r.crowd().unwrap().world().live_count(), 10_000);
    assert!(s.payload_byte_len > 1_000_000);
    println!(
        "Measured {} bytes, {} words",
        s.payload_byte_len,
        s.payload_words.len()
    );
    assert!(s.payload_words.len() < 2_097_152);
    assert_eq!(&s.bytes().unwrap()[..8], &KRISIXCP_MAGIC);
    let value = s.encode().unwrap();
    let projected = AiSnapshot::decode((&value).into(), "save").unwrap();
    let nsav = nara_reflect::PostcardLimits::new(2_097_152);
    let encoded = projected.encode_postcard_with_limits(nsav).unwrap();
    let decoded = AiSnapshot::decode_postcard_with_limits(&encoded, nsav).unwrap();
    assert_eq!(decoded, s);
    let replay = step(&mut r, 1);
    decoded.restore(&mut r).unwrap();
    assert_eq!(r.checkpoint().unwrap().digest, expected);
    assert_eq!(step(&mut r, 1), replay);
}
#[cfg(feature = "debug-draw")]
#[test]
fn overlay_honors_independent_remaining_budgets() {
    use nara_render_frame::{DeveloperDebugGeometry, ai_overlay::*};
    let mut g = DeveloperDebugGeometry::default();
    g.two_d.set_max_lines(1);
    g.three_d.set_max_lines(2);
    let mut o = AiOverlaySnapshot::default();
    o.flow_arrows.push(AiFlowArrow {
        start: [0.; 3],
        end: [1.; 3],
    });
    overlay::draw(&o, &mut g);
    assert_eq!(g.two_d.lines().len(), 1);
    assert_eq!(g.three_d.lines().len(), 2);
}
#[cfg(feature = "crowd")]
#[test]
fn late_participant_failure_keeps_core_and_host_branch_intact() {
    let mut r = simple();
    r.sync_agents([agent(1)]).unwrap();
    let before_crowd = r.capture().unwrap();
    r.attach_crowd(crowd(10, 2)).unwrap();
    r.trace.set_capacity(30);
    let digest = step(&mut r, 0);
    let key = r.kernel().committed_slots()[0].key;
    let cb = r.callback(key).unwrap();
    let traces = r.trace.events().len();
    assert_eq!(r.restore(&before_crowd), Err(AiError::InvalidSnapshot));
    assert_eq!(r.callback(key), Some(cb));
    assert_eq!(r.host_branch_epoch(), 0);
    assert_eq!(r.trace.events().len(), traces);
    assert_eq!(r.capture().unwrap().digest, digest);
}
#[test]
fn restored_active_execution_requires_fresh_registration() {
    let mut r = simple();
    r.sync_agents([agent(4)]).unwrap();
    step(&mut r, 0);
    let key = r.kernel().committed_slots()[0].key;
    let old = r.callback(key).unwrap();
    let lease = r.checkpoint().unwrap();
    step(&mut r, 1);
    r.restore(&lease).unwrap();
    assert_eq!(r.callback(key), None);
    let fresh = r.register_callback(key).unwrap();
    assert_ne!(fresh, old);
    let mut input = AiInputs::default();
    input.feedback.push((fresh, TaskStatus::Success));
    r.step(Tick(1), &AiReadView::default(), &mut input).unwrap();
}
#[cfg(feature = "debug-draw")]
#[test]
fn group_registers_presentation_only_and_extracts_committed_targets() {
    use nara_app::{App, Plugin, RollbackCompatibility};
    let mut app = App::new();
    app.add_plugin(nara_render_frame::DebugDrawPlugin).unwrap();
    app.add_plugins(AiPlugins).unwrap();
    assert!(app.has_plugin(AI_OVERLAY_PLUGIN_ID));
    assert!(app.rollback_admission().admitted);
    assert_eq!(
        <AiOverlayPlugin as Plugin>::declaration().rollback_compatibility,
        RollbackCompatibility::PresentationOnly
    );
    let b = brain(ActionDeliveryPolicy::Continuous, true);
    let config = KernelConfig::for_brain(&b, 1, 0);
    let world = app.world_mut().unwrap();
    world.insert_resource(AiRuntime::new(b, config, 1, 4).unwrap());
    world.spawn(agent(1));
    let mut view = world.resource_mut::<AiReadView>();
    view.set_candidates(AgentId(1), ActionId(0), [TargetKey::Entity(2)]);
    view.positions.insert(TargetKey::Entity(1), [0.; 3]);
    view.positions.insert(TargetKey::Entity(2), [2., 1., 0.]);
    app.step_fixed(std::time::Duration::from_millis(16))
        .unwrap();
    let world = app.world_mut().unwrap();
    let rt = world.resource::<AiRuntime>();
    assert_eq!(rt.fault(), None);
    assert_eq!(rt.kernel().committed_slots().len(), 1);
    assert_eq!(rt.overlay.target_lines.as_slice().len(), 1);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let o = world.resource::<nara_render_frame::AiOverlaySnapshot>();
    assert_eq!(o.target_lines.as_slice().len(), 1);
    assert_eq!(o.target_lines.as_slice()[0].end, [2., 1., 0.]);
    assert_eq!(
        world
            .resource::<nara_render_frame::DeveloperDebugGeometry>()
            .two_d
            .lines()
            .len(),
        1
    );
}
#[cfg(all(feature = "spatial", feature = "debug-draw"))]
#[test]
fn committed_overlay_follows_spatial_visibility_and_preserves_digest() {
    use krisix_spatial::prelude::*;
    let _fp = DeterministicFpGuard::enter();
    let mut s = spatial(1);
    s.edge_budget = 0;
    let owner = AgentId(1);
    let cell = s.flow.local_to_cell(0, 0, 0).unwrap();
    let q = s
        .eqs
        .submit(
            EqsRequest {
                agent: owner,
                timeout: TickDelta(10),
                ..EqsRequest::default()
            },
            s.graph.source_stamp(),
            Tick(0),
        )
        .unwrap();
    let b = brain(ActionDeliveryPolicy::Continuous, true);
    let config = KernelConfig::for_brain(&b, 4, 0);
    let mut r = AiRuntime::new(b, config, 2, 5).unwrap();
    r.attach_spatial(s).unwrap();
    r.sync_agents([agent(1)]).unwrap();
    let mut v = AiReadView::default();
    v.cells.insert(owner, cell);
    v.queries.insert(owner, q);
    let target = TargetKey::Entity(2);
    v.set_candidates(owner, ActionId(0), [target]);
    v.eqs_scores.insert((owner, target), UtilityValue::ONE);
    v.positions.insert(TargetKey::Entity(1), [0., 0., 0.]);
    v.positions.insert(target, [1.7, 1.1, 0.]);
    r.step(Tick(0), &v, &mut AiInputs::default()).unwrap();
    assert!(r.overlay.eqs_candidates.as_slice().is_empty());
    let page = r
        .step(Tick(1), &v, &mut AiInputs::default())
        .unwrap()
        .spatial(None, None);
    assert_eq!(page.entries[0].1.eqs_candidates, 1);
    let o = &r.overlay;
    assert_eq!(o.digest, page.summary.digest);
    assert_eq!(o.flow_arrows.as_slice().len(), 1);
    assert_eq!(o.influence_cells.as_slice().len(), 1);
    assert_eq!(o.eqs_candidates.as_slice().len(), 1);
    assert_eq!(o.target_lines.as_slice().len(), 1);
    let mut g = nara_render_frame::DeveloperDebugGeometry::default();
    overlay::draw(o, &mut g);
    assert_eq!(g.two_d.lines().len(), 10);
    assert_eq!(g.three_d.lines().len(), 10);
    assert_eq!(r.capture().unwrap().digest, page.summary.digest);
}
#[cfg(feature = "spatial")]
#[test]
fn cow_slots_return_only_after_final_pin_and_reuse_over_many_ticks() {
    let mut r = runtime(1, 3, ActionDeliveryPolicy::Continuous);
    r.attach_spatial(spatial(1)).unwrap();
    let anchor = r.capture().unwrap();
    let pin = anchor.clone();
    drop(anchor);
    for t in 0..40 {
        let cell = r.spatial().unwrap().flow.local_to_cell(0, 0, 1).unwrap();
        r.edit_spatial(Tick(t))
            .unwrap()
            .set_cost(cell, (t % 2) as u8)
            .unwrap();
        step(&mut r, t);
    }
    r.restore(&pin).unwrap();
    assert_eq!(r.capture().unwrap().digest, pin.digest);
}

#[test]
fn settled_edges_do_not_reappear_through_later_anchors() {
    let mut r = runtime(1, 5, ActionDeliveryPolicy::DeferredUntilSettlement);
    r.sync_agents([agent(1)]).unwrap();
    step(&mut r, 5);
    let first = r.checkpoint().unwrap();
    r.sync_agents([agent(1), agent(2)]).unwrap();
    step(&mut r, 6);
    let second = r.checkpoint().unwrap();
    step(&mut r, 7);
    let effects = r.settle_and_publish(Tick(5)).unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].slot.key.agent, AgentId(1));
    r.restore(&second).unwrap();
    assert_eq!(
        r.capture().unwrap().snapshot_digest(),
        second.snapshot_digest()
    );
    assert!(r.settle_and_publish(Tick(4)).unwrap().is_empty());
    assert!(r.settle_and_publish(Tick(5)).unwrap().is_empty());
    let later = r.settle_and_publish(Tick(6)).unwrap();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].slot.key.agent, AgentId(2));
    r.restore(&first).unwrap();
    assert!(r.settle_and_publish(Tick(6)).unwrap().is_empty());
}

#[test]
fn replay_retains_all_4097_live_enter_edges() {
    let b = brain(ActionDeliveryPolicy::DeduplicatedEdge, false);
    let config = KernelConfig::for_brain(&b, 4097, 8);
    let mut r = AiRuntime::new(b, config, 4, 4).unwrap();
    r.delivery.ledger_limit = 4097;
    r.sync_agents((1..=4097).map(agent)).unwrap();
    let before = r.capture().unwrap();
    let digest = step(&mut r, 5);
    assert_eq!(r.effects().len(), 4097);
    r.restore(&before).unwrap();
    assert_eq!(step(&mut r, 5), digest);
    assert!(r.effects().is_empty());
    assert_eq!(r.ledger_pressure_events(), 0);
}

#[test]
fn local_ledger_pressure_never_changes_peer_simulation() {
    let peer = || {
        let mut r = runtime(1, 4, ActionDeliveryPolicy::DeduplicatedEdge);
        r.delivery.ledger_limit = 1;
        r
    };
    let (mut fast, mut slow) = (peer(), peer());
    for t in 1..=50 {
        for r in [&mut fast, &mut slow] {
            r.sync_agents([agent(t)]).unwrap();
            step(r, t);
            assert!(r.fault().is_none());
        }
        fast.settle_and_publish(Tick(t)).unwrap();
        assert_eq!(fast.effects().len(), 1);
        assert_eq!(slow.effects().len(), usize::from(t == 1));
        assert_eq!(fast.ledger_pressure_events(), 0);
        assert_eq!(slow.ledger_pressure_events(), t - 1);
        assert!(
            slow.callback(slow.kernel().committed_slots()[0].key)
                .is_some()
        );
        assert_eq!(
            fast.kernel().canonical_digest(),
            slow.kernel().canonical_digest(),
            "core at tick {t}"
        );
        assert_eq!(
            fast.checkpoint().unwrap().simulation_digest(),
            slow.checkpoint().unwrap().simulation_digest(),
            "simulation at tick {t}"
        );
    }
}

#[test]
fn partial_edge_batch_publishes_pressure_only_after_capture_and_deduplicates_replay() {
    let mut r = runtime(1, 4, ActionDeliveryPolicy::DeduplicatedEdge);
    r.delivery.ledger_limit = 1;
    r.sync_agents([agent(3), agent(2), agent(1)]).unwrap();
    let anchor = r.capture().unwrap();
    r.pool.fail_capture = true;
    assert_eq!(
        r.step(Tick(1), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err(),
        AiError::SnapshotPoolExhausted
    );
    assert_eq!(r.ledger_pressure_events(), 0);
    assert!(r.effects().is_empty());

    r.restore(&anchor).unwrap();
    let digest = step(&mut r, 1);
    assert_eq!(r.effects().len(), 1);
    assert_eq!(r.effects()[0].slot.key.agent, AgentId(1));
    assert_eq!(r.ledger_pressure_events(), 2);

    r.restore(&anchor).unwrap();
    assert_eq!(step(&mut r, 1), digest);
    assert!(r.effects().is_empty());
    assert_eq!(r.ledger_pressure_events(), 4);
}

#[test]
fn full_ledger_skips_only_new_edges_until_settlement_frees_space() {
    let mut r = runtime(1, 5, ActionDeliveryPolicy::DeduplicatedEdge);
    r.delivery.ledger_limit = 1;
    r.sync_agents([agent(1)]).unwrap();
    step(&mut r, 5);
    r.sync_agents([agent(1), agent(2)]).unwrap();
    let anchor = r.capture().unwrap();
    let observed = r
        .step(Tick(6), &AiReadView::default(), &mut AiInputs::default())
        .unwrap();
    assert_eq!(observed.status(), AiObserveStatus::Live);
    assert_eq!(
        observed.summary(None, None).summary.ledger_pressure_events,
        1
    );
    assert!(r.effects().is_empty());
    assert!(
        r.kernel()
            .active_execution(AgentId(2), ChannelId(0))
            .is_some()
    );
    r.restore(&anchor).unwrap();
    assert_eq!(r.ledger_pressure_events(), 1);
    assert!(r.settle_and_publish(Tick(5)).unwrap().is_empty());
    step(&mut r, 6);
    assert_eq!(r.effects().len(), 1);
    assert_eq!(r.effects()[0].slot.key.agent, AgentId(2));
    assert_eq!(r.ledger_pressure_events(), 1);
}

#[test]
fn callbacks_are_instance_local_but_digests_are_portable() {
    let mut a = simple();
    let mut b = simple();
    for rt in [&mut a, &mut b] {
        rt.sync_agents([agent(1)]).unwrap();
    }
    assert_eq!(step(&mut a, 0), step(&mut b, 0));
    let key = a.effects()[0].slot.key;
    let cb = a.callback(key).unwrap();
    assert_ne!(b.callback(key).unwrap().instance_id, cb.instance_id);
    let mut inputs = AiInputs::default();
    assert_eq!(
        inputs.push_feedback(&b, cb, TaskStatus::Success),
        Err(AiError::StaleCallback)
    );
    inputs.push_feedback(&a, cb, TaskStatus::Success).unwrap();
    assert_eq!(
        b.step(Tick(1), &AiReadView::default(), &mut inputs)
            .unwrap_err(),
        AiError::StaleCallback
    );
}

#[test]
fn fixed_capture_fails_immediately_for_unpublished_and_faulted_runtime() {
    use nara_app::{App, FixedCheckpointError, FixedResourceCheckpoint};
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    app.world_mut().unwrap().spawn(agent(1));
    for fault in [None, Some(AiError::StaleCallback)] {
        let mut rt = simple();
        if fault.is_none() {
            rt.sync_agents([agent(1)]).unwrap();
        }
        rt.fault = fault;
        app.world_mut().unwrap().insert_resource(rt);
        assert!(matches!(
            app.capture_fixed_timeline(),
            Err(FixedCheckpointError::ResourceCaptureFailed {
                resource: AiRuntime::KEY,
                ..
            })
        ));
        assert!(!app.rollback_admission().world_tainted);
    }
}

#[test]
fn fixed_restore_rejects_incompatible_runtime_before_writing_time() {
    use nara_app::{App, FixedCheckpointError, FixedTime};
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    app.world_mut().unwrap().spawn(agent(1));
    app.world_mut().unwrap().insert_resource(simple());
    let dt = std::time::Duration::from_millis(16);
    app.step_fixed(dt).unwrap();
    let anchor = app.capture_fixed_timeline().unwrap();
    app.step_fixed(dt).unwrap();
    let time = *app.world().resource::<FixedTime>();
    let check = |app: &mut App| {
        assert!(matches!(
            app.restore_fixed_timeline(&anchor),
            Err(FixedCheckpointError::ResourceRestoreMismatch { .. })
        ));
        assert_eq!(*app.world().resource::<FixedTime>(), time);
        assert!(!app.rollback_admission().world_tainted);
    };
    #[cfg(feature = "spatial")]
    {
        app.world_mut()
            .unwrap()
            .resource_mut::<AiRuntime>()
            .attach_spatial(spatial(1))
            .unwrap();
        check(&mut app);
    }
    app.world_mut().unwrap().remove_resource::<AiRuntime>();
    check(&mut app);
    app.world_mut().unwrap().insert_resource(simple());
    check(&mut app);
}

#[test]
fn fixed_fault_stops_gameplay_and_clears_projections() {
    use nara_app::{App, CoreStage, FixedSimSet};
    use nara_ecs::{IntoScheduleConfigs, ResMut, Resource};
    #[derive(Resource, Default)]
    struct Calls(usize);
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    app.init_resource::<Calls>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (|mut calls: ResMut<Calls>| calls.0 += 1).in_set(FixedSimSet::GameplayIntent),
        )
        .unwrap();
    app.world_mut().unwrap().insert_resource(simple());
    app.world_mut().unwrap().spawn(agent(1));
    let dt = std::time::Duration::from_millis(16);
    app.step_fixed(dt).unwrap();
    let rt = app.world().resource::<AiRuntime>();
    assert_eq!(rt.effects().len(), 1);
    let digest = rt.checkpoint().unwrap().snapshot_digest();
    app.world_mut().unwrap().spawn(agent(1));
    #[cfg(feature = "debug-draw")]
    {
        app.world_mut()
            .unwrap()
            .resource_mut::<nara_render_frame::AiOverlaySnapshot>()
            .tick = 99;
    }
    assert!(app.step_fixed(dt).is_err());
    assert_eq!(app.world().resource::<Calls>().0, 1);
    let rt = app.world().resource::<AiRuntime>();
    assert_eq!(rt.fault(), Some(&AiError::DuplicateAgent(AgentId(1))));
    assert!(rt.effects().is_empty());
    let source = app.world().resource::<AiObserveSnapshotSource>();
    assert_eq!(source.status(), AiObserveStatus::Faulted);
    let page = source.summary(None, None);
    assert_eq!(page.summary.digest, digest);
    assert!(page.entries.is_empty());
    #[cfg(feature = "debug-draw")]
    assert_eq!(
        app.world()
            .resource::<nara_render_frame::AiOverlaySnapshot>()
            .tick,
        0
    );
}

#[test]
fn ecs_retires_feedback_on_despawn_and_clears_observations_on_removal() {
    let mut app = nara_app::App::new();
    app.add_plugin(AiPlugin).unwrap();
    app.world_mut().unwrap().insert_resource(simple());
    let entity = app.world_mut().unwrap().spawn(agent(1)).id();
    let dt = std::time::Duration::from_millis(16);
    app.step_fixed(dt).unwrap();
    let rt = app.world().resource::<AiRuntime>();
    let cb = rt.callback(rt.effects()[0].slot.key).unwrap();
    let mut inputs = AiInputs::default();
    inputs.push_feedback(rt, cb, TaskStatus::Success).unwrap();
    app.world_mut().unwrap().insert_resource(inputs);
    app.world_mut().unwrap().despawn(entity);
    app.step_fixed(dt).unwrap();
    assert!(app.world().resource::<AiInputs>().feedback.is_empty());
    assert_eq!(
        app.world().resource::<AiObserveSnapshotSource>().status(),
        AiObserveStatus::Live
    );
    app.world_mut().unwrap().remove_resource::<AiRuntime>();
    #[cfg(feature = "debug-draw")]
    {
        app.world_mut()
            .unwrap()
            .resource_mut::<nara_render_frame::AiOverlaySnapshot>()
            .tick = 99;
    }
    app.step_fixed(dt).unwrap();
    assert_eq!(
        app.world().resource::<AiObserveSnapshotSource>().status(),
        AiObserveStatus::Uninitialized
    );
    #[cfg(feature = "debug-draw")]
    assert_eq!(
        app.world()
            .resource::<nara_render_frame::AiOverlaySnapshot>()
            .tick,
        0
    );
}

#[test]
fn all_channels_report_fresh_worker_scores_then_unscored_renewals() {
    let brain = channel_brain(ActionDeliveryPolicy::Continuous, false, 2);
    let config = KernelConfig::for_brain(&brain, 4, 0);
    let mut rt = AiRuntime::new(brain, config, 2, 4).unwrap();
    rt.sync_agents([agent(1)]).unwrap();
    let view = AiReadView::default();
    for (tick, score) in [(0, Some(1.0)), (1, None)] {
        let source = rt
            .step(Tick(tick), &view, &mut AiInputs::default())
            .unwrap();
        let page = source.decision(Some(1), None);
        assert_eq!(page.entries.len(), 2);
        for (i, (_, entry)) in page.entries.iter().enumerate() {
            assert_eq!(entry.channel as usize, i);
            assert_eq!(entry.action_id, Some(i as u16));
            assert_eq!(entry.score, score);
        }
        rt.set_optional_budget(0);
    }
}

#[test]
fn portable_capture_rejects_single_oversized_section_within_total_limit() {
    let rt = simple();
    let limits = WireLimits {
        max_section_bytes: 32,
        ..Default::default()
    };
    let full = AiSnapshot::capture(&rt).unwrap();
    assert!(u64::from(full.payload_byte_len) < limits.max_bytes);
    assert_eq!(
        AiSnapshot::capture_limited(&rt, limits),
        Err(AiError::Wire(WireError::LimitExceeded))
    );
}

#[cfg(feature = "spatial")]
fn limited_grid(pages: usize) -> SpatialAiWorld {
    let mut s = spatial(1);
    let mut config = s.grid.config();
    config.tile_pool_pages = pages;
    s.grid = krisix_spatial::prelude::ChunkedGridField::new_owned(config).unwrap();
    s
}

#[cfg(feature = "spatial")]
#[test]
fn failed_wall_edit_preserves_flow_and_dropped_pins_free_pages_before_edit() {
    use krisix_spatial::prelude::*;
    let mut r = simple();
    r.attach_spatial(limited_grid(2)).unwrap();
    let anchor = r.capture().unwrap();
    let s = r.spatial().unwrap();
    let cell = s.flow.local_to_cell(0, 0, 1).unwrap();
    let cost = s.flow.traversal_cost(cell);
    let revision = s.flow.topology_revision();
    assert_eq!(
        r.edit_spatial(Tick(0)).unwrap().set_cost(cell, 0),
        Err(AiError::Spatial(SpatialError::CapacityExceeded))
    );
    let s = r.spatial().unwrap();
    assert_eq!(s.flow.traversal_cost(cell), cost);
    assert_eq!(s.flow.topology_revision(), revision);
    assert!(s.grid.is_open(cell));
    drop(anchor);
    r.edit_spatial(Tick(0)).unwrap().set_cost(cell, 0).unwrap();
    r.capture().unwrap();
    let mut edit = r.edit_spatial(Tick(0)).unwrap();
    edit.set_cost(cell, 0).unwrap();
    assert!(!edit.grid.is_open(cell));
    assert_eq!(edit.flow.traversal_cost(cell), Some(0));
}

#[cfg(feature = "spatial")]
#[test]
fn stage_capacity_failure_does_not_consume_enter_edge() {
    use krisix_spatial::prelude::*;
    let mut r = runtime(1, 5, ActionDeliveryPolicy::DeduplicatedEdge);
    r.attach_spatial(limited_grid(3)).unwrap();
    let extra = r.capture().unwrap();
    step(&mut r, 0);
    r.sync_agents([agent(1)]).unwrap();
    let clean = r.capture().unwrap();
    assert_eq!(
        r.step(Tick(1), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err(),
        AiError::Spatial(SpatialError::CapacityExceeded)
    );
    assert!(matches!(
        r.kernel().committed_events(),
        [IntentEvent::Enter(
            _,
            EffectDelivery::DeduplicatedEdge { .. }
        )]
    ));
    drop(extra);
    assert!(r.capture().is_err());
    assert!(r.settle_and_publish(Tick(1)).is_err());
    assert!(r.effects().is_empty());
    r.restore(&clean).unwrap();
    step(&mut r, 1);
    assert_eq!(r.effects().len(), 1);
    assert_eq!(r.effects()[0].slot.key.agent, AgentId(1));
}

#[cfg(feature = "spatial")]
#[test]
fn recycle_error_retains_every_slot_and_rebinding_is_rejected() {
    let mut r = runtime(1, 3, ActionDeliveryPolicy::Continuous);
    r.attach_spatial(spatial(1)).unwrap();
    let a = r.capture().unwrap();
    let b = r.capture().unwrap();
    let current = r.capture().unwrap();
    assert_eq!(
        r.attach_spatial(spatial(1)),
        Err(AiError::InvalidConfiguration)
    );
    // Inject an ownership mismatch inaccessible through SpatialEdit.
    let flow = std::mem::replace(&mut r.spatial.as_mut().unwrap().flow, spatial(1).flow);
    drop((a, b));
    assert!(r.drain_retired().is_err());
    r.spatial.as_mut().unwrap().flow = flow;
    r.drain_retired().unwrap();
    let a = r.capture().unwrap();
    let b = r.capture().unwrap();
    assert_eq!(a.snapshot_digest(), current.snapshot_digest());
    assert_eq!(b.snapshot_digest(), current.snapshot_digest());
    assert!(matches!(r.capture(), Err(AiError::SnapshotPoolExhausted)));
}

#[cfg(feature = "spatial")]
#[test]
fn portable_restore_validates_eqs_capacity_before_publication() {
    use krisix_spatial::prelude::*;
    let mut r = simple();
    r.attach_spatial(spatial(1)).unwrap();
    let old = r.capture().unwrap();
    let save = AiSnapshot::capture(&r).unwrap();
    r.sync_agents([agent(1)]).unwrap();
    step(&mut r, 0);
    let published = r.checkpoint().unwrap();
    let key = r.effects()[0].slot.key;
    let cb = r.callback(key).unwrap();
    // Simulate a changed host configuration with an old-sized recycled slot.
    drop(old);
    r.spatial.as_mut().unwrap().eqs = EqsPool::new_owned(8, 4).unwrap();
    let before = AiSnapshot::capture(&r).unwrap();
    assert!(save.restore(&mut r).is_err());
    assert_eq!(AiSnapshot::capture(&r).unwrap(), before);
    assert!(Arc::ptr_eq(&published, &r.checkpoint().unwrap()));
    assert_eq!(r.callback(key), Some(cb));
    assert_eq!(r.host_branch_epoch(), 0);
    before.restore(&mut r).unwrap();
    let restored = r.checkpoint().unwrap();
    assert_eq!(r.spatial().unwrap().eqs.capacity(), 8);
    assert_eq!(AiSnapshot::capture(&r).unwrap(), before);
    r.restore(&restored).unwrap();
}

#[cfg(feature = "crowd")]
#[test]
fn orders_only_target_regiments_and_unit_ids_stay_separate() {
    use krisix_crowd::prelude::*;
    let mut c = crowd(1, 1);
    c.despawn_units(&mut [CrowdUnitId(100)]).unwrap();
    c.spawn_units(vec![(
        CrowdUnitId(1),
        CrowdGroup::Regiment(AgentId(1)),
        CrowdArchetypeId(0),
        CrowdMotion::default(),
    )])
    .unwrap();
    let mut rt = simple();
    rt.attach_crowd(c).unwrap();
    rt.sync_agents((1..=20).map(agent)).unwrap();
    let source = rt
        .step(Tick(0), &AiReadView::default(), &mut AiInputs::default())
        .unwrap();
    let page = source.summary(Some(1), None);
    assert_eq!(page.summary.total_agents, 20);
    assert_eq!(page.summary.total_crowd_units, 1);
    assert_eq!(page.entries[0].1.decisions[0].action_id, Some(0));
    assert_eq!(source.crowd(Some(1), None).entries[0].1.neighbors, None);
    let orders = rt.crowd().unwrap().world().group_orders();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].0, AgentId(1));
    let pin = rt.checkpoint().unwrap();
    assert_eq!(
        rt.attach_crowd(crowd(1, 1)),
        Err(AiError::InvalidConfiguration)
    );
    drop(pin);
    let mut c = rt.crowd_mut().unwrap();
    let free = c.world().free_pages();
    c.despawn_units(&mut [CrowdUnitId(1)]).unwrap();
    assert_eq!(c.world().free_pages(), free);
}

#[cfg(feature = "crowd")]
#[test]
fn too_many_commander_orders_fail_before_either_commit() {
    use krisix_crowd::prelude::*;
    let mut c = crowd(9, 1);
    c.despawn_units(&mut (100..109).map(CrowdUnitId).collect::<Vec<_>>())
        .unwrap();
    c.spawn_units(
        (1..=9)
            .map(|i| {
                (
                    CrowdUnitId(i),
                    CrowdGroup::Regiment(AgentId(i)),
                    CrowdArchetypeId(0),
                    CrowdMotion::default(),
                )
            })
            .collect(),
    )
    .unwrap();
    let before = c.world().canonical_digest();
    let mut rt = simple();
    rt.attach_crowd(c).unwrap();
    rt.sync_agents((1..=9).map(agent)).unwrap();
    assert_eq!(
        rt.step(Tick(0), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err(),
        AiError::Crowd(CrowdError::CapacityExceeded)
    );
    assert!(rt.kernel().committed_slots().is_empty());
    assert_eq!(rt.crowd().unwrap().world().canonical_digest(), before);
}

#[cfg(all(feature = "debug-draw", feature = "spatial"))]
#[test]
fn xz_overlay_projects_positive_second_axis_through_draw() {
    use nara_render_frame::{DeveloperDebugGeometry, ai_overlay::*};
    let _fp = DeterministicFpGuard::enter();
    let mut s = spatial(1);
    s.flow.clear_goals().unwrap();
    s.flow
        .set_goal(s.flow.local_to_cell(0, 8, 0).unwrap())
        .unwrap();
    let mut view = AiReadView::default();
    view.cells
        .insert(AgentId(1), s.flow.local_to_cell(0, 0, 0).unwrap());
    view.positions.insert(TargetKey::Entity(1), [2., 4., 6.]);
    let mut rt = simple();
    assert_eq!(rt.overlay_plane(), AiOverlayPlane::Xy);
    rt.set_overlay_plane(AiOverlayPlane::Xz);
    rt.attach_spatial(s).unwrap();
    rt.sync_agents([agent(1)]).unwrap();
    rt.step(Tick(0), &view, &mut AiInputs::default()).unwrap();
    let page = rt
        .step(Tick(1), &view, &mut AiInputs::default())
        .unwrap()
        .spatial(None, None);
    assert_eq!(page.entries[0].1.flow, [0., 1.]);
    let o = &mut rt.overlay;
    assert_eq!(o.plane, AiOverlayPlane::Xz);
    assert_eq!(o.flow_arrows.as_slice()[0].end, [2., 4., 7.]);
    o.eqs_candidates.push(AiEqsCandidate {
        position: [2.8, 4., 6.5],
        score: 1.,
        agent_id: 1,
        selected: true,
    });
    let mut geometry = DeveloperDebugGeometry::default();
    overlay::draw(o, &mut geometry);
    let lines = geometry.three_d.lines();
    assert_eq!(lines.len(), 9);
    for l in lines {
        assert_ne!(l.points[0], l.points[1]);
        assert!(l.points.iter().all(|p| p.y == 4.));
    }
    assert!(lines[1].points[0].z < lines[1].points[1].z);
    assert_eq!(lines[3].points[1].to_array(), [2.15, 4., 6.7]);
    assert_eq!(lines[4].points[1].to_array(), [1.85, 4., 6.7]);
    assert_eq!(lines[5].points[0].z, 5.5);
    assert_eq!(lines[7].points[0].z, 6.5);
}

#[test]
fn settlement_schedule_does_not_enter_simulation() {
    let mut peers = (0..4)
        .map(|_| runtime(1, 5, ActionDeliveryPolicy::DeferredUntilSettlement))
        .collect::<Vec<_>>();
    for t in 1..=16 {
        let mut expected = None;
        for (i, r) in peers.iter_mut().enumerate() {
            r.sync_agents((1..=t).map(agent)).unwrap();
            step(r, t);
            let before = r.checkpoint().unwrap();
            let delay = [0, 3, t % 2, t % 5][i];
            r.settle_and_publish(Tick(t.saturating_sub(delay))).unwrap();
            let after = r.checkpoint().unwrap();
            after.verify_snapshot_digest().unwrap();
            assert_eq!(after.simulation_digest(), before.simulation_digest());
            assert_eq!(
                after.simulation_digest(),
                *expected.get_or_insert(after.simulation_digest())
            );
        }
    }
    assert_eq!(AiRuntime::recommended_snapshot_pool_capacity(32, 12, 4), 50);
}
#[test]
fn settlement_cannot_consume_future_effects() {
    let mut r = runtime(1, 4, ActionDeliveryPolicy::DeferredUntilSettlement);
    r.sync_agents([agent(1)]).unwrap();
    step(&mut r, 1);
    let old = r.checkpoint().unwrap();
    assert_eq!(
        r.settle_and_publish(Tick(10)).unwrap_err(),
        AiError::FutureSettlement(Tick(10))
    );
    assert_eq!(r.delivery.settled_watermark, None);
    assert!(std::sync::Arc::ptr_eq(&old, &r.checkpoint().unwrap()));
    r.sync_agents([agent(1), agent(2)]).unwrap();
    step(&mut r, 2);
    assert_eq!(r.settle_and_publish(Tick(2)).unwrap().len(), 2);
    r.restore(&old).unwrap();
    assert!(r.settle_and_publish(Tick(2)).unwrap().is_empty());
    assert_eq!(r.delivery.deferred.len(), 0);
}
#[test]
fn failed_settlement_retries_and_reconciles_restored_prefix() {
    let mut r = runtime(1, 4, ActionDeliveryPolicy::DeferredUntilSettlement);
    r.sync_agents([agent(1)]).unwrap();
    step(&mut r, 1);
    let old = r.checkpoint().unwrap();
    r.pool.fail_capture = true;
    assert_eq!(
        r.settle_and_publish(Tick(1)).unwrap_err(),
        AiError::SnapshotPoolExhausted
    );
    assert!(std::sync::Arc::ptr_eq(&old, &r.checkpoint().unwrap()));
    assert_eq!(r.delivery.settled_watermark, None);
    assert_eq!(r.delivery.deferred.len(), 1);
    assert_eq!(r.settle_and_publish(Tick(1)).unwrap().len(), 1);
    let new = r.checkpoint().unwrap();
    assert_ne!(old.snapshot_digest(), new.snapshot_digest());
    r.restore(&old).unwrap();
    assert!(r.settle_and_publish(Tick(1)).unwrap().is_empty());
    assert_eq!(
        r.checkpoint().unwrap().snapshot_digest(),
        new.snapshot_digest()
    );
}
#[test]
fn portable_simulation_continues_in_another_app() {
    let make = || {
        let mut app = nara_app::App::new();
        app.add_plugin(AiPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(runtime(1, 5, ActionDeliveryPolicy::DeferredUntilSettlement));
        world.spawn(agent(3));
        app
    };
    let (mut a, mut b) = (make(), make());
    let dt = std::time::Duration::from_millis(16);
    a.step_fixed(dt).unwrap();
    b.step_fixed(dt).unwrap();
    let save = AiSnapshot::capture(a.world().resource::<AiRuntime>()).unwrap();
    save.restore_world(b.world_mut().unwrap()).unwrap();
    for _ in 0..3 {
        let digest = |app: &nara_app::App| {
            app.world()
                .resource::<AiRuntime>()
                .checkpoint()
                .unwrap()
                .simulation_digest()
        };
        assert_eq!(digest(&a), digest(&b));
        a.step_fixed(dt).unwrap();
        b.step_fixed(dt).unwrap();
    }
}

#[cfg(feature = "spatial")]
#[test]
fn undersized_flow_after_grid_retain_preserves_ledger_and_publication() {
    let mut r = runtime(1, 4, ActionDeliveryPolicy::DeduplicatedEdge);
    r.attach_spatial(spatial(2)).unwrap();
    r.delivery.ledger_limit = 1;
    r.sync_agents([agent(1)]).unwrap();
    step(&mut r, 1);
    let old = r.checkpoint().unwrap();
    // Inject an undersized extension into the next reserved slot. The preceding
    // grid capture retains pages, so the retry must also recycle a partial lease.
    let mut lease = r.take_lease().unwrap();
    let field = &mut lease.slot.as_mut().unwrap().fields.as_mut().unwrap().grid;
    let good_grid = std::mem::replace(field, spatial(1).grid.alloc_snapshot());
    drop(lease);
    assert_eq!(
        r.settle_and_publish(Tick(1)).unwrap_err(),
        AiError::Spatial(krisix_spatial::prelude::SpatialError::CapacityExceeded)
    );
    assert!(std::sync::Arc::ptr_eq(&old, &r.checkpoint().unwrap()));
    let mut lease = r.take_lease().unwrap();
    let fields = lease.slot.as_mut().unwrap().fields.as_mut().unwrap();
    fields.grid = good_grid;
    let field = &mut fields.flow;
    let good = std::mem::replace(field, spatial(1).flow.alloc_snapshot());
    drop(lease);
    assert_eq!(
        r.settle_and_publish(Tick(1)).unwrap_err(),
        AiError::Spatial(krisix_spatial::prelude::SpatialError::InvalidField)
    );
    assert!(std::sync::Arc::ptr_eq(&old, &r.checkpoint().unwrap()));
    assert_eq!(r.delivery.settled_watermark, None);
    let mut lease = r.take_lease().unwrap();
    lease.slot.as_mut().unwrap().fields.as_mut().unwrap().flow = good;
    drop(lease);
    r.sync_agents([agent(1), agent(2)]).unwrap();
    step(&mut r, 2);
    assert!(r.effects().is_empty());
    assert_eq!(r.ledger_pressure_events(), 1);
    r.restore(&old).unwrap();
    assert!(r.settle_and_publish(Tick(1)).unwrap().is_empty());
    r.sync_agents([agent(1), agent(2)]).unwrap();
    step(&mut r, 2);
    assert_eq!(r.effects().len(), 1);
}

#[cfg(feature = "spatial")]
#[test]
fn portal_edits_preflight_the_whole_table_and_restore_both_fronts() {
    use std::num::NonZeroU16;
    let mut rt = simple();
    let field = spatial(1);
    let [a, b, c] = [0, 4, 8].map(|x| field.flow.local_to_cell(0, 0, x).unwrap());
    rt.attach_spatial(field).unwrap();
    let cost = NonZeroU16::MIN;
    {
        let mut edit = rt.edit_spatial(Tick(0)).unwrap();
        edit.upsert_portal(a, c, NonZeroU16::new(4).unwrap())
            .unwrap();
        edit.upsert_portal(a, c, cost).unwrap();
        edit.upsert_portal(c, b, cost).unwrap();
        let revision = edit.flow.topology_revision();
        assert!(edit.upsert_portal(b, c, cost).is_err());
        assert!(edit.replace_portals([((a, a), cost)].into()).is_err());
        assert_eq!(edit.flow.topology_revision(), revision);
        assert_eq!(edit.flow.portals().len(), 2);
        assert_eq!(edit.portals()[&(a, c)], cost);
    }
    step(&mut rt, 0);
    step(&mut rt, 1);
    let mut view = AiReadView::default();
    view.cells.insert(AgentId(1), a);
    let snapshot = AiSnapshot::capture(&rt).unwrap();
    let lease = rt.checkpoint().unwrap();
    for portable in [false, true] {
        rt.edit_spatial(Tick(2))
            .unwrap()
            .remove_portal(a, c)
            .unwrap();
        assert_eq!(rt.spatial().unwrap().flow.portals().len(), 1);
        if portable {
            snapshot.restore(&mut rt).unwrap();
        } else {
            rt.restore(&lease).unwrap();
        }
        let field = rt.spatial().unwrap();
        assert_eq!(field.portals().len(), 2);
        assert_eq!(field.flow.portals().len(), 2);
        assert_eq!(field.observe(AgentId(1), &view).unwrap().flow, [1., 0.]);
        assert_eq!(
            rt.checkpoint().unwrap().simulation_digest(),
            lease.simulation_digest()
        );
    }
}

#[cfg(feature = "nav-2d")]
#[test]
fn planar_bridge_recovers_an_evicted_cursor_and_revokes_admission() {
    use nara_app::{App, FixedTime};
    use nara_nav::{
        Nav2dPlugin, NavAreaId, NavMesh2dAsset, NavMesh2dQuery, OffMeshLink2d, OffMeshLinkPolicy::*,
    };
    let mut app = App::new();
    app.add_plugins((Nav2dPlugin, AiPlugin, NavSpatialBridge2dPlugin))
        .unwrap();
    let mut rt = simple();
    rt.attach_spatial(spatial(1)).unwrap();
    rt.capture().unwrap();
    let a = [1.5, 0.5].into();
    let b = [8.5, 0.5].into();
    let asset = NavMesh2dAsset::new(
        vec![[0., 0.].into(), [16., 0.].into(), [0., 16.].into()],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let mut query = NavMesh2dQuery::new(Arc::new(asset)).unwrap();
    let id = query
        .add_off_mesh_link(OffMeshLink2d {
            start: a,
            end: b,
            max_snap_distance: 0.,
            cost_multiplier: 1.,
            bidirectional: true,
            area: NavAreaId(0),
            tag: 7,
        })
        .unwrap();
    app.insert_resource(query)
        .unwrap()
        .insert_resource(rt)
        .unwrap();
    for (policy, count) in [(Open, 2), (DrainOnly, 0), (Open, 2), (Closed, 0)] {
        let mut query = app.world_mut().unwrap().resource_mut::<NavMesh2dQuery>();
        if policy == Closed {
            for _ in 0..513 {
                assert!(query.set_off_mesh_link_policy(id, DrainOnly));
                assert!(query.set_off_mesh_link_policy(id, Open));
            }
        }
        assert!(query.set_off_mesh_link_policy(id, policy));
        let next = query.publications().back().unwrap().1 + 1;
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let s = app.world().resource::<AiRuntime>().spatial().unwrap();
        assert_eq!(s.nav_pub_next_seq(), next);
        assert_eq!(s.portals().len(), count);
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 15, 15).unwrap()),
            Some(0)
        );
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 0, 1).unwrap()),
            Some(1)
        );
    }
}

#[test]
fn direct_transition_failure_revokes_ready_and_capture_until_restore() {
    let mut rt = simple();
    rt.sync_agents([agent(1)]).unwrap();
    step(&mut rt, 1);
    let clean = rt.checkpoint().unwrap();
    assert!(!rt.effects().is_empty());
    rt.pool.fail_capture = true;
    assert!(
        rt.step(Tick(2), &AiReadView::default(), &mut AiInputs::default())
            .is_err()
    );
    assert!(rt.effects().is_empty());
    assert!(rt.capture().is_err());
    assert!(rt.settle_and_publish(Tick(2)).is_err());
    rt.restore(&clean).unwrap();
    step(&mut rt, 2);
    assert_eq!(rt.effects().len(), 1);
}

#[test]
fn deferred_anchors_share_history_and_prune_by_tick() {
    let mut rt = runtime(1, 8, ActionDeliveryPolicy::DeferredUntilSettlement);
    rt.sync_agents([agent(1)]).unwrap();
    step(&mut rt, 1);
    let mut edge = *rt.delivery.deferred.iter().next().unwrap();
    let mut pins = Vec::new();
    for tick in 2..=1024 {
        edge.tick = Tick(tick);
        let reserved = rt.take_lease().unwrap();
        let lease = rt.capture_with_edges(reserved, &[edge]).unwrap();
        if [8, 64, 256, 1024].contains(&tick) {
            pins.push(lease);
        }
    }
    let digest = pins[0].simulation_digest();
    assert_eq!(
        rt.check_step(AiRuntime::MAX_DEFERRED_EFFECTS).map(drop),
        Err(AiError::DeferredCapacity)
    );
    for (lease, count) in pins.iter().zip([8, 64, 256, 1024]) {
        assert_eq!(lease.simulation_digest(), digest);
        lease.verify_snapshot_digest().unwrap();
        let mut queue = lease.slot.as_ref().unwrap().host.deferred.clone();
        assert_eq!(queue.len(), count);
        let removed = queue.drain(Tick(count as u64 / 2));
        assert_eq!(removed.len(), count / 2);
        assert_eq!(queue.len(), count / 2);
        let mut rebuilt = checkpoint::Deferred::default();
        for e in queue.iter() {
            rebuilt.append(&[*e]).unwrap();
        }
        assert_eq!(queue.digest(), rebuilt.digest());
    }
}

#[test]
fn empty_ai_world_round_trips_and_hashes_resource_presence() {
    use nara_app::{App, FixedBytes};
    let digest = |app: &App| {
        let mut out = FixedBytes::new(&|_| None);
        app.encode_fixed_checkpoints(&[], &mut out);
        out.try_finish().unwrap()
    };
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    let empty = app.capture_fixed_timeline().unwrap();
    let before = digest(&app);
    app.restore_fixed_timeline(&empty).unwrap();
    app.insert_resource(simple()).unwrap();
    let present = app.capture_fixed_timeline().unwrap();
    assert_ne!(before, digest(&app));
    app.restore_fixed_timeline(&empty).unwrap();
    assert!(!app.world().contains_resource::<AiRuntime>());
    assert_eq!(before, digest(&app));
    assert!(app.restore_fixed_timeline(&present).is_err());
    assert!(!app.rollback_admission().world_tainted);
}

fn limited(policies: &[ActionDeliveryPolicy], limit: usize) -> Result<AiRuntime, AiError> {
    let brain = policy_brain(policies, false);
    let cfg = KernelConfig::for_brain(&brain, 1, 8);
    AiRuntime::with_deferred_limit(brain, cfg, 1, 8, limit)
}
#[test]
fn only_channels_with_deferred_enters_reserve_tail_capacity() {
    use ActionDeliveryPolicy::{Continuous, DeferredUntilSettlement as Deferred};
    let mut continuous = limited(&[Continuous, Continuous], 0).unwrap();
    continuous.sync_agents([agent(1)]).unwrap();
    step(&mut continuous, 1);
    assert_eq!(continuous.effects().len(), 2);
    assert!(matches!(
        limited(&[Deferred, Deferred], 1),
        Err(AiError::InvalidConfiguration)
    ));
    let mut rt = limited(&[Continuous, Deferred], 1).unwrap();
    rt.sync_agents([agent(1)]).unwrap();
    step(&mut rt, 1);
    assert_eq!(rt.effects().len(), 1);
    assert_eq!(rt.pending_deferred_effects(), 1);
    assert_eq!(
        rt.step(Tick(2), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err(),
        AiError::DeferredCapacity
    );
    assert!(rt.effects().is_empty());
    assert!(rt.fault().is_none());
    rt.settle_and_publish(Tick(1)).unwrap();
    step(&mut rt, 2);
}
#[test]
fn pool_preflight_failure_clears_previous_effects_and_is_retryable() {
    let mut rt = runtime(1, 2, ActionDeliveryPolicy::Continuous);
    let pin = rt.checkpoint().unwrap();
    rt.sync_agents([agent(1)]).unwrap();
    step(&mut rt, 1);
    let current = rt.checkpoint().unwrap();
    assert!(!rt.effects().is_empty());
    assert_eq!(
        rt.step(Tick(2), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err(),
        AiError::SnapshotPoolExhausted
    );
    assert!(rt.effects().is_empty());
    assert!(rt.fault().is_none());
    drop((pin, current));
    step(&mut rt, 2);
}
#[test]
fn app_pauses_before_fixed_systems_and_resumes_at_exact_tick_after_settlement() {
    use nara_app::App;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    app.add_systems(nara_app::FixedPreStep, move || {
        counter.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    app.insert_resource(limited(&[ActionDeliveryPolicy::DeferredUntilSettlement], 1).unwrap())
        .unwrap();
    app.world_mut().unwrap().spawn(agent(1));
    let dt = std::time::Duration::from_millis(16);
    let first = app
        .step_fixed_batch(dt, std::num::NonZeroU32::new(2).unwrap())
        .unwrap();
    assert_eq!(first.status.fixed_steps, 1);
    assert!(first.status.simulation_paused);
    for _ in 0..2 {
        let blocked = app.step_fixed(dt).unwrap();
        assert!(blocked.status.simulation_paused);
        assert_eq!(blocked.status.fixed_steps, 0);
        assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
    assert_eq!(
        app.world_mut()
            .unwrap()
            .resource_mut::<AiRuntime>()
            .settle_and_publish(Tick(1))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(app.step_fixed(dt).unwrap().status.fixed_steps, 1);
    assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 2);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}
#[test]
fn portable_restore_rejects_checksummed_deferred_tick_beyond_core() {
    let mut rt = runtime(1, 8, ActionDeliveryPolicy::DeferredUntilSettlement);
    rt.sync_agents([agent(1)]).unwrap();
    step(&mut rt, 1);
    let mut edge = *rt.delivery.deferred.iter().next().unwrap();
    edge.tick = Tick(5);
    rt.delivery.deferred = Default::default();
    rt.delivery.deferred.append(&[edge]).unwrap();
    let bad = AiSnapshot::capture(&rt).unwrap();
    let mut target = runtime(1, 8, ActionDeliveryPolicy::DeferredUntilSettlement);
    let before = target.checkpoint().unwrap();
    assert_eq!(bad.restore(&mut target), Err(AiError::InvalidSnapshot));
    assert!(Arc::ptr_eq(&before, &target.checkpoint().unwrap()));
}

#[test]
fn ecs_retries_same_tick_after_snapshot_pressure() {
    let mut app = nara_app::App::new();
    app.add_plugin(AiPlugin).unwrap();
    let rt = runtime(1, 2, ActionDeliveryPolicy::Continuous);
    let pin = rt.checkpoint().unwrap();
    app.insert_resource(rt).unwrap();
    app.world_mut().unwrap().spawn(agent(1));
    let dt = std::time::Duration::from_millis(16);
    assert_eq!(app.step_fixed(dt).unwrap().status.fixed_steps, 1);
    assert!(app.step_fixed(dt).unwrap().status.simulation_paused);
    assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 1);
    assert!(app.world().resource::<AiRuntime>().fault().is_none());
    drop(pin);
    assert_eq!(app.step_fixed(dt).unwrap().status.fixed_steps, 1);
    assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 2);
}
#[test]
fn portable_restore_rejects_target_deferred_overflow_atomically() {
    let policy = [ActionDeliveryPolicy::DeferredUntilSettlement];
    let mut src = limited(&policy, 2).unwrap();
    src.sync_agents([agent(1)]).unwrap();
    step(&mut src, 1);
    src.sync_agents([agent(2)]).unwrap();
    step(&mut src, 2);
    assert_eq!(src.pending_deferred_effects(), 2);
    let snap = AiSnapshot::capture(&src).unwrap();
    let mut dst = limited(&policy, 1).unwrap();
    let before = dst.checkpoint().unwrap();
    assert_eq!(snap.restore(&mut dst), Err(AiError::DeferredCapacity));
    assert!(Arc::ptr_eq(&before, &dst.checkpoint().unwrap()));
    assert_eq!(dst.pending_deferred_effects(), 0);
}

#[test]
fn fixed_pre_step_cannot_steal_admitted_snapshot() {
    use nara_app::{App, FixedPreStep};
    let dt = std::time::Duration::from_millis(16);
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    let rt = runtime(1, 2, ActionDeliveryPolicy::Continuous);
    let pin = rt.checkpoint().unwrap();
    app.insert_resource(rt).unwrap();
    app.world_mut().unwrap().spawn(agent(1));
    app.add_systems(
        FixedPreStep,
        |mut rt: nara_ecs::ResMut<AiRuntime>, mut inputs: nara_ecs::ResMut<AiInputs>| {
            assert!(matches!(rt.capture(), Err(AiError::SnapshotPoolExhausted)));
            inputs.invalidations.push(AgentInvalidation {
                agent: agent(1).id,
                channel: None,
            });
        },
    )
    .unwrap();
    let mut reference = runtime(1, 2, ActionDeliveryPolicy::Continuous);
    reference.sync_agents([agent(1)]).unwrap();
    let mut held = Some(pin);
    for tick in 1..=2 {
        if tick == 2 {
            assert!(app.step_fixed(dt).unwrap().status.simulation_paused);
            assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 1);
            drop(held.take());
        }
        let mut inputs = AiInputs::default();
        inputs.invalidations.push(AgentInvalidation {
            agent: agent(1).id,
            channel: None,
        });
        reference
            .step(Tick(tick), &AiReadView::default(), &mut inputs)
            .unwrap();
        assert_eq!(app.step_fixed(dt).unwrap().status.fixed_steps, 1);
        assert!(
            app.world()
                .resource::<nara_app::RuntimeFaultReporter>()
                .fault()
                .is_none()
        );
        assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), tick);
        assert!(app.world().resource::<AiInputs>().invalidations.is_empty());
        let rt = app.world().resource::<AiRuntime>();
        assert!(rt.fault().is_none());
        assert_eq!(
            rt.checkpoint().unwrap().simulation_digest(),
            reference.checkpoint().unwrap().simulation_digest()
        );
    }
}

#[test]
fn skipped_or_faulted_fixed_step_returns_capacity_before_next_capture() {
    use nara_app::{App, AppExitRequests, FixedPreStep, FrameIntent};
    for fault in [false, true] {
        let mut app = App::new();
        app.add_plugin(AiPlugin).unwrap();
        app.insert_resource(runtime(1, 2, ActionDeliveryPolicy::Continuous))
            .unwrap();
        if fault {
            app.add_systems(FixedPreStep, || -> Result<(), nara_ecs::BevyError> {
                Err(nara_ecs::BevyError::error(AiError::InvalidConfiguration))
            })
            .unwrap();
        } else {
            app.add_systems(
                FrameIntent,
                |mut requests: nara_ecs::ResMut<AppExitRequests>| requests.request_exit(),
            )
            .unwrap();
        }
        let result = app.step_fixed(std::time::Duration::from_millis(16));
        if fault {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap().status.fixed_steps, 0);
            assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 0);
        }
        let rt = app.world().resource::<AiRuntime>();
        assert!(rt.take_fixed().unwrap().is_none());
        drop(rt.check_step(1).unwrap());
    }
}

#[test]
fn zero_ledger_suppresses_all_edges_without_stalling_simulation() {
    let mut limited = runtime(2, 4, ActionDeliveryPolicy::DeduplicatedEdge);
    let mut peer = runtime(2, 4, ActionDeliveryPolicy::DeduplicatedEdge);
    limited.delivery.ledger_limit = 0;
    for tick in 1..=12 {
        limited.sync_agents([agent(tick)]).unwrap();
        peer.sync_agents([agent(tick)]).unwrap();
        assert_eq!(step(&mut limited, tick), step(&mut peer, tick));
        assert!(limited.effects().is_empty());
        assert_eq!(peer.effects().len(), 1);
        assert_eq!(limited.ledger_pressure_events(), tick);
    }
}

#[test]
fn scoped_worker_panic_aborts_before_publication_and_pool_recovers() {
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut r = simple();
        r.sync_agents([agent(1), agent(2)]).unwrap();
        let before = r.kernel().canonical_digest();
        r.panic_worker = Some(1);
        let error = r
            .step(Tick(1), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err();
        assert_eq!(error, AiError::WorkerPanicked);
        assert_eq!(r.fault(), Some(&AiError::WorkerPanicked));
        assert!(r.effects().is_empty());
        assert_eq!(r.kernel().canonical_digest(), before);
        step(&mut simple(), 1);
        send.send(()).unwrap();
    });
    recv.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    worker.join().unwrap();
}

#[cfg(feature = "crowd")]
#[test]
fn crowd_worker_panic_overrides_invalid_input_and_replays_both_pages() {
    use krisix_crowd::prelude::CrowdError;
    let make = || {
        let mut r = runtime(2, 8, ActionDeliveryPolicy::DeduplicatedEdge);
        r.sync_agents([agent(1), agent(2)]).unwrap();
        r.attach_crowd(crowd(512, 2)).unwrap();
        step(&mut r, 1);
        r
    };
    let mut r = make();
    let mut control = make();
    let anchor = r.checkpoint().unwrap();
    let core = r.kernel().canonical_digest();
    let units = r.crowd().unwrap();
    let crowd = units.world().canonical_digest();
    let motion = units.kinematics().clone();
    assert_eq!(motion.iter().len(), 512);
    let ledger = r.delivery.ledger().clone();
    assert!(!ledger.is_empty());
    for (invalid, panic, expected) in [
        (Some(0), None, AiError::Crowd(CrowdError::InvalidInput)),
        (Some(0), Some(1), AiError::WorkerPanicked),
        (None, Some(1), AiError::WorkerPanicked),
    ] {
        let c = r.crowd.as_mut().unwrap();
        c.invalid_worker = invalid;
        c.panic_worker = panic;
        let error = r
            .step(Tick(2), &AiReadView::default(), &mut AiInputs::default())
            .unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(r.fault(), Some(&expected));
        assert_eq!(r.checkpoint().err(), Some(expected));
        assert_eq!(r.kernel().canonical_digest(), core);
        assert_eq!(r.crowd().unwrap().world().canonical_digest(), crowd);
        assert_eq!(r.crowd().unwrap().kinematics(), &motion);
        assert_eq!(r.delivery.ledger(), &ledger);
        assert!(r.effects().is_empty());
        r.restore(&anchor).unwrap();
        assert!(r.fault().is_none());
    }
    r.crowd.as_mut().unwrap().panic_worker = None;
    for tick in 2..=5 {
        assert_eq!(step(&mut r, tick), step(&mut control, tick));
        assert_eq!(
            r.checkpoint().unwrap().simulation_digest(),
            control.checkpoint().unwrap().simulation_digest()
        );
        assert_eq!(
            r.crowd().unwrap().kinematics(),
            control.crowd().unwrap().kinematics()
        );
        assert_eq!(r.delivery.ledger(), control.delivery.ledger());
    }
}
