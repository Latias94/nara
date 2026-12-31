#![forbid(unsafe_code)]
use nara_gameplay::{fixture::*, *};

fn attack(actor: ActorKey) -> AttackId {
    AttackId {
        source: AttackSource::External,
        actor,
        activation_serial: 1,
    }
}
fn request(actor: ActorKey) -> TransitionRequest {
    TransitionRequest {
        actor,
        ability_id: "strike".into(),
        input_token: None,
    }
}
fn fighters(state: &GameplayState) -> (ActorKey, ActorKey) {
    let mut actors = state.actors.keys().copied();
    (actors.next().unwrap(), actors.next().unwrap())
}
fn contact(source: ActorKey, target: ActorKey) -> HitContactProjection {
    let WindowKind::Hitbox(h) = &sample_catalog_spec().abilities[0].windows[0].kind else {
        panic!()
    };
    HitContactProjection {
        key: HitKey {
            attack: attack(source),
            group: h.group,
            pulse: 0,
            target,
        },
        damage: h.damage.clone(),
    }
}

#[test]
fn duration_is_exit_only_and_partitioning_does_not_change_events() {
    let (actor, _) = fighters(&sample_gameplay_state());
    let mut ability = sample_catalog_spec().abilities.remove(0);
    ability.windows[0].start = ActionTick(0);
    ability.windows[0].end = ActionTick(1);
    let mut second = ability.windows[0].clone();
    second.id = "late".into();
    second.start = ActionTick(1);
    second.end = ability.duration;
    ability.windows.insert(0, second);
    let mut a = ActiveAttack {
        id: attack(actor),
        ability_id: ability.id.clone(),
        cursor: ActionTick(0),
        active_windows: Default::default(),
    };
    let mut b = a.clone();
    assert!(
        combat::advance(&ability, &mut a, TickSpan(0))
            .unwrap()
            .is_empty()
    );
    assert_eq!(a, b);
    let all = combat::advance(&ability, &mut a, TickSpan(20)).unwrap();
    let singles: Vec<_> = (0..20)
        .flat_map(|_| combat::advance(&ability, &mut b, TickSpan(1)).unwrap())
        .collect();
    assert_eq!(a, b);
    assert_eq!(all, singles);
    assert!(matches!(
        all[2..6],
        [
            GameplayEvent::WindowExited(..),
            GameplayEvent::WindowEntered(..),
            GameplayEvent::Point(..),
            GameplayEvent::WindowSample(..)
        ]
    ));
    assert!(matches!(all.last(), Some(GameplayEvent::WindowExited(..))));
    assert_eq!(a.cursor, ability.duration);
    assert!(a.active_windows.is_empty());
    ability.events[0].tick = ability.duration;
    assert_eq!(
        combat::advance(&ability, &mut b, TickSpan(1)),
        Err(GameplayError::InvalidRange)
    );
}

#[test]
fn overlapping_hitstop_uses_max_and_the_final_frozen_tick_still_pauses() {
    let mut clock = ActorClock {
        remaining: TickSpan(2),
        pending_freeze: TickSpan(1),
        ..Default::default()
    };
    assert_eq!(
        actor_clock::advance_clock(&mut clock),
        Ok(ActorStep::Frozen)
    );
    assert_eq!(clock.remaining, TickSpan(1));
    clock.pending_freeze = TickSpan(3);
    for _ in 0..3 {
        assert_eq!(
            actor_clock::advance_clock(&mut clock),
            Ok(ActorStep::Frozen)
        );
        assert_eq!(clock.tick, ActorTick(0));
    }
    assert_eq!(
        actor_clock::advance_clock(&mut clock),
        Ok(ActorStep::Advance)
    );
    clock.tick = ActorTick(u64::MAX);
    assert_eq!(
        actor_clock::advance_clock(&mut clock),
        Err(GameplayError::Overflow)
    );
}

