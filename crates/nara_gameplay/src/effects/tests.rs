use super::*;
use fixture::*;

// Each branch costs 1 + 64 leaf applications. The timer costs one detach.
fn fanout(branches: usize) -> GameplayCatalogAsset {
    let mut catalog = sample_catalog_asset();
    let mut leaf = catalog.spec.effects[0].clone();
    leaf.id = "leaf".into();
    leaf.on_apply.clear();
    let branch = GameplayEffectSpec {
        id: "instant".into(),
        on_expire: vec![leaf.id.clone(); 64],
        ..leaf.clone()
    };
    let timer = GameplayEffectSpec {
        id: "heal".into(),
        duration: EffectDuration::Finite(NonZeroU32::MIN),
        on_expire: vec![branch.id.clone(); branches],
        ..leaf.clone()
    };
    catalog.spec.effects = vec![timer, branch, leaf];
    catalog
}

#[cfg(feature = "cooked")]
#[test]
fn catalog_counts_every_path_through_shared_instant_nodes() {
    let mut catalog = fanout(126);
    encode_cooked(&catalog).unwrap();
    catalog.spec.effects[0].on_expire.push("instant".into());
    for duration in [
        EffectDuration::Finite(NonZeroU32::MIN),
        EffectDuration::Instant,
        EffectDuration::Infinite,
    ] {
        catalog.spec.effects[0].duration = duration;
        assert!(matches!(
            encode_cooked(&catalog),
            Err(GameplayError::LimitExceeded { actual: 8256, .. })
        ));
        let bytes = crate::wire::encode_validated(&catalog).unwrap();
        assert!(matches!(
            decode_cooked(&bytes),
            Err(GameplayError::LimitExceeded { actual: 8256, .. })
        ));
    }
}

#[test]
fn coincident_expiry_is_reserved_before_commit_and_can_spend_the_full_tick() {
    let catalog = fanout(63);
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let apply = GameplayCommand::ApplyEffect {
        source: actor,
        target: actor,
        effect_id: "heal".into(),
    };
    let before = state.clone();
    let mut input = GameplayTickInput {
        commands: vec![apply; 3],
        ..Default::default()
    };
    assert!(matches!(
        step_tick(&catalog, &mut state, &input),
        Err(GameplayError::LimitExceeded {
            budget: "expiration and periodic mutations",
            actual: 12288,
            ..
        })
    ));
    assert_eq!(state, before);
    input.commands.truncate(2);
    step_tick(&catalog, &mut state, &input).unwrap();
    assert_eq!(state.actors[&actor].effects.len(), 2);
    input.commands.clear();
    input.sim_tick = SimTick(1);
    step_tick(&catalog, &mut state, &input).unwrap();
    assert_eq!(state.sim_tick, SimTick(2));
    assert!(state.actors[&actor].effects.is_empty());
}

#[test]
fn deferred_children_reserve_their_own_expiry_and_periodic_work() {
    let mut catalog = fanout(63);
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let mut parent = catalog.spec.effects[0].clone();
    parent.id = "parent".into();
    parent.on_expire = vec!["heal".into()];
    catalog.spec.effects.push(parent);
    catalog.spec.effects[0].period = Some(NonZeroU32::MIN);
    apply_effect(&catalog, &mut state, actor, actor, &"parent".into()).unwrap();
    let before = state.clone();
    assert!(matches!(
        apply_effect(&catalog, &mut state, actor, actor, &"parent".into()),
        Err(GameplayError::LimitExceeded { actual: 8194, .. })
    ));
    assert_eq!(state, before);
    catalog.spec.effects[0].on_expire.clear();
    catalog.spec.effects[0].periodic =
        vec![sample_catalog_spec().effects[0].on_apply[0].clone(); 2048];
    assert!(matches!(
        apply_effect(&catalog, &mut state, actor, actor, &"parent".into()),
        Err(GameplayError::LimitExceeded {
            budget: "periodic mutations",
            actual: 4098,
            ..
        })
    ));
    assert_eq!(state, before);
}

