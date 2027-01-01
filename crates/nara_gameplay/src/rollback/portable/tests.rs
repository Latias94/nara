use super::*;
use fixture::*;

fn reject(state: &GameplayState, catalog: &GameplayCatalogAsset) {
    assert_eq!(
        capture_checkpoint(state, catalog),
        Err(GameplayError::InvalidState)
    );
    // Exercise the reader independently of export's admission gate.
    let mut bytes = BoundedByteWriter::new(LIMIT.max_cooked_bytes);
    Encoder::new(Some(&mut bytes)).encode(state).unwrap();
    assert_eq!(
        import_portable(&bytes.into_bytes(), catalog),
        Err(GameplayError::InvalidState)
    );
    assert_eq!(
        export_portable(state, catalog),
        Err(GameplayError::InvalidState)
    );
}

// Forge a second instance with a valid, distinct serial in both projections.
fn duplicate_effect(
    catalog: &GameplayCatalogAsset,
    same_source: bool,
) -> (GameplayState, GameplaySnapshot) {
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let id = effects::apply_effect(catalog, &mut state, actor, actor, &"heal".into())
        .unwrap()
        .unwrap();
    let mut saved = capture_snapshot(&state, catalog).unwrap();
    let mut extra = state.actors[&actor].effects[&id].clone();
    extra.instance_id = state.next_effect_instance;
    if !same_source {
        extra.source = *state.actors.keys().next_back().unwrap();
    }
    let mut record = saved.records[0].effects[0].clone();
    record.instance_id = extra.instance_id.0;
    record.source = extra.source.into();
    saved.records[0].effects.push(record);
    saved.next_effect_instance += 1;
    state.next_effect_instance.0 += 1;
    state
        .actors
        .get_mut(&actor)
        .unwrap()
        .effects
        .insert(extra.instance_id, extra);
    (state, saved)
}

#[test]
fn both_readers_enforce_per_target_stack_keys_and_allow_independent_instances() {
    for policy in [
        StackingPolicy::RejectDuplicate,
        StackingPolicy::RefreshDuration,
        StackingPolicy::Stack {
            max: NonZeroU32::new(2).unwrap(),
            refresh_duration: true,
        },
        StackingPolicy::Independent,
    ] {
        for scope in [StackScope::ByTarget, StackScope::BySource] {
            let mut catalog = sample_catalog_asset();
            let spec = &mut catalog.spec.effects[0];
            spec.duration = EffectDuration::Infinite;
            spec.scope = scope;
            spec.stacking = Some(policy.clone());
            for same_source in [true, false] {
                let (state, saved) = duplicate_effect(&catalog, same_source);
                if policy == StackingPolicy::Independent
                    || (scope == StackScope::BySource && !same_source)
                {
                    let bytes = export_portable(&state, &catalog).unwrap();
                    assert_eq!(import_portable(&bytes, &catalog).unwrap(), state);
                    let restored = restore_snapshot(&saved, &catalog).unwrap();
                    assert_eq!(capture_snapshot(&restored, &catalog).unwrap(), saved);
                } else {
                    reject(&state, &catalog);
                    assert_eq!(
                        restore_snapshot(&saved, &catalog),
                        Err(GameplayError::InvalidState)
                    );
                }
            }
        }
    }
}

#[test]
fn both_readers_reject_overcommitted_expiration_before_rebuilding_state() {
    let mut catalog = sample_catalog_asset();
    let leaf = GameplayEffectSpec {
        id: "leaf".into(),
        ..catalog.spec.effects[0].clone()
    };
    catalog.spec.effects.push(leaf);
    let spec = &mut catalog.spec.effects[0];
    spec.duration = EffectDuration::Finite(NonZeroU32::MIN);
    spec.on_expire = vec!["leaf".into(); 2048];
    let (state, saved) = duplicate_effect(&catalog, true);
    let mut bytes = BoundedByteWriter::new(LIMIT.max_cooked_bytes);
    Encoder::new(Some(&mut bytes)).encode(&state).unwrap();
    for result in [
        import_portable(&bytes.into_bytes(), &catalog),
        restore_snapshot(&saved, &catalog),
    ] {
        assert!(matches!(
            result,
            Err(GameplayError::LimitExceeded {
                budget: "expiration and periodic mutations",
                actual: 8194,
                ..
            })
        ));
    }
}