#[test]
fn sampled_trades_are_permutation_invariant_and_defenses_do_not_spend_rejected_keys() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let mut frame = CombatFrame {
        contacts: vec![contact(b, a), contact(a, b), contact(a, b)],
        ..Default::default()
    };
    for c in &mut frame.contacts {
        c.damage.amount = GameplayValue::from_int_checked(100).unwrap();
    }
    let trades = combat::sample_hits(&catalog, &state, &frame).unwrap();
    frame.contacts.reverse();
    assert_eq!(
        trades,
        combat::sample_hits(&catalog, &state, &frame).unwrap()
    );
    assert_eq!(trades.hits.len(), 2);
    let mut branch = state.clone();
    combat::resolve_hits(
        &catalog,
        &mut branch,
        &trades,
        &mut GameplayTickOutput::default(),
    )
    .unwrap();
    for actor in branch.actors.values() {
        assert_eq!(
            actor.attributes.current[&"health".into()],
            GameplayValue::ZERO
        );
    }
    state.actors.get_mut(&b).unwrap().combat.invuln = true;
    let one = combat::sample_hits(&catalog, &state, &frame).unwrap();
    assert_eq!(one.hits.len(), 1);
    let mut output = GameplayTickOutput::default();
    combat::resolve_hits(&catalog, &mut state, &one, &mut output).unwrap();
    let defense = &mut state.actors.get_mut(&b).unwrap().combat;
    defense.invuln = false;
    defense.super_armor = true;
    let remaining = combat::sample_hits(&catalog, &state, &frame).unwrap();
    assert_eq!(remaining.hits.len(), 1);
    assert_eq!(remaining.hits[0].stagger, TickSpan(0));
    combat::resolve_hits(&catalog, &mut state, &remaining, &mut output).unwrap();
    assert!(
        combat::sample_hits(&catalog, &state, &frame)
            .unwrap()
            .hits
            .is_empty()
    );
}

#[test]
fn timeline_hitboxes_dedup_sweeps_pause_then_pulse_and_retire() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let mut frame = GameplayTickInput {
        commands: vec![
            GameplayCommand::Transition(request(a)),
            GameplayCommand::Transition(request(a)),
        ],
        ..Default::default()
    };
    let first = step_tick(&catalog, &mut state, &frame).unwrap();
    assert!(matches!(
        first.events[1],
        GameplayEvent::Transition {
            outcome: TransitionOutcome::Rejected,
            ..
        }
    ));
    frame.commands.clear();
    frame.combat.hurtboxes.push(HurtboxProjection {
        actor: b,
        shape: catalog.interactables[0].volume,
        mask: CollisionMask::ALL,
    });
    let mut pulses = Vec::new();
    for tick in 1..=7 {
        frame.sim_tick = SimTick(tick);
        frame.combat.contacts.clear();
        if tick == 1 || tick == 2 {
            let mut c = contact(a, b);
            c.key.attack = state.actors[&a].combat.active_attack.as_ref().unwrap().id;
            c.key.pulse = (tick - 1) as u32;
            frame.combat.contacts.push(c);
        }
        let result = step_tick(&catalog, &mut state, &frame).unwrap();
        if tick == 1 {
            assert_eq!(result.presentation.len(), 1);
        }
        if tick == 2 {
            assert_eq!(state.actors[&a].clock.tick, ActorTick(2));
        }
        for hit in result.hits.hits {
            pulses.push((tick, hit.key.pulse));
        }
    }
    assert_eq!(pulses, [(1, 0), (4, 1)]);
    assert!(state.actors[&a].combat.consumed_hits.is_empty());
    assert!(state.actors[&a].combat.active_attack.is_none());
    assert_eq!(
        state.actors[&b].attributes.current[&"health".into()],
        GameplayValue::from_int_checked(80).unwrap()
    );
}

#[test]
fn stale_plans_and_late_invalid_geometry_never_publish() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let input = GameplayTickInput::default();
    let plan = plan_tick(&catalog, &state, &input).unwrap();
    let transition = combat::plan_transition(&catalog, &state, &request(a)).unwrap();
    combat::commit_transition(&catalog, &mut state, transition.clone()).unwrap();
    let before = state.clone();
    assert_eq!(
        combat::commit_transition(&catalog, &mut state, transition),
        Err(GameplayError::StaleRevision)
    );
    assert_eq!(
        commit_tick(&mut state, plan),
        Err(GameplayError::StaleRevision)
    );
    let mut bad = input;
    bad.combat.hurtboxes.push(HurtboxProjection {
        actor: b,
        shape: HitShape::ThreeD(HitShape3d::Sphere {
            center: Position3::default(),
            radius: SpatialUnits::new(-1).unwrap(),
        }),
        mask: CollisionMask::ALL,
    });
    assert_eq!(
        step_tick(&catalog, &mut state, &bad),
        Err(GameplayError::InvalidGeometry)
    );
    assert_eq!(state, before);
}

