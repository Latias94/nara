#![cfg(feature = "runtime")]
use nara_app::App;
use nara_asset::{AssetLoader, AssetPlugin, AssetServer, Assets, NpakEntryKind};
use nara_gameplay::{fixture::*, *};

#[test]
fn strict_world_accepts_injected_catalog_without_asset_services() {
    let mut app = App::new();
    let catalog = sample_catalog_asset();
    app.insert_resource(GameplayRuntime::new(catalog.clone()))
        .unwrap()
        .add_plugin(GameplayPlugin)
        .unwrap();
    app.initialize_simulation().unwrap();
    assert!(!app.world().contains_resource::<AssetServer>());
    assert!(
        !app.world()
            .contains_resource::<Assets<GameplayCatalogAsset>>()
    );
    assert_eq!(
        app.world().resource::<GameplayState>(),
        &GameplayState::new(catalog.binding())
    );
    assert_eq!(
        app.world().resource::<GameplayRuntime>().catalog(),
        Some(&catalog)
    );
    #[cfg(feature = "rollback")]
    {
        assert!(app.rollback_admission().admitted);
        assert_eq!(
            app.fixed_checkpoint_keys().collect::<Vec<_>>(),
            [PORTABLE_SECTION_ID]
        );
        app.capture_fixed_timeline().unwrap();
    }
    #[cfg(not(feature = "rollback"))]
    assert_eq!(app.fixed_checkpoint_count(), 0);
}
#[test]
fn loader_is_conditional_and_order_independent() {
    assert_eq!(
        GameplayCatalogLoader.cooked_kind(),
        Some(NpakEntryKind::Gameplay)
    );
    for late in [false, true] {
        let mut app = App::new();
        if late {
            app.add_plugins((GameplayPlugin, AssetPlugin)).unwrap();
        } else {
            app.add_plugins((AssetPlugin, GameplayPlugin)).unwrap();
        }
        app.initialize_simulation().unwrap();
        assert!(
            app.world()
                .resource::<AssetServer>()
                .loader_registry()
                .contains::<GameplayCatalogAsset>()
        );
        assert!(
            app.world()
                .contains_resource::<Assets<GameplayCatalogAsset>>()
        );
    }
}

