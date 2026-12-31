use super::*;
use nara_net::{
    participant::AuthorityDomain,
    portable::{PortableEnvelope, PortableState},
    reelback::wire::SchemaFingerprint,
    reelback_core::{CheckpointAnchor, PortableCheckpoint},
    rollback::{PortableSetup, RollbackIdentity},
    schema::{HostManifest, NetMode},
    sync_test::{SyncLog, SyncTest},
};
use std::num::NonZeroU32;
fn respawn() -> ActorKey {
    ActorKey {
        incarnation: 2,
        ..actor(2)
    }
}
fn roster(id: u8) -> ActorKey {
    if id == 2 { respawn() } else { actor(id) }
}
fn rules() -> GameplayCatalogAsset {
    let mut spec = sword();
    for id in ["armor", "rank"] {
        spec.attributes.push(AttributeSpec {
            id: id.into(),
            min: value(0),
            default_base: value(100),
            max: value(500),
        });
    }
    // Twenty-seven additive sources, a multiplier, two tied overrides and two poisons.
    for (id, op, amount) in [
        ("debuff", ModifierOp::Add, -1),
        ("scale", ModifierOp::Multiply, 2),
        ("high", ModifierOp::Override, 81),
        ("low", ModifierOp::Override, 12),
        ("global", ModifierOp::Add, -1),
        ("local", ModifierOp::Add, -2),
    ] {
        let poison = matches!(id, "global" | "local");
        let mut effect = spec.effects[0].clone();
        effect.id = id.into();
        effect.on_apply.clear();
        effect.duration = EffectDuration::Infinite;
        effect.stacking = Some(StackingPolicy::Independent);
        effect.scope = StackScope::BySource;
        if id == "high" {
            effect.grants.push(TagId(2));
        }
        if poison {
            if id == "local" {
                effect.clock = EffectClock::TargetActorLocal;
            }
            effect.period = NonZeroU32::new(4);
            effect.periodic.push(AttributeDelta {
                attribute_id: "health".into(),
                amount: GameplayValue::from_raw(amount),
            });
        } else {
            effect.modifiers.push(AttributeModifier {
                attribute_id: if op == ModifierOp::Override {
                    "rank"
                } else {
                    "armor"
                }
                .into(),
                op,
                value: value(amount),
                priority: 7,
            });
        }
        spec.effects.push(effect);
    }
    catalog(&spec)
}
fn apply(commands: &mut Vec<GameplayCommand>, target: ActorKey) {
    for id in (3..=34).rev() {
        let effect = match id {
            3 => "high",
            4 => "low",
            5 => "scale",
            6 => "global",
            7 => "local",
            _ => "debuff",
        };
        commands.push(GameplayCommand::ApplyEffect {
            source: actor(id),
            target,
            effect_id: effect.into(),
        });
    }
}
fn simulate(
    runtime: Res<GameplayRuntime>,
    mut state: ResMut<GameplayState>,
    fixed: Res<FixedActionState>,
) {
    let mut frame = tick(&state);
    let t = frame.sim_tick.0;
    match t {
        0 => {
            for id in 1..=64 {
                apply(&mut frame.commands, actor(id));
            }
            frame.commands.push(GameplayCommand::Modify {
                actor: actor(2),
                delta: AttributeDelta {
                    attribute_id: "health".into(),
                    amount: value(-90),
                },
            });
            frame.commands.push(transition(actor(1), "strike", None));
            frame.combat.hurtboxes.push(hurt(actor(2)));
        }
        1 => {
            assert_eq!(
                state.actors[&actor(2)].attributes.current[&"health".into()],
                GameplayValue::ZERO
            );
            frame.commands.extend([
                GameplayCommand::Despawn(actor(2)),
                GameplayCommand::Spawn(respawn()),
            ]);
            apply(&mut frame.commands, respawn());
        }
        3 => frame.combat.hurtboxes.push(hurt(respawn())),
        _ => {}
    }
    if t >= 5 && t.is_multiple_of(37) {
        let player = &state.actors[&actor(3)];
        let ready = tags::matches_query(&player.tags, &TagQuery::Has(TagId(1))).unwrap()
            && player.attributes.current[&"rank".into()] == value(81);
        assert!(ready);
        if ready {
            frame.commands.push(GameplayCommand::Grounded {
                actor: actor(3),
                grounded: true,
            });
        }
    }
    if fixed.for_seat(REMOTE).pressed("advance") {
        frame.commands.push(GameplayCommand::Freeze {
            actor: actor(1),
            ticks: TickSpan(2),
        });
    }
    let out = runtime.step(&mut state, &frame).unwrap();
    if t == 3 {
        assert_eq!(out.hits.hits.len(), 1);
        let new = out.hits.hits[0].key;
        assert_eq!(new.target, respawn());
        let ledger = &state.actors[&actor(1)].combat.consumed_hits;
        assert_eq!(ledger.len(), 2);
        assert!(ledger.contains(&new));
        assert!(ledger.contains(&HitKey {
            target: actor(2),
            ..new
        }));
    }
}
fn build(catalog: GameplayCatalogAsset, reverse: bool) -> Result<RollbackWorldRunner, NetError> {
    let mut app = game(catalog, 64);
    for i in 1..=64 {
        let id = if reverse { 65 - i } else { i };
        let identity = RollbackIdentity(EntityKey::try_from_raw(id, 1).unwrap());
        app.world_mut()
            .unwrap()
            .spawn((identity, identity.spatial_identity()));
    }
    app.add_systems(
        CoreStage::FixedUpdate,
        simulate.in_set(GameplaySet::Simulate),
    )
    .unwrap();
    runner(app)
}
fn simulation() -> Sim {
    let catalog = rules();
    let digest = catalog.digest().0;
    let mut sim = Sim::new(build(catalog.clone(), false).unwrap()).unwrap();
    sim.enable_portable(PortableSetup {
        manifest: HostManifest {
            mode: NetMode::Arena,
            fixed_dt_nanos: FixedTime::DEFAULT_TIMESTEP.as_nanos() as u64,
            seed: 11,
            input_layout_version: 1,
            max_seats: 2,
            schema_fingerprint: SchemaFingerprint([0; 32]),
            content_digest: digest,
            ai_nav_digest: [2; 32],
            dictionary_digest: [3; 32],
            quantization_version: 1,
            physics_backend_tag: 1,
            physics_ppm_2d: 0.,
            capacity_3d: Default::default(),
        },
        state: PortableState {
            match_id: 7,
            domain: AuthorityDomain::ArenaCommitted,
            delivered_through: 0,
            anchor: CheckpointAnchor {
                basis: Default::default(),
                running_prefix: [0; 32],
            },
            rng: [1; 4],
            identities: vec![],
        },
        limits: Default::default(),
        factory: Box::new(move |_| build(catalog.clone(), true)),
    })
    .unwrap();
    sim
}
fn original() -> Sim {
    let mut s = simulation();
    for f in 0..5 {
        s.step_standalone(BeforeFrame(f), &[Frame::default(), Frame::default()])
            .unwrap();
    }
    s
}
fn first_entity(sim: &mut Sim) -> nara_ecs::Entity {
    let w = sim.runner_mut().app_mut().world_mut().unwrap();
    w.query::<(nara_ecs::Entity, &RollbackIdentity)>()
        .iter(w)
        .find(|(_, id)| id.0.network_id.get() == 1)
        .unwrap()
        .0
}
#[test]
fn sourced_effects_respawn_and_reordered_late_join_stay_exact_for_600_ticks() {
    let mut live = original();
    let s = state(&live);
    assert_eq!(s.actors.len(), 64);
    for i in 1..=64 {
        let player = &s.actors[&roster(i)];
        assert_eq!(player.effects.len(), 32);
        assert_eq!(player.attributes.current[&"armor".into()], value(146));
        assert_eq!(player.attributes.current[&"rank".into()], value(81));
    }
    let a = &s.actors[&actor(1)];
    assert_eq!(a.clock.remaining, TickSpan(1));
    assert_eq!(a.clock.tick, ActorTick(2));
    assert_eq!(
        a.attributes.current[&"health".into()].raw(),
        value(100).raw() - 1
    );
    assert_eq!(
        s.actors[&actor(3)].attributes.current[&"health".into()].raw(),
        value(100).raw() - 3
    );
    let mut rejected = s.clone();
    let mut frame = tick(s);
    let max = GameplayLimits::MAX.max_mutations_per_tick;
    // The commands alone fit. Charging their writes exhausts the shared budget.
    frame.commands = vec![
        GameplayCommand::Modify {
            actor: actor(1),
            delta: AttributeDelta {
                attribute_id: "health".into(),
                amount: GameplayValue::from_raw(-1)
            }
        };
        max / 2 + 1
    ];
    assert_eq!(
        step_tick(&rules(), &mut rejected, &frame),
        Err(GameplayError::LimitExceeded {
            budget: "mutations per tick",
            limit: max,
            actual: max + 1
        })
    );
    assert_eq!(&rejected, s);
    let mut bytes = vec![];
    let origin = live.encode_checkpoint(&mut bytes).unwrap();
    assert_eq!(origin, BeforeFrame(5));
    let envelope = PortableEnvelope::decode(&bytes, Default::default()).unwrap();
    assert!(envelope.sections.contains(&(
        PORTABLE_SECTION_ID.into(),
        export_portable(s, &rules()).unwrap()
    )));
    let mut joined = simulation();
    assert_eq!(joined.decode_checkpoint(&bytes).unwrap(), origin);
    assert_ne!(first_entity(&mut live), first_entity(&mut joined));
    assert_eq!(live.state_digest().unwrap(), joined.state_digest().unwrap());
    assert_eq!(state(&live), state(&joined));
    let inputs: Vec<_> = (0..600)
        .map(|i| {
            [
                Frame::default(),
                if i % 37 == 0 {
                    late(1, false)
                } else {
                    Frame::default()
                },
            ]
        })
        .collect();
    let sync = SyncTest::new(11, 600);
    let report = sync.run(original, &inputs).unwrap();
    assert_eq!(report.planned_restores, 38);
    let mut log = SyncLog {
        basis: report.direct.basis,
        samples: Vec::new(),
    };
    for row in &inputs {
        let f = joined.tick().unwrap();
        live.step_standalone(f, row).unwrap();
        joined.step_standalone(f, row).unwrap();
        assert_eq!(state(&live), state(&joined), "late join diverged at {f:?}");
        log.samples
            .push((f.after_step(), joined.state_digest().unwrap()));
    }
    assert_eq!(state(&joined).sim_tick, SimTick(605));
    sync.compare(&report.direct, &log).unwrap();
    assert_eq!(report.direct.samples, log.samples);
}