#[test]
fn touching_3d_boxes_and_spheres_respect_masks_and_incarnations() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let sphere = HitShape::ThreeD(HitShape3d::Sphere {
        center: Position3::default(),
        radius: SpatialUnits::new(2).unwrap(),
    });
    let cube = HitShape::ThreeD(HitShape3d::Aabb {
        min: Position3::new(2, -1, -1).unwrap(),
        max: Position3::new(4, 1, 1).unwrap(),
    });
    let mut frame = CombatFrame {
        hitboxes: vec![HitboxProjection {
            attack: attack(a),
            group: HitGroupId(1),
            pulse: 0,
            shape: sphere,
            mask: CollisionMask(1),
            damage: contact(a, b).damage,
        }],
        hurtboxes: vec![HurtboxProjection {
            actor: b,
            shape: cube,
            mask: CollisionMask(2),
        }],
        ..Default::default()
    };
    assert!(
        combat::sample_hits(&catalog, &state, &frame)
            .unwrap()
            .hits
            .is_empty()
    );
    frame.hurtboxes[0].mask = CollisionMask(1);
    let batch = combat::sample_hits(&catalog, &state, &frame).unwrap();
    assert_eq!(batch.hits.len(), 1);
    combat::resolve_hits(
        &catalog,
        &mut state,
        &batch,
        &mut GameplayTickOutput::default(),
    )
    .unwrap();
    let respawn = ActorKey {
        incarnation: 2,
        ..b
    };
    state
        .actors
        .insert(respawn, GameplayActor::new(respawn, &catalog));
    frame.hurtboxes[0].actor = respawn;
    assert_eq!(
        combat::sample_hits(&catalog, &state, &frame)
            .unwrap()
            .hits
            .len(),
        1
    );
}

#[test]
fn simultaneous_transitions_use_one_branch_revision() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    state.revision = u64::MAX - 1;
    let input = GameplayTickInput {
        commands: vec![
            GameplayCommand::Transition(request(a)),
            GameplayCommand::Transition(request(b)),
        ],
        ..Default::default()
    };
    let result = step_tick(&catalog, &mut state, &input).unwrap();
    assert_eq!(state.revision, u64::MAX);
    assert_eq!(result.events.len(), 2);
    assert!(
        state
            .actors
            .values()
            .all(|a| a.combat.activation_serial == 1)
    );
    let before = state.clone();
    assert_eq!(
        step_tick(
            &catalog,
            &mut state,
            &GameplayTickInput {
                sim_tick: SimTick(1),
                ..Default::default()
            }
        ),
        Err(GameplayError::Overflow)
    );
    assert_eq!(state, before);
}

#[test]
fn reaction_budget_rejects_after_sampling_without_committing_damage_or_freeze() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let mut hit = contact(a, b);
    hit.damage.effects = vec!["heal".into(); 4096];
    let mut input = GameplayTickInput::default();
    input.combat.contacts.push(hit);
    let before = state.clone();
    assert!(matches!(
        step_tick(&catalog, &mut state, &input),
        Err(GameplayError::LimitExceeded {
            budget: "mutations per tick",
            ..
        })
    ));
    assert_eq!(state, before);
    input.combat.contacts[0].damage.effects.truncate(1);
    let result = step_tick(&catalog, &mut state, &input).unwrap();
    assert_eq!(result.hits.hits.len(), 1);
    assert_eq!(
        state.actors[&b].attributes.current[&"health".into()],
        GameplayValue::from_int_checked(95).unwrap()
    );
    assert_eq!(state.actors[&a].clock.pending_freeze, TickSpan(1));
}