#[test]
fn finite_chains_reserve_only_the_peak_live_grant_records() {
    let mut catalog = fanout(0);
    let timer = catalog.spec.effects.remove(0);
    catalog.spec.effects = (0..32)
        .map(|i| GameplayEffectSpec {
            id: EffectId(format!("stage_{i:02}")),
            grants: if i == 31 {
                vec![TagId(1), TagId(2)]
            } else {
                vec![TagId(1); 17]
            },
            on_expire: if i == 31 {
                vec![]
            } else {
                vec![EffectId(format!("stage_{:02}", i + 1))]
            },
            ..timer.clone()
        })
        .collect();
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let base = crate::limits::check_record_budget(&state, GameplayLimits::MAX).unwrap();
    step_tick(
        &catalog,
        &mut state,
        &GameplayTickInput {
            commands: vec![
                GameplayCommand::ApplyEffect {
                    source: actor,
                    target: actor,
                    effect_id: "stage_00".into()
                };
                128
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(state.actors[&actor].tags.grants.len(), 128);
    // Each final stage needs one more record than its predecessor.
    let mut limits = GameplayLimits {
        max_records: base + 128 * 3,
        ..GameplayLimits::MAX
    };
    check_state_budgets(&state, &catalog, limits).unwrap();
    limits.max_records -= 1;
    assert!(matches!(
        check_state_budgets(&state, &catalog, limits),
        Err(GameplayError::LimitExceeded {
            budget: "state records",
            ..
        })
    ));
}

fn spawned_children() -> GameplayCatalogAsset {
    let mut catalog = sample_catalog_asset();
    let timer = &mut catalog.spec.effects[0];
    timer.on_apply.clear();
    timer.duration = EffectDuration::Finite(NonZeroU32::MIN);
    let child = GameplayEffectSpec {
        id: "spawn".into(),
        duration: EffectDuration::Infinite,
        ..timer.clone()
    };
    timer.on_expire = vec![child.id.clone(); 256];
    catalog.spec.effects.push(child);
    catalog
}

#[test]
fn spawned_modifiers_charge_each_attribute_once() {
    let mut catalog = spawned_children();
    let attribute = catalog.spec.attributes.remove(0);
    for i in 0..32 {
        catalog.spec.attributes.push(AttributeSpec {
            id: AttributeId(format!("attr_{i:02}")),
            ..attribute.clone()
        });
    }
    catalog.spec.effects[1].modifiers = vec![
        AttributeModifier {
            attribute_id: catalog.attributes[0].id.clone(),
            op: ModifierOp::Add,
            value: GameplayValue::from_raw(-1),
            priority: 0,
        };
        32
    ];
    let actor = *sample_gameplay_state().actors.keys().next().unwrap();
    let mut state = GameplayState::new(catalog.binding());
    state
        .actors
        .insert(actor, GameplayActor::new(actor, &catalog));
    apply_effect(&catalog, &mut state, actor, actor, &"heal".into()).unwrap();
    for (modifier, attribute) in catalog.spec.effects[1]
        .modifiers
        .iter_mut()
        .zip(&catalog.spec.attributes)
    {
        modifier.attribute_id = attribute.id.clone();
    }
    assert!(matches!(
        check_state_budgets(&state, &catalog, GameplayLimits::MAX),
        Err(GameplayError::LimitExceeded {
            budget: "expiration and periodic mutations",
            actual: 8449,
            ..
        })
    ));
}

#[test]
fn spawned_replacements_only_reserve_strictly_weaker_detaches() {
    let mut catalog = spawned_children();
    let policy = |strength| {
        Some(StackingPolicy::ReplaceStrongest {
            group: "haste".into(),
            strength,
        })
    };
    let child = &mut catalog.spec.effects[1];
    child.stacking = policy(10);
    child.grants = vec![TagId(1); 16];
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    apply_effect(&catalog, &mut state, actor, actor, &"heal".into()).unwrap();
    let mut peer = catalog.effects[1].clone();
    peer.id = "stronger".into();
    catalog.spec.effects.push(peer);
    for strength in [10, 11] {
        catalog.spec.effects[2].stacking = policy(strength);
        check_state_budgets(&state, &catalog, GameplayLimits::MAX).unwrap();
    }
    catalog.spec.effects[2].stacking = policy(9);
    assert!(matches!(
        check_state_budgets(&state, &catalog, GameplayLimits::MAX),
        Err(GameplayError::LimitExceeded {
            budget: "expiration and periodic mutations",
            actual: 8705,
            ..
        })
    ));
}

fn setup() -> (GameplayCatalogAsset, GameplayState, ActorKey, ActorKey) {
    let mut catalog = sample_catalog_asset();
    let state = sample_gameplay_state();
    let keys: Vec<_> = state.actors.keys().copied().collect();
    let spec = &mut catalog.spec.effects[0];
    spec.on_apply.clear();
    spec.duration = EffectDuration::Finite(NonZeroU32::new(3).unwrap());
    spec.stacking = Some(StackingPolicy::RefreshDuration);
    spec.period = Some(NonZeroU32::MIN);
    spec.periodic = vec![AttributeDelta {
        attribute_id: "health".into(),
        amount: GameplayValue::from_int_checked(-1).unwrap(),
    }];
    spec.grants = vec![TagId(2)];
    (catalog, state, keys[0], keys[1])
}

#[test]
fn local_periods_pause_and_expiry_wins_over_same_tick_refresh() {
    let (mut catalog, mut state, a, b) = setup();
    catalog.spec.effects[0].clock = EffectClock::TargetActorLocal;
    let cmd = GameplayCommand::ApplyEffect {
        source: a,
        target: b,
        effect_id: "heal".into(),
    };
    for (tick, health) in [100, 100, 100, 99, 98, 98].into_iter().enumerate() {
        let commands = match tick {
            0 => vec![
                cmd.clone(),
                GameplayCommand::Freeze {
                    actor: b,
                    ticks: TickSpan(2),
                },
            ],
            5 => vec![cmd.clone()],
            _ => vec![],
        };
        let result = step_tick(
            &catalog,
            &mut state,
            &GameplayTickInput {
                sim_tick: SimTick(tick as u64),
                commands,
                ..Default::default()
            },
        )
        .unwrap();
        let actor = &state.actors[&b];
        assert_eq!(
            actor.attributes.current[&"health".into()],
            GameplayValue::from_int_checked(health).unwrap()
        );
        assert_eq!(
            actor.tags.inherited_counts,
            [(TagId(1), 1), (TagId(2), 1)].into()
        );
        if tick <= 2 {
            assert_eq!(
                actor.effects[&EffectInstanceId(1)].next_period_tick,
                Some(2)
            );
        }
        if tick == 5 {
            assert!(matches!(
                result.events[..],
                [
                    GameplayEvent::EffectExpired(_, EffectInstanceId(1)),
                    GameplayEvent::EffectApplied(_, EffectInstanceId(2))
                ]
            ));
        }
    }
}

#[test]
fn global_period_precedes_refresh_and_keeps_its_period_cursor() {
    let (mut catalog, mut state, a, b) = setup();
    catalog.spec.effects[0].stacking = Some(StackingPolicy::Stack {
        max: NonZeroU32::new(2).unwrap(),
        refresh_duration: true,
    });
    let cmd = GameplayCommand::ApplyEffect {
        source: a,
        target: b,
        effect_id: "heal".into(),
    };
    for (tick, health) in [(0, 100), (1, 99), (2, 97)] {
        step_tick(
            &catalog,
            &mut state,
            &GameplayTickInput {
                sim_tick: SimTick(tick),
                commands: vec![
                    cmd.clone(),
                    GameplayCommand::Freeze {
                        actor: b,
                        ticks: TickSpan(1),
                    },
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            state.actors[&b].attributes.base[&"health".into()],
            GameplayValue::from_int_checked(health).unwrap()
        );
    }
    let actor = &state.actors[&b];
    assert_eq!(actor.clock.tick, ActorTick(1));
    assert_eq!(
        actor.attributes.base[&"health".into()],
        GameplayValue::from_int_checked(97).unwrap()
    );
    let effect = &actor.effects[&EffectInstanceId(1)];
    assert_eq!(effect.stacks.get(), 2);
    assert_eq!(effect.expires_at, Some(5));
    assert_eq!(effect.next_period_tick, Some(3));
}

#[test]
fn remove_then_reapply_creates_a_new_instance_in_command_order() {
    let (catalog, mut state, source, target) = setup();
    let effect_id = "heal".into();
    let instance = apply_effect(&catalog, &mut state, source, target, &effect_id)
        .unwrap()
        .unwrap();
    let input = GameplayTickInput {
        commands: vec![
            GameplayCommand::RemoveEffect { target, instance },
            GameplayCommand::ApplyEffect {
                source,
                target,
                effect_id,
            },
        ],
        ..Default::default()
    };
    step_tick(&catalog, &mut state, &input).unwrap();
    assert_eq!(
        state.actors[&target]
            .effects
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [EffectInstanceId(2)]
    );
}

#[test]
fn scope_always_includes_target_and_duplicate_policies_preserve_identity() {
    use StackingPolicy::*;
    for (scope, policy, count) in [
        (StackScope::BySource, RefreshDuration, 2),
        (StackScope::ByTarget, RefreshDuration, 1),
        (StackScope::ByTarget, Independent, 3),
        (StackScope::ByTarget, RejectDuplicate, 1),
        (
            StackScope::ByTarget,
            ReplaceStrongest {
                group: "buff".into(),
                strength: 1,
            },
            1,
        ),
    ] {
        let (mut catalog, mut state, a, b) = setup();
        catalog.spec.effects[0].scope = scope;
        catalog.spec.effects[0].stacking = Some(policy);
        catalog.spec.effects[0].duration = EffectDuration::Infinite;
        for (source, target) in [(a, b), (a, b), (b, b), (a, a)] {
            apply_effect(&catalog, &mut state, source, target, &"heal".into()).unwrap();
        }
        assert_eq!(state.actors[&a].effects.len(), 1);
        assert_eq!(state.actors[&b].effects.len(), count);
        assert!(state.actors[&b].effects.contains_key(&EffectInstanceId(1)));
    }
}

#[test]
fn conflicts_and_instant_reaction_cycles_roll_back_entire_application() {
    let (mut catalog, mut state, a, b) = setup();
    let before = state.clone();
    catalog.spec.effects[0].modifiers.push(AttributeModifier {
        attribute_id: "health".into(),
        op: ModifierOp::Min,
        value: GameplayValue::from_int_checked(101).unwrap(),
        priority: 0,
    });
    assert_eq!(
        apply_effect(&catalog, &mut state, a, b, &"heal".into()),
        Err(GameplayError::InvalidRange)
    );
    assert_eq!(state, before);
    catalog.spec.effects[0].duration = EffectDuration::Instant;
    assert!(matches!(
        apply_effect(&catalog, &mut state, a, b, &"heal".into()),
        Err(GameplayError::InvalidCatalog { .. })
    ));
    catalog = sample_catalog_asset();
    catalog.spec.effects[0].on_expire.push("heal".into());
    catalog.spec.effects[0].on_apply[0].amount = GameplayValue::from_raw(-1);
    assert!(matches!(
        apply_effect(&catalog, &mut state, a, b, &"heal".into()),
        Err(GameplayError::LimitExceeded {
            budget: "reaction depth",
            limit: 8,
            ..
        })
    ));
    assert_eq!(state, before);
}

#[test]
fn simultaneous_expiration_removes_cancelling_modifiers_as_a_set() {
    let (mut catalog, mut state, a, b) = setup();
    let max = GameplayValue::from_raw(i64::MAX);
    catalog.spec.attributes[0].max = max;
    let values = &mut state.actors.get_mut(&b).unwrap().attributes;
    values.base.insert("health".into(), max);
    values.current.clone_from(&values.base);
    let prototype = catalog.spec.effects.remove(0);
    for (name, amount) in [("a", -1), ("b", 1)] {
        let mut effect = prototype.clone();
        effect.id = name.into();
        effect.period = None;
        effect.periodic.clear();
        effect.modifiers.push(AttributeModifier {
            attribute_id: "health".into(),
            op: ModifierOp::Add,
            value: GameplayValue::from_raw(amount),
            priority: 0,
        });
        catalog.spec.effects.push(effect);
        apply_effect(&catalog, &mut state, a, b, &name.into()).unwrap();
    }
    state.sim_tick = SimTick(3);
    let mut out = GameplayTickOutput::default();
    expire(&catalog, &mut state, &mut out).unwrap();
    assert_eq!(out.events.len(), 2);
    assert!(state.actors[&b].tags.grants.is_empty());
    assert_eq!(state.actors[&b].attributes.current[&"health".into()], max);
}

#[test]
fn exclusive_group_replaces_across_ids_and_preserves_ties() {
    let (mut catalog, mut state, a, b) = setup();
    let prototype = catalog.spec.effects.remove(0);
    for (id, strength, tag) in [("haste_1", 10, 1), ("haste_2", 20, 2), ("haste_3", 20, 1)] {
        let mut spec = prototype.clone();
        spec.id = id.into();
        spec.stacking = Some(StackingPolicy::ReplaceStrongest {
            group: "haste".into(),
            strength,
        });
        spec.grants = vec![TagId(tag)];
        spec.modifiers.push(AttributeModifier {
            attribute_id: "health".into(),
            op: ModifierOp::Add,
            value: GameplayValue::from_raw(-i64::from(strength)),
            priority: 0,
        });
        catalog.spec.effects.push(spec);
    }
    apply_effect(&catalog, &mut state, a, b, &"haste_1".into()).unwrap();
    let winner = apply_effect(&catalog, &mut state, b, b, &"haste_2".into())
        .unwrap()
        .unwrap();
    let before = state.clone();
    for id in ["haste_1", "haste_3"] {
        assert_eq!(
            apply_effect(&catalog, &mut state, a, b, &id.into()),
            Ok(Some(winner))
        );
        assert_eq!(state, before);
    }
    let actor = &state.actors[&b];
    assert_eq!(actor.effects.len(), 1);
    assert_eq!(
        actor.tags.grants,
        [((TagId(2), TagSource::Effect(winner)), 1)].into()
    );
    assert_eq!(
        actor.attributes.current[&"health".into()].raw(),
        catalog.attributes[0].default_base.raw() - 20
    );
}

#[test]
fn reserved_sources_and_periodic_overcommit_fail_before_publish() {
    let (mut catalog, mut state, a, b) = setup();
    let spec = &mut catalog.spec.effects[0];
    spec.stacking = Some(StackingPolicy::Independent);
    spec.periodic = vec![spec.periodic[0].clone(); 2048];
    let id = apply_effect(&catalog, &mut state, a, b, &"heal".into())
        .unwrap()
        .unwrap();
    let before = state.clone();
    assert!(matches!(
        apply_effect(&catalog, &mut state, b, a, &"heal".into()),
        Err(GameplayError::LimitExceeded {
            budget: "periodic mutations",
            ..
        })
    ));
    for source in [
        TagSource::Effect(id),
        TagSource::Ability(AttackId {
            source: AttackSource::Local,
            actor: b,
            activation_serial: 1,
        }),
    ] {
        for command in [
            GameplayCommand::Grant {
                actor: b,
                tag: TagId(2),
                source,
            },
            GameplayCommand::Revoke {
                actor: b,
                tag: TagId(2),
                source,
            },
        ] {
            assert_eq!(
                step_tick(
                    &catalog,
                    &mut state,
                    &GameplayTickInput {
                        commands: vec![command],
                        ..Default::default()
                    }
                ),
                Err(GameplayError::ReservedTagSource(source))
            );
            assert_eq!(state, before);
        }
    }
}

#[test]
fn bulk_modifier_changes_share_the_write_budget() {
    let (mut catalog, _, a, _) = setup();
    let attr = catalog.spec.attributes.remove(0);
    for i in 0..GameplayLimits::MAX.max_mutations_per_tick {
        let id = AttributeId(format!("a{i:05}"));
        catalog.spec.attributes.push(AttributeSpec {
            id: id.clone(),
            ..attr.clone()
        });
        catalog.spec.effects[0].modifiers.push(AttributeModifier {
            attribute_id: id,
            op: ModifierOp::Add,
            value: GameplayValue::from_raw(-1),
            priority: 0,
        });
    }
    let mut state = GameplayState::new(catalog.binding());
    state.actors.insert(a, GameplayActor::new(a, &catalog));
    let before = state.clone();
    assert!(matches!(
        apply_effect(&catalog, &mut state, a, a, &"heal".into()),
        Err(GameplayError::LimitExceeded {
            budget: "mutations per tick",
            ..
        })
    ));
    assert_eq!(state, before);
}

#[test]
fn periodic_writes_and_refresh_reuse_the_modifier_index() {
    use std::sync::Arc;
    let (mut catalog, mut state, a, b) = setup();
    catalog.spec.effects[0].modifiers.push(AttributeModifier {
        attribute_id: "health".into(),
        op: ModifierOp::Add,
        value: GameplayValue::from_int_checked(-2).unwrap(),
        priority: 0,
    });
    apply_effect(&catalog, &mut state, a, b, &"heal".into()).unwrap();
    let index = state.actors[&b].attributes.aggregator.clone().unwrap();
    for tick in 0..=1 {
        step_tick(
            &catalog,
            &mut state,
            &GameplayTickInput {
                sim_tick: SimTick(tick),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &index,
            state.actors[&b].attributes.aggregator.as_ref().unwrap()
        ));
    }
    assert_eq!(
        state.actors[&b].attributes.current[&"health".into()],
        GameplayValue::from_int_checked(97).unwrap()
    );
    apply_effect(&catalog, &mut state, a, b, &"heal".into()).unwrap();
    assert!(Arc::ptr_eq(
        &index,
        state.actors[&b].attributes.aggregator.as_ref().unwrap()
    ));
    #[cfg(feature = "rollback")]
    {
        let saved = capture_checkpoint(&state, &catalog).unwrap();
        assert!(saved.state.actors[&b].attributes.aggregator.is_none());
        let bytes = export_portable(&state, &catalog).unwrap();
        let restored = import_portable(&bytes, &catalog).unwrap();
        assert_eq!(
            restored.actors[&b].attributes.aggregator.as_deref(),
            Some(index.as_ref())
        );
        assert_eq!(restored, state);
    }
}

#[test]
fn saturated_modifiers_survive_equal_replacement_and_external_stack_edits() {
    let (mut catalog, mut state, a, b) = setup();
    let value = |n| GameplayValue::from_int_checked(n).unwrap();
    let spec = &mut catalog.spec.effects[0];
    spec.stacking = Some(StackingPolicy::Stack {
        max: NonZeroU32::new(2).unwrap(),
        refresh_duration: false,
    });
    spec.modifiers.push(AttributeModifier {
        attribute_id: "health".into(),
        op: ModifierOp::Add,
        value: value(5),
        priority: 0,
    });
    apply_effect(&catalog, &mut state, a, b, &"heal".into()).unwrap();
    let original = state.clone();
    state.actors.get_mut(&b).unwrap().attributes = AttributeSet::from_catalog(&catalog);
    assert_eq!(original, state);
    #[cfg(feature = "rollback")]
    {
        let mut app = nara_app::App::new();
        app.insert_resource(GameplayRuntime::new(catalog.clone()))
            .unwrap();
        app.insert_resource(original.clone()).unwrap();
        app.add_plugin(GameplayPlugin).unwrap();
        let saved = app.capture_fixed_timeline().unwrap();
        *app.world_mut().unwrap().resource_mut::<GameplayState>() = state.clone();
        app.restore_fixed_timeline(&saved).unwrap();
        let restored = app.world().resource::<GameplayState>();
        assert!(attributes::index_matches(&restored.actors[&b], &catalog));
        assert_eq!(restored, &original);
    }
    for stacks in [1, 2] {
        if stacks == 2 {
            state = original.clone();
            state
                .actors
                .get_mut(&b)
                .unwrap()
                .effects
                .values_mut()
                .next()
                .unwrap()
                .stacks = NonZeroU32::new(stacks).unwrap();
        }
        let lower = |state: &GameplayState| {
            let mut draft = sim::Draft::new(&catalog, state).unwrap();
            draft
                .modify(
                    b,
                    &AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-20),
                    },
                )
                .unwrap();
            assert_eq!(
                draft.state.actors[&b].attributes.current[&"health".into()],
                value(if stacks == 1 { 85 } else { 90 })
            );
            (draft.state, draft.output.events)
        };
        let result = lower(&state);
        #[cfg(feature = "rollback")]
        {
            let saved = capture_checkpoint(&state, &catalog).unwrap();
            assert_eq!(lower(&saved.state), result);
            assert_eq!(
                lower(
                    &import_portable(&export_portable(&state, &catalog).unwrap(), &catalog)
                        .unwrap()
                ),
                result
            );
            capture_checkpoint(&result.0, &catalog).unwrap();
        }
        assert_eq!(result.1.len(), 1);
    }
}

#[test]
fn same_tick_spawn_supports_modify_instant_effect_ability_cost_hit_and_respawn() {
    let mut catalog = sample_catalog_asset();
    let value = |n| GameplayValue::from_int_checked(n).unwrap();
    catalog.spec.abilities[0].costs = vec![AttributeDelta {
        attribute_id: "health".into(),
        amount: value(25),
    }];
    let mut state = sample_gameplay_state();
    let existing = *state.actors.keys().next().unwrap();
    let make_actor = |byte: u8, incarnation: u32| ActorKey {
        entity: GameplayEntityKey::Authored(EntityUuid::try_from_bytes([byte; 16]).unwrap()),
        incarnation,
    };
    let mod_actor = make_actor(10, 1);
    let instant_actor = make_actor(11, 1);
    let ability_actor = make_actor(12, 1);
    let hit_actor = make_actor(13, 1);

    let WindowKind::Hitbox(hitbox) = &catalog.abilities[0].windows[0].kind else {
        panic!("sample strike ability must define a hitbox window");
    };
    let hit_contact = HitContactProjection {
        key: HitKey {
            attack: AttackId {
                source: AttackSource::External,
                actor: existing,
                activation_serial: 1,
            },
            group: hitbox.group,
            pulse: 0,
            target: hit_actor,
        },
        damage: DamageSpec {
            stagger: TickSpan(0),
            target_hitstop: TickSpan(0),
            ..hitbox.damage.clone()
        },
    };

    let output = step_tick(
        &catalog,
        &mut state,
        &GameplayTickInput {
            sim_tick: SimTick(0),
            commands: vec![
                GameplayCommand::Spawn(mod_actor),
                GameplayCommand::Modify {
                    actor: mod_actor,
                    delta: AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-15),
                    },
                },
                GameplayCommand::Spawn(instant_actor),
                GameplayCommand::Modify {
                    actor: instant_actor,
                    delta: AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-20),
                    },
                },
                GameplayCommand::ApplyEffect {
                    source: instant_actor,
                    target: instant_actor,
                    effect_id: "heal".into(),
                },
                GameplayCommand::Spawn(ability_actor),
                GameplayCommand::Transition(TransitionRequest {
                    actor: ability_actor,
                    ability_id: "strike".into(),
                    input_token: None,
                }),
                GameplayCommand::Spawn(hit_actor),
                // Same-tick despawn + respawn + modify on the same ActorKey.
                GameplayCommand::Despawn(existing),
                GameplayCommand::Spawn(existing),
                GameplayCommand::Modify {
                    actor: existing,
                    delta: AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-30),
                    },
                },
            ],
            combat: CombatFrame {
                contacts: vec![hit_contact],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();

    for (actor, expected_health) in [
        (mod_actor, 85),
        (instant_actor, 85),
        (ability_actor, 75),
        (hit_actor, 90),
        (existing, 70),
    ] {
        let entry = &state.actors[&actor];
        assert!(attributes::index_matches(entry, &catalog));
        assert_eq!(
            entry.attributes.base[&"health".into()],
            value(expected_health)
        );
        assert_eq!(
            entry.attributes.current[&"health".into()],
            value(expected_health)
        );
    }
    assert!(state.actors[&ability_actor].combat.active_attack.is_some());
    assert!(output.events.iter().any(|event| matches!(
        event,
        GameplayEvent::Transition {
            actor,
            outcome: TransitionOutcome::Started(_),
        } if *actor == ability_actor
    )));
    assert_eq!(output.hits.hits.len(), 1);
    assert_eq!(output.hits.hits[0].key.target, hit_actor);
}

