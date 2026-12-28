use super::*;
use fixture::*;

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
        assert_eq!(actor.tags.inherited_counts, [0, 1, 1]);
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
                strength: GameplayValue::ONE,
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