#[test]
fn projected_sweeps_retire_without_reusing_a_local_activation() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let frame = CombatFrame {
        contacts: vec![contact(a, b)],
        ..Default::default()
    };
    let clock = &mut state.actors.get_mut(&a).unwrap().clock;
    clock.pending_freeze = TickSpan(1);
    assert_eq!(
        actor_clock::advance_clock(clock).unwrap(),
        ActorStep::Frozen
    );
    assert!(
        combat::sample_with_frozen(&catalog, &state, &frame, &[a].into())
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(
        actor_clock::advance_clock(&mut state.actors.get_mut(&a).unwrap().clock).unwrap(),
        ActorStep::Advance
    );
    let batch = combat::sample_hits(&catalog, &state, &frame).unwrap();
    combat::resolve_hits(
        &catalog,
        &mut state,
        &batch,
        &mut GameplayTickOutput::default(),
    )
    .unwrap();
    let mut retired = state.clone();
    combat::retire_sweeps_through(&mut retired, attack(a)).unwrap();
    assert!(retired.actors[&a].combat.consumed_hits.is_empty());
    assert_eq!(
        combat::sample_hits(&catalog, &retired, &frame),
        Err(GameplayError::StaleRevision)
    );
    for mut branch in [state, retired] {
        let plan = combat::plan_transition(&catalog, &branch, &request(a)).unwrap();
        combat::commit_transition(&catalog, &mut branch, plan).unwrap();
        assert_eq!(branch.actors[&a].combat.activation_serial, 1);
        assert_eq!(
            branch.actors[&a].combat.consumed_hits.is_empty(),
            branch.actors[&a].combat.retired_external_through.is_some()
        );
    }
}

#[test]
fn sweep_limits_overlap_work_and_shares_reaction_payloads() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    let shape = catalog.interactables[0].volume;
    let mut damage = contact(a, b).damage;
    damage.effects.push("heal".into());
    let hit = HitboxProjection {
        attack: attack(a),
        group: HitGroupId(1),
        pulse: 0,
        shape,
        mask: CollisionMask::ALL,
        damage,
    };
    let hurt = HurtboxProjection {
        actor: b,
        shape,
        mask: CollisionMask::ALL,
    };
    let mut frame = CombatFrame {
        hitboxes: vec![hit; 513],
        hurtboxes: vec![hurt; 513],
        ..Default::default()
    };
    assert!(matches!(
        combat::sample_hits(&catalog, &state, &frame),
        Err(GameplayError::LimitExceeded {
            budget: "collision pairs",
            ..
        })
    ));
    for h in &mut frame.hurtboxes {
        h.shape = h
            .shape
            .translated(Position3::new(4096, 0, 0).unwrap())
            .unwrap();
    }
    assert!(
        combat::sample_hits(&catalog, &state, &frame)
            .unwrap()
            .hits
            .is_empty()
    );
    frame.hurtboxes = vec![hurt];
    frame.hitboxes.truncate(2);
    frame.hitboxes[1].pulse = 1;
    let batch = combat::sample_hits(&catalog, &state, &frame).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &batch.hits[0].effects,
        &batch.hits[1].effects
    ));
    let mut out = GameplayTickOutput::default();
    combat::resolve_hits(&catalog, &mut state, &batch, &mut out).unwrap();
    let GameplayEvent::Hit(hit) = &out.events[1] else {
        panic!()
    };
    assert!(std::sync::Arc::ptr_eq(
        &hit.effects,
        &out.hits.hits[0].effects
    ));
}

#[test]
fn invulnerable_external_sweep_cannot_claim_local_activation() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let (a, b) = fighters(&state);
    state.actors.get_mut(&b).unwrap().combat.invuln = true;
    let frame = CombatFrame {
        contacts: vec![contact(a, b)],
        ..Default::default()
    };
    assert!(
        combat::sample_hits(&catalog, &state, &frame)
            .unwrap()
            .hits
            .is_empty()
    );
    state.actors.get_mut(&b).unwrap().combat.invuln = false;
    let plan = combat::plan_transition(&catalog, &state, &request(a)).unwrap();
    let TransitionOutcome::Started(local) =
        combat::commit_transition(&catalog, &mut state, plan).unwrap()
    else {
        panic!()
    };
    assert_eq!(local.activation_serial, attack(a).activation_serial);
    assert_ne!(local, attack(a));
    let mut both = frame.clone();
    both.contacts.push(frame.contacts[0].clone());
    both.contacts[1].key.attack = local;
    let hits = combat::sample_hits(&catalog, &state, &both).unwrap();
    assert_eq!(hits.hits.len(), 2);
    combat::resolve_hits(
        &catalog,
        &mut state,
        &hits,
        &mut GameplayTickOutput::default(),
    )
    .unwrap();
    combat::retire_sweeps_through(&mut state, attack(a)).unwrap();
    assert_eq!(
        state.actors[&a]
            .combat
            .consumed_hits
            .first()
            .unwrap()
            .attack,
        local
    );
}