#[test]
fn same_tick_spawn_and_modify_matches_rollback_checkpoint_and_portable_roundtrip() {
    let catalog = sample_catalog_asset();
    let value = |n| GameplayValue::from_int_checked(n).unwrap();
    let mut state = GameplayState::new(catalog.binding());
    let spawned = ActorKey {
        entity: GameplayEntityKey::Authored(EntityUuid::try_from_bytes([42; 16]).unwrap()),
        incarnation: 1,
    };
    let idle_spawned = ActorKey {
        entity: GameplayEntityKey::Authored(EntityUuid::try_from_bytes([43; 16]).unwrap()),
        incarnation: 1,
    };

    step_tick(
        &catalog,
        &mut state,
        &GameplayTickInput {
            sim_tick: SimTick(0),
            commands: vec![
                GameplayCommand::Spawn(spawned),
                GameplayCommand::Modify {
                    actor: spawned,
                    delta: AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-25),
                    },
                },
                GameplayCommand::ApplyEffect {
                    source: spawned,
                    target: spawned,
                    effect_id: "heal".into(),
                },
                GameplayCommand::Spawn(idle_spawned),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    for key in [spawned, idle_spawned] {
        assert!(state.actors[&key].attributes.aggregator.is_some());
        assert!(attributes::index_matches(&state.actors[&key], &catalog));
    }
    assert_eq!(
        state.actors[&spawned].attributes.current[&"health".into()],
        value(80)
    );

    #[cfg(feature = "rollback")]
    {
        let checkpoint = capture_checkpoint(&state, &catalog).unwrap();
        for key in [spawned, idle_spawned] {
            assert!(
                checkpoint.state.actors[&key]
                    .attributes
                    .aggregator
                    .is_none()
            );
        }
        assert_eq!(checkpoint.state, state);

        let bytes = export_portable(&state, &catalog).unwrap();
        let mut portable = import_portable(&bytes, &catalog).unwrap();
        assert_eq!(portable, state);
        for key in [spawned, idle_spawned] {
            assert!(portable.actors[&key].attributes.aggregator.is_some());
            assert!(attributes::index_matches(&portable.actors[&key], &catalog));
        }

        let snap = capture_snapshot(&state, &catalog).unwrap();
        let restored_snap = restore_snapshot(&snap, &catalog).unwrap();
        for key in [spawned, idle_spawned] {
            assert!(attributes::index_matches(
                &restored_snap.actors[&key],
                &catalog
            ));
        }

        let mut app = nara_app::App::new();
        app.insert_resource(GameplayRuntime::new(catalog.clone()))
            .unwrap()
            .insert_resource(state.clone())
            .unwrap()
            .add_plugin(GameplayPlugin)
            .unwrap();
        let saved = app.capture_fixed_timeline().unwrap();
        // Fast-path restore when live matches saved keeps live indices intact.
        app.restore_fixed_timeline(&saved).unwrap();
        for key in [spawned, idle_spawned] {
            assert!(attributes::index_matches(
                &app.world().resource::<GameplayState>().actors[&key],
                &catalog
            ));
        }
        // Diverged restore rebuilds indices cleanly.
        app.insert_resource(GameplayState::new(catalog.binding()))
            .unwrap();
        app.restore_fixed_timeline(&saved).unwrap();
        let mut restored_app = app.world().resource::<GameplayState>().clone();
        assert_eq!(restored_app, state);
        for key in [spawned, idle_spawned] {
            assert!(attributes::index_matches(
                &restored_app.actors[&key],
                &catalog
            ));
        }

        let next_tick = GameplayTickInput {
            sim_tick: SimTick(1),
            commands: vec![
                GameplayCommand::Modify {
                    actor: spawned,
                    delta: AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-10),
                    },
                },
                GameplayCommand::Modify {
                    actor: idle_spawned,
                    delta: AttributeDelta {
                        attribute_id: "health".into(),
                        amount: value(-5),
                    },
                },
            ],
            ..Default::default()
        };
        let expected_out = step_tick(&catalog, &mut state, &next_tick).unwrap();
        for branch in [&mut portable, &mut restored_app] {
            assert_eq!(
                step_tick(&catalog, branch, &next_tick).unwrap(),
                expected_out
            );
            assert_eq!(*branch, state);
        }
    }
}