#[cfg(feature = "rollback")]
mod rollback_tests {
    use super::*;
    use nara_app::{FixedBytes, FixedResourceCheckpoint};
    fn branch() -> GameplayState {
        let mut state = sample_gameplay_state();
        let target = GameplayEntityKey::Spawned {
            spawner: EntityUuid::try_from_bytes([9; 16]).unwrap(),
            serial: 123,
            generation: 4,
        };
        let victim = ActorKey {
            entity: target,
            incarnation: 5,
        };
        state
            .actors
            .insert(victim, GameplayActor::new(victim, &sample_catalog_asset()));
        state.sim_tick = SimTick(12);
        state.revision = 9;
        let actor = state.actors.values_mut().next().unwrap();
        let key = actor.key;
        actor.clock = ActorClock {
            tick: ActorTick(8),
            remaining: TickSpan(2),
            pending_freeze: TickSpan(3),
        };
        actor.revision = 6;
        actor
            .tags
            .grants
            .insert((TagId(2), TagSource::External(3)), 1);
        actor.tags.inherited_counts = [(TagId(1), 1), (TagId(2), 1)].into();
        let attack = AttackId {
            source: AttackSource::Local,
            actor: key,
            activation_serial: 15,
        };
        actor.combat.activation_serial = 15;
        actor.combat.active_attack = Some(ActiveAttack {
            id: attack,
            ability_id: "strike".into(),
            cursor: ActionTick(2),
            active_windows: ["swing".into()].into(),
        });
        actor.combat.consumed_hits.insert(HitKey {
            attack,
            group: HitGroupId(1),
            pulse: 1,
            target: victim,
        });
        actor
            .combat
            .cooldowns
            .insert("strike".into(), ActorTick(11));
        actor.combat.super_armor = true;
        actor.coyote = CoyoteState {
            grounded: false,
            last_grounded: Some(ActorTick(7)),
            consumed: true,
        };
        let seat = InputSeatId::new(1);
        state.input.next_token = InputToken(9);
        state.input.seat_bindings.insert(seat, key);
        state
            .input
            .seats
            .entry(seat)
            .or_default()
            .push_back(BufferedIntent {
                actor: key,
                token: InputToken(8),
                action_id: "attack".into(),
                phase: GameplayInputPhase::Changed,
                value: GameplayValue::from_raw(-47),
                expires_at: ActorTick(11),
            });
        state
            .input
            .held
            .insert((seat, "use".into()), GameplayValue::ONE);
        state.interactions.holds.insert(
            seat,
            InteractionHold {
                template_id: "station".into(),
                seat,
                actor: key,
                target,
                action_id: "use".into(),
                held_ticks: TickSpan(10),
            },
        );
        state.interactions.previous_inside.insert(
            (key, target),
            InsideInteraction {
                template: "station".into(),
                entered: SimTick(2),
                next_trigger: None,
            },
        );
        state
            .interactions
            .release_latches
            .insert((seat, "attack".into()));
        state.interactions.cooldowns.insert(
            InteractionKey {
                target,
                actor: Some(key),
            },
            SimTick(19),
        );
        state
            .interactions
            .consumed_one_shots
            .insert(InteractionKey {
                target,
                actor: None,
            });
        for ordinal in [0, 1] {
            state.pending_settled_effects.push(PendingSettledEffect {
                sim_tick: SimTick(10),
                actor: key,
                ordinal,
                effect_id: "reward".into(),
                payload: vec![1, 0, 255],
            });
        }
        state
    }
    fn installed(state: GameplayState) -> App {
        let mut app = App::new();
        app.insert_resource(GameplayRuntime::new(sample_catalog_asset()))
            .unwrap()
            .insert_resource(state)
            .unwrap()
            .add_plugin(GameplayPlugin)
            .unwrap();
        app
    }
    fn fixed(app: &App) -> Vec<u8> {
        let mut out = FixedBytes::new(&|_| None);
        app.encode_fixed_checkpoints(&[], &mut out);
        out.try_finish().unwrap()
    }
    #[test]
    fn failed_resimulation_replaces_the_complete_unconfirmed_branch() {
        let state = branch();
        let mut app = installed(state.clone());
        let view = app
            .world_mut()
            .unwrap()
            .spawn(GameplayStatus::default())
            .id();
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let expected = fixed(&app);
        let mut replay = state.clone();
        replay.pending_settled_effects.remove(0);
        replay.pending_settled_effects[0].payload.push(42);
        app.insert_resource(replay.clone()).unwrap();
        assert_eq!(expected, fixed(&app));
        let catalog = sample_catalog_asset();
        assert_ne!(
            export_portable(&state, &catalog).unwrap(),
            export_portable(&replay, &catalog).unwrap()
        );
        assert_eq!(
            simulation_digest(&state, &catalog).unwrap(),
            simulation_digest(&replay, &catalog).unwrap()
        );
        let rescue = app.capture_fixed_timeline().unwrap();
        app.insert_resource(sample_gameplay_state()).unwrap();
        for (snapshot, original) in [
            (&checkpoint, &state),
            (&rescue, &replay),
            (&checkpoint, &state),
        ] {
            app.restore_fixed_timeline(snapshot).unwrap();
            assert_eq!(app.world().resource::<GameplayState>(), original);
            assert_eq!(
                app.world().get::<GameplayStatus>(view),
                Some(&project_status(original))
            );
        }
        assert_eq!(fixed(&app), expected);
        assert_eq!(GameplayState::KEY, "nara.gameplay.state.v1");
    }
    #[test]
    fn mismatch_fails_before_write_and_bad_actor_keys_fail_capture() {
        let mut app = installed(branch());
        let saved = app.capture_fixed_timeline().unwrap();
        let mut live = sample_gameplay_state();
        live.binding.catalog_digest.0[7] ^= 1;
        app.insert_resource(live.clone()).unwrap();
        assert!(app.restore_fixed_timeline(&saved).is_err());
        assert_eq!(app.world().resource::<GameplayState>(), &live);
        assert!(!app.rollback_admission().world_tainted);
        live.binding = sample_catalog_asset().binding();
        live.actors.values_mut().next().unwrap().key.incarnation += 1;
        app.insert_resource(live.clone()).unwrap();
        assert!(app.restore_fixed_timeline(&saved).is_err());
        assert_eq!(app.world().resource::<GameplayState>(), &live);
        assert!(app.capture_fixed_timeline().is_err());
    }
    #[test]
    fn canonical_roundtrip_checks_caches_and_entity_allocation() {
        let state = branch();
        let digest = simulation_digest(&state, &sample_catalog_asset()).unwrap();
        let bytes = export_portable(&state, &sample_catalog_asset()).unwrap();
        let loaded = import_portable(&bytes, &sample_catalog_asset()).unwrap();
        assert_eq!(state, loaded);
        assert_eq!(
            simulation_digest(&loaded, &sample_catalog_asset()).unwrap(),
            digest
        );
        assert_eq!(
            export_portable(&loaded, &sample_catalog_asset()).unwrap(),
            bytes
        );
        let mut other = installed(loaded);
        for _ in 0..5 {
            other.world_mut().unwrap().spawn_empty();
        }
        assert_eq!(fixed(&installed(state.clone())), fixed(&other));
        let mut changed = state.clone();
        changed.actors = changed.actors.into_iter().rev().collect();
        let actor = changed.actors.values_mut().next().unwrap();
        actor.tags.inherited_counts.clear();
        actor.attributes.current.clear();
        assert_eq!(
            simulation_digest(&changed, &sample_catalog_asset()),
            Err(GameplayError::InvalidState)
        );
        assert!(installed(changed).capture_fixed_timeline().is_err());
        let mut changed = state;
        changed.actors.values_mut().next().unwrap().coyote.consumed = false;
        assert_ne!(
            digest,
            simulation_digest(&changed, &sample_catalog_asset()).unwrap()
        );
    }
    #[test]
    fn malformed_header_count_actor_order_and_payload_are_rejected() {
        let state = sample_gameplay_state();
        let cat = sample_catalog_asset();
        let bytes = export_portable(&state, &sample_catalog_asset()).unwrap();
        assert_eq!(&bytes[..12], b"NGPS\x01\0\0\0\0\0\0\0");
        for end in 0..bytes.len() {
            assert!(import_portable(&bytes[..end], &cat).is_err());
        }
        for offset in [0, 4, 6, 8, 11] {
            let mut bad = bytes.clone();
            bad[offset] ^= 2;
            assert!(import_portable(&bad, &cat).is_err());
        }
        let mut bad = bytes.clone();
        bad.push(0);
        assert!(import_portable(&bad, &cat).is_err());
        let digest_offset = 12 + 4 + cat.catalog_id.as_str().len() + 4;
        let mut bad = bytes.clone();
        bad[digest_offset] ^= 1;
        assert!(matches!(
            import_portable(&bad, &cat),
            Err(GameplayError::CatalogMismatch { .. })
        ));
        let count = digest_offset + 32 + 8 + 8;
        let mut bad = bytes.clone();
        bad[count..count + 4].fill(255);
        assert!(import_portable(&bad, &cat).is_err());
        // Change both the map key and the actor's redundant key to the same later UUID.
        for id in [2, 3] {
            let mut bad = bytes.clone();
            let first = count + 4 + 1;
            for offset in [first, first + 21] {
                bad[offset..offset + 16].fill(id);
            }
            assert!(import_portable(&bad, &cat).is_err());
        }
        assert_eq!(state, sample_gameplay_state());
    }

