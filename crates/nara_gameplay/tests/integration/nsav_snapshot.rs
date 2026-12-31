#![cfg(feature = "rollback")]
use nara_gameplay::{fixture::*, *};
use nara_reflect::Schema;
use nara_save::{MemorySaveBackend, SaveStore, decode_typed_snapshot};

#[derive(Clone, Debug, PartialEq, Eq, Schema)]
#[schema(crate = "nara_reflect", id = "game.RelaySave", version = 1)]
struct RelaySave {
    gameplay: GameplaySnapshot,
}

#[test]
fn nsav_round_trip_preserves_durable_progress_on_a_fresh_branch() {
    let mut state = sample_gameplay_state();
    state.sim_tick = SimTick(52);
    state.revision = 11;
    let actor = state.actors.values_mut().next().unwrap();
    actor.clock.tick = ActorTick(42);
    actor.coyote.consumed = true;
    actor.coyote.last_grounded = Some(ActorTick(40));
    actor
        .attributes
        .base
        .insert("health".into(), GameplayValue::ONE);
    actor
        .tags
        .grants
        .insert((TagId(2), TagSource::Actor(actor.key)), 2);
    let attack = AttackId {
        source: AttackSource::Local,
        actor: actor.key,
        activation_serial: 8,
    };
    actor
        .tags
        .grants
        .insert((TagId(1), TagSource::Ability(attack)), 1);
    actor.tags.inherited_counts = [(TagId(1), 3), (TagId(2), 2)].into();
    actor.attributes.current.clone_from(&actor.attributes.base);
    actor.combat.activation_serial = 8;
    actor.combat.active_attack = Some(ActiveAttack {
        id: attack,
        ability_id: "strike".into(),
        cursor: ActionTick(2),
        active_windows: ["swing".into()].into(),
    });
    actor.combat.consumed_hits.insert(HitKey {
        attack,
        group: HitGroupId(2),
        pulse: 4,
        target: actor.key,
    });
    state.pending_settled_effects.push(PendingSettledEffect {
        sim_tick: SimTick(48),
        actor: actor.key,
        ordinal: 0,
        effect_id: "reward".into(),
        payload: vec![1, 2],
    });
    state
        .input
        .seat_bindings
        .insert(InputSeatId::PRIMARY, actor.key);
    let target = GameplayEntityKey::Spawned {
        spawner: EntityUuid::try_from_bytes([7; 16]).unwrap(),
        serial: 5,
        generation: 2,
    };
    let key = InteractionKey {
        target,
        actor: None,
    };
    state.interactions.holds.insert(
        InputSeatId::PRIMARY,
        InteractionHold {
            template_id: "station".into(),
            seat: InputSeatId::PRIMARY,
            actor: actor.key,
            target,
            action_id: "use".into(),
            held_ticks: TickSpan(29),
        },
    );
    state.interactions.cooldowns.insert(
        InteractionKey {
            target: actor.key.entity,
            actor: Some(actor.key),
        },
        SimTick(77),
    );
    state.interactions.consumed_one_shots.insert(key);
    let save = RelaySave {
        gameplay: capture_snapshot(&state, &sample_catalog_asset()).unwrap(),
    };
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    store.save("relay", &save).unwrap();
    let loaded: RelaySave = store.load("relay").unwrap();
    assert_eq!(loaded, save);
    let restored = restore_snapshot(&loaded.gameplay, &sample_catalog_asset()).unwrap();
    assert_eq!(restored.interactions, state.interactions);
    assert_eq!(restored.sim_tick, state.sim_tick);
    assert_eq!(restored.revision, 0);
    assert!(restored.pending_settled_effects.is_empty());
    assert_eq!(restored.input, GameplayInputBuffer::default());
    let actor = &restored.actors[&attack.actor];
    assert_eq!(actor.clock.tick, ActorTick(42));
    assert!(actor.coyote.consumed);
    assert_eq!(actor.coyote.last_grounded, Some(ActorTick(40)));
    assert_eq!(actor.combat, CombatState::default());
    assert_eq!(
        actor.tags.inherited_counts,
        [(TagId(1), 2), (TagId(2), 2)].into()
    );
    assert_eq!(
        actor.attributes.current[&"health".into()],
        GameplayValue::ONE
    );
    assert_eq!(
        capture_snapshot(&restored, &sample_catalog_asset()).unwrap(),
        save.gameplay
    );
    let mut bytes = SaveStore::<MemorySaveBackend>::encode_snapshot(&save).unwrap();
    assert_eq!(&bytes[..4], b"NSAV");
    *bytes.last_mut().unwrap() ^= 0x80;
    assert!(decode_typed_snapshot::<RelaySave>(&bytes).is_err());
}

#[test]
fn rejects_duplicate_unsorted_and_corrupt_persistent_records() {
    let cat = sample_catalog_asset();
    let good = capture_snapshot(&sample_gameplay_state(), &sample_catalog_asset()).unwrap();
    let mut bad = good.clone();
    bad.binding.catalog_digest.0[0] ^= 1;
    assert!(matches!(
        restore_snapshot(&bad, &cat),
        Err(GameplayError::CatalogMismatch { .. })
    ));
    let corruptions: [fn(&mut GameplaySnapshot); 6] = [
        |s| s.binding.rules_version += 1,
        |s| s.binding.catalog_id.push('x'),
        |s| s.records[1] = s.records[0].clone(),
        |s| s.records.reverse(),
        |s| s.records[0].attributes[0].base_raw = -1,
        |s| s.records[0].attributes.clear(),
    ];
    for corrupt in corruptions {
        let mut bad = good.clone();
        corrupt(&mut bad);
        assert!(restore_snapshot(&bad, &cat).is_err());
    }
}