#[test]
fn grants_are_an_exact_multiset_and_periods_preserve_phase() {
    let mut catalog = sample_catalog_asset();
    let spec = &mut catalog.spec.effects[0];
    spec.duration = EffectDuration::Finite(NonZeroU32::new(5).unwrap());
    spec.grants = vec![TagId(2), TagId(2)];
    spec.period = NonZeroU32::new(3);
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let id = effects::apply_effect(&catalog, &mut state, actor, actor, &"heal".into())
        .unwrap()
        .unwrap();
    let saved = capture_snapshot(&state, &catalog).unwrap();
    for mode in 0..4 {
        let mut bad = state.clone();
        let mut nsav = saved.clone();
        let record = &mut nsav.records[0];
        let a = bad.actors.get_mut(&actor).unwrap();
        match mode {
            0 => {
                a.tags.grants.clear();
                record.grants.clear();
            }
            1 => {
                a.tags.grants.insert((TagId(1), TagSource::Effect(id)), 1);
                record.grants.insert(
                    0,
                    SavedGrant {
                        tag: 1,
                        source: SavedSource::Effect(id.0),
                        count: 1,
                    },
                );
            }
            2 => {
                *a.tags.grants.values_mut().next().unwrap() = 1;
                record.grants[0].count = 1;
            }
            _ => {
                a.effects.get_mut(&id).unwrap().next_period_tick = Some(2);
                record.effects[0].until_period = Some(2);
            }
        }
        reject(&bad, &catalog);
        assert_eq!(
            restore_snapshot(&nsav, &catalog),
            Err(GameplayError::InvalidState)
        );
    }
    let portable = import_portable(&export_portable(&state, &catalog).unwrap(), &catalog).unwrap();
    assert_eq!(portable, state);
    let fresh = restore_snapshot(&saved, &catalog).unwrap();
    assert_eq!(fresh.revision, 0);
    assert_eq!(fresh.actors[&actor].revision, 0);
    assert_eq!(capture_snapshot(&fresh, &catalog).unwrap(), saved);
    for mut restored in [fresh, portable] {
        assert_eq!(restored.actors[&actor].tags, state.actors[&actor].tags);
        for t in 0..=5 {
            step_tick(
                &catalog,
                &mut restored,
                &GameplayTickInput {
                    sim_tick: SimTick(t),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        assert_eq!(
            restored.actors[&actor].tags,
            GameplayTagContainer::default()
        );
    }
}

#[test]
fn malformed_intent_order_pending_branch_windows_and_ownership_fail_closed() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let target = *state.actors.keys().next_back().unwrap();
    let seat = InputSeatId::PRIMARY;
    step_tick(
        &catalog,
        &mut state,
        &GameplayTickInput {
            input: GameplayInputFrame {
                seat_bindings: vec![(seat, actor)],
                edges: vec![
                    GameplayInputEdge {
                        seat,
                        action_id: "attack".into(),
                        phase: GameplayInputPhase::Started,
                        value: GameplayValue::ONE
                    };
                    2
                ],
                ..Default::default()
            },
            commands: vec![GameplayCommand::Transition(TransitionRequest {
                actor,
                ability_id: "strike".into(),
                input_token: None,
            })],
            ..Default::default()
        },
    )
    .unwrap();
    let active = state.actors[&actor]
        .combat
        .active_attack
        .as_ref()
        .unwrap()
        .id;
    for ordinal in 0..2 {
        state.pending_settled_effects.push(PendingSettledEffect {
            sim_tick: SimTick(0),
            actor,
            ordinal,
            effect_id: "x".into(),
            payload: vec![],
        });
    }
    export_portable(&state, &catalog).unwrap();
    for case in 0..9 {
        let mut bad = state.clone();
        let combat = &mut bad.actors.get_mut(&actor).unwrap().combat;
        match case {
            0 => bad.input.next_token = InputToken(1),
            1 => bad.input.seats.get_mut(&seat).unwrap().swap(0, 1),
            2 => {
                bad.input.seat_bindings.insert(seat, target);
            }
            3 => {
                let other = InputSeatId::new(2);
                bad.input.seat_bindings.insert(other, actor);
                bad.input
                    .seats
                    .insert(other, bad.input.seats[&seat].clone());
            }
            4 => bad.pending_settled_effects[1].sim_tick = bad.sim_tick,
            5 => bad.pending_settled_effects.swap(0, 1),
            6 => combat.activation_serial += 1,
            7 => {
                combat
                    .active_attack
                    .as_mut()
                    .unwrap()
                    .active_windows
                    .insert("swing".into());
            }
            _ => {
                combat.consumed_hits.insert(HitKey {
                    attack: AttackId {
                        actor: target,
                        ..active
                    },
                    group: HitGroupId(1),
                    pulse: 0,
                    target: actor,
                });
            }
        }
        reject(&bad, &catalog);
    }
}

#[test]
fn maximum_tag_catalog_is_sparse_and_state_record_limit_is_symmetric() {
    let mut catalog = sample_catalog_asset();
    catalog.spec.tags =
        tags::materialize_tags(&(0..65535).map(|n| format!("t{n}")).collect::<Vec<_>>()).unwrap();
    catalog.spec.abilities.clear();
    catalog.spec.effects.clear();
    catalog.spec.interactables.clear();
    let catalog = decode_cooked(&encode_cooked(catalog.spec()).unwrap()).unwrap();
    let mut state = GameplayState::new(catalog.binding());
    let seed = *sample_gameplay_state().actors.keys().next().unwrap();
    for n in [64, 65, 8192] {
        let commands = (state.actors.len()..n)
            .map(|i| {
                GameplayCommand::Spawn(ActorKey {
                    incarnation: i as u32,
                    ..seed
                })
            })
            .collect();
        let input = GameplayTickInput {
            sim_tick: state.sim_tick,
            commands,
            ..Default::default()
        };
        step_tick(&catalog, &mut state, &input).unwrap();
        assert!(
            state
                .actors
                .values()
                .all(|a| a.tags.inherited_counts.is_empty())
        );
        assert_eq!(
            import_portable(&export_portable(&state, &catalog).unwrap(), &catalog).unwrap(),
            state
        );
        assert_eq!(
            restore_snapshot(&capture_snapshot(&state, &catalog).unwrap(), &catalog)
                .unwrap()
                .actors
                .len(),
            n
        );
    }
    let fill = LIMIT.max_records - state.actors.len() * 2;
    let grant = |i| GameplayCommand::Grant {
        actor: seed,
        tag: TagId(1),
        source: TagSource::External(i as u64),
    };
    for i in (0..fill).step_by(8192) {
        let input = GameplayTickInput {
            sim_tick: state.sim_tick,
            commands: (i..(i + 8192).min(fill)).map(grant).collect(),
            ..Default::default()
        };
        step_tick(&catalog, &mut state, &input).unwrap();
    }
    let bytes = export_portable(&state, &catalog).unwrap();
    assert_eq!(import_portable(&bytes, &catalog).unwrap(), state);
    let snapshot = capture_snapshot(&state, &catalog).unwrap();
    assert_eq!(
        restore_snapshot(&snapshot, &catalog).unwrap().actors[&seed].tags,
        state.actors[&seed].tags
    );
    let input = GameplayTickInput {
        sim_tick: state.sim_tick,
        commands: vec![grant(fill)],
        ..Default::default()
    };
    assert!(matches!(
        step_tick(&catalog, &mut state, &input),
        Err(GameplayError::LimitExceeded { actual: 65537, .. })
    ));
    assert_eq!(bytes, export_portable(&state, &catalog).unwrap());
}