    #[test]
    fn native_checkpoint_enforces_the_same_limits_as_wire() {
        let mut state = branch();
        let queue = state.input.seats.values_mut().next().unwrap();
        queue.resize(
            GameplayLimits::MAX.max_buffer_per_seat + 1,
            queue[0].clone(),
        );
        assert!(matches!(
            export_portable(&state, &sample_catalog_asset()),
            Err(GameplayError::LimitExceeded { .. })
        ));
        assert!(installed(state).capture_fixed_timeline().is_err());
        let mut state = branch();
        state.pending_settled_effects[0].effect_id =
            SettledEffectId("x".repeat(GameplayLimits::MAX.max_id_bytes + 1));
        assert!(matches!(
            export_portable(&state, &sample_catalog_asset()),
            Err(GameplayError::LimitExceeded { .. })
        ));
        assert!(installed(state).capture_fixed_timeline().is_err());
    }
}

#[cfg(all(feature = "rollback", feature = "cook"))]
#[test]
fn standalone_damage_and_ability_costs_follow_modifiers_across_restore() {
    let mut spec = sample_catalog_spec();
    let effect = &mut spec.effects[0];
    effect.on_apply.clear();
    effect.duration = EffectDuration::Infinite;
    effect.modifiers.push(AttributeModifier {
        attribute_id: "health".into(),
        op: ModifierOp::Multiply,
        value: GameplayValue::from_raw(GameplayValue::ONE.raw() / 2),
        priority: 0,
    });
    effect.grants.push(TagId(2));
    let value = |n| GameplayValue::from_int_checked(n).unwrap();
    spec.abilities[0].costs = vec![
        AttributeDelta {
            attribute_id: "health".into(),
            amount: value(21)
        };
        2
    ];
    let catalog = compile_catalog(&spec).unwrap();
    let mut state = GameplayState::new(catalog.binding());
    for &key in sample_gameplay_state().actors.keys() {
        state.actors.insert(key, GameplayActor::new(key, &catalog));
    }
    let actor = *state.actors.keys().next().unwrap();
    let source = *state.actors.keys().next_back().unwrap();
    effects::apply_effect(&catalog, &mut state, source, actor, &"heal".into()).unwrap();
    let WindowKind::Hitbox(h) = &catalog.abilities[0].windows[0].kind else {
        panic!()
    };
    let frame = CombatFrame {
        contacts: vec![HitContactProjection {
            key: HitKey {
                attack: AttackId {
                    source: AttackSource::External,
                    actor: source,
                    activation_serial: 1,
                },
                target: actor,
                group: h.group,
                pulse: 0,
            },
            damage: DamageSpec {
                stagger: TickSpan(0),
                target_hitstop: TickSpan(0),
                ..h.damage.clone()
            },
        }],
        ..Default::default()
    };
    let hits = combat::sample_hits(&catalog, &state, &frame).unwrap();
    let mut out = GameplayTickOutput::default();
    combat::resolve_hits(&catalog, &mut state, &hits, &mut out).unwrap();
    let changed = |n| GameplayEvent::AttributeChanged {
        actor,
        attribute: "health".into(),
        value: value(n),
    };
    assert_eq!(out.events[0], changed(45));
    let mut app = App::new();
    app.insert_resource(GameplayRuntime::new(catalog.clone()))
        .unwrap()
        .insert_resource(state.clone())
        .unwrap()
        .add_plugin(GameplayPlugin)
        .unwrap();
    let saved = app.capture_fixed_timeline().unwrap();
    for case in 0..3 {
        let mut bad = state.clone();
        let a = bad.actors.get_mut(&actor).unwrap();
        match case {
            0 => {
                a.attributes.current.insert("health".into(), value(40));
            }
            1 => a.tags.inherited_counts.clear(),
            _ => {
                a.tags.grants.clear();
                a.tags.inherited_counts.clear();
            }
        }
        assert_eq!(
            export_portable(&bad, &catalog),
            Err(GameplayError::InvalidState)
        );
        app.insert_resource(bad).unwrap();
        assert!(app.capture_fixed_timeline().is_err());
    }
    app.restore_fixed_timeline(&saved).unwrap();
    let mut restored = app.world().resource::<GameplayState>().clone();
    let mut portable =
        import_portable(&export_portable(&state, &catalog).unwrap(), &catalog).unwrap();
    let frame = GameplayTickInput {
        commands: vec![GameplayCommand::Transition(TransitionRequest {
            actor,
            ability_id: "strike".into(),
            input_token: None,
        })],
        ..Default::default()
    };
    let expected = step_tick(&catalog, &mut state, &frame).unwrap();
    assert_eq!(expected.events[0], changed(24));
    for branch in [&mut restored, &mut portable] {
        assert_eq!(step_tick(&catalog, branch, &frame).unwrap(), expected);
        assert_eq!(*branch, state);
    }
}
