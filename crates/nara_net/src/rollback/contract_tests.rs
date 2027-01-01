use super::*;
use crate::{
    NetError,
    input::QuantizedInputFrame,
    participant::{AuthorityDomain, CheckpointParticipant, ParticipantSlot},
    portable::PortableState,
};
use nara_app::{App, FixedEventLog};
use nara_ecs::{Message, Messages, World};
use nara_input::InputPlugin;
use reelback_core::{
    BeforeFrame, CheckpointAnchor, EntityKey, PortableCheckpoint, RollbackBackend,
};
use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Message, serde::Serialize, serde::Deserialize)]
struct Command(u32);
fn runner() -> Result<RollbackWorldRunner, NetError> {
    let mut app = App::new();
    app.add_plugins(InputPlugin)
        .unwrap()
        .add_rollback_message::<Command>()?;
    RollbackWorldRunner::new(app)
}
fn portable() -> NaraSimulation<QuantizedInputFrame> {
    portable_for(crate::schema::manifest::fixture())
}
pub(crate) fn portable_for(
    manifest: crate::schema::HostManifest,
) -> NaraSimulation<QuantizedInputFrame> {
    let mut sim = NaraSimulation::new(runner().unwrap()).unwrap();
    assert!(!sim.runner().coverage_audit().is_same_world_ready());
    sim.register_message::<Command>(1, "game.command").unwrap();
    sim.enable_portable(PortableSetup {
        manifest,
        state: PortableState {
            match_id: 5,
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
        factory: Box::new(|_| runner()),
    })
    .unwrap();
    sim
}
#[test]
fn candidate_import_restores_both_message_queues_and_keeps_preplan_rescue_valid() {
    let mut source = portable();
    let mut target = portable();
    source.queue_fixed_message(Command(17)).unwrap();
    let input = source.local_frame(Default::default()).unwrap();
    source.step_standalone(BeforeFrame(0), &[input]).unwrap();
    let world = source.runner_mut().app_mut().world_mut().unwrap();
    world.resource_mut::<Messages<Command>>().write(Command(19));
    world.resource_mut::<NetworkBindings>().next_spawn = 7;
    let mut bytes = vec![];
    source.encode_checkpoint(&mut bytes).unwrap();
    let old = target.state_digest().unwrap();
    let mut slot = None;
    target.capture(&mut slot).unwrap();
    let mut bad = bytes.clone();
    bad[40] ^= 1;
    assert!(target.decode_checkpoint(&bad).is_err());
    assert_eq!(target.state_digest().unwrap(), old);
    assert_eq!(target.decode_checkpoint(&bytes).unwrap(), BeforeFrame(1));
    assert_eq!(
        target.state_digest().unwrap(),
        source.state_digest().unwrap()
    );
    let w = target.runner().app().world();
    assert_eq!(w.resource::<FixedEventLog<Command>>().at(1)[0].0, 17);
    assert_eq!(
        w.resource::<Messages<Command>>()
            .iter_current_update_messages()
            .next()
            .unwrap()
            .0,
        19
    );
    target.restore(slot.as_ref().unwrap()).unwrap();
    target.recycle_slot(&mut slot);
    assert_eq!(target.state_digest().unwrap(), old);
}
#[test]
fn ordinal_exhaustion_is_fallible_and_never_reuses_a_key() {
    let mut effects = StagedEffects::default();
    let k = EntityKey::try_from_raw(9, 2).unwrap();
    for _ in 0..=u16::MAX {
        effects.emit(k, "fx", vec![]).unwrap()
    }
    assert!(effects.emit(k, "fx", vec![]).is_err());
}
struct Probe(&'static str, Arc<AtomicUsize>, Arc<AtomicUsize>);
impl CheckpointParticipant for Probe {
    fn id(&self) -> &'static str {
        self.0
    }
    fn capture_into(&self, _: &mut World, slot: &mut ParticipantSlot) -> Result<(), NetError> {
        *slot = Some(Box::new(7u32));
        if self.0 == "b" && self.1.load(Ordering::Relaxed) == 1 {
            return Err(NetError::InvalidConfig("capture"));
        }
        Ok(())
    }
    fn preflight_restore(&self, _: &World, s: &dyn Any) -> Result<(), NetError> {
        assert_eq!(s.downcast_ref::<u32>(), Some(&7));
        if self.0 == "b" && self.1.load(Ordering::Relaxed) == 2 {
            return Err(NetError::InvalidConfig("preflight"));
        }
        Ok(())
    }
    fn restore(&self, _: &mut World, _: &dyn Any) -> Result<(), NetError> {
        assert_ne!(self.1.load(Ordering::Relaxed), 2);
        if self.1.load(Ordering::Relaxed) == 3 {
            return Err(NetError::InvalidConfig("injected restore failure"));
        }
        Ok(())
    }
    fn recycle(&self, _: &mut World, s: &mut ParticipantSlot) {
        assert!(s.take().is_some());
        self.2.fetch_add(1, Ordering::Relaxed);
    }
    fn digest(&self, _: &World, d: &mut CanonicalDigest) -> Result<(), NetError> {
        d.push_u32(7);
        Ok(())
    }
}
#[test]
fn failed_capture_returns_every_temporary_slot_and_preflight_precedes_restore() {
    let mut r = runner().unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let count = Arc::new(AtomicUsize::new(0));
    for id in ["a", "b"] {
        r.register_participant(Probe(id, mode.clone(), count.clone()))
            .unwrap();
    }
    let mut sim = NaraSimulation::<QuantizedInputFrame>::new(r).unwrap();
    sim.register_message::<Command>(1, "command").unwrap();
    assert_eq!(
        sim.runner().coverage_audit().missing_portable_participants,
        ["a", "b"]
    );
    let mut slot = None;
    sim.capture(&mut slot).unwrap();
    mode.store(1, Ordering::Relaxed);
    assert!(sim.capture(&mut slot).is_err());
    assert_eq!(count.load(Ordering::Relaxed), 2);
    sim.step_standalone(BeforeFrame(0), &[]).unwrap();
    mode.store(2, Ordering::Relaxed);
    assert!(sim.restore(slot.as_ref().unwrap()).is_err());
    assert_eq!(sim.tick().unwrap(), BeforeFrame(1));
    assert!(!sim.is_tainted());
    mode.store(3, Ordering::Relaxed);
    assert!(sim.restore(slot.as_ref().unwrap()).is_err());
    assert!(sim.is_tainted());
    assert!(!sim.runner().coverage_audit().is_same_world_ready());
    assert!(
        !sim.runner()
            .audit_rollback_plan()
            .to_string()
            .contains("Runner ready = true")
    );
    assert!(sim.capture(&mut None).is_err());
    assert!(sim.step_standalone(BeforeFrame(0), &[]).is_err());
    assert!(sim.state_digest().is_err());
    mode.store(0, Ordering::Relaxed);
    sim.restore(slot.as_ref().unwrap()).unwrap();
    assert!(!sim.is_tainted());
    sim.recycle_slot(&mut slot);
    assert_eq!(count.load(Ordering::Relaxed), 4);
}

#[test]
fn portable_parent_and_pose_are_bound_to_keys_across_different_spawn_orders() {
    use nara_ecs::{ChildOf, Disabled};
    use nara_scene_data::spatial::Transform;
    let spawn = |w: &mut World, id| {
        w.spawn((
            RollbackIdentity(EntityKey::try_from_raw(id, 1).unwrap()),
            Transform::default(),
        ))
        .id()
    };
    let mut source = portable();
    let w = source.runner_mut().app_mut().world_mut().unwrap();
    let parent = spawn(w, 9);
    let child = spawn(w, 3);
    w.entity_mut(child)
        .insert((ChildOf(parent), Disabled, Transform::from_xy(12., 4.)));
    let mut target = portable();
    target.setup.as_mut().unwrap().factory = Box::new(move |_| {
        let mut candidate = runner()?;
        let w = candidate.app_mut().world_mut()?;
        spawn(w, 3);
        spawn(w, 9);
        Ok(candidate)
    });
    let mut bytes = vec![];
    source.encode_checkpoint(&mut bytes).unwrap();
    target.decode_checkpoint(&bytes).unwrap();
    assert_eq!(
        source.state_digest().unwrap(),
        target.state_digest().unwrap()
    );
}

#[test]
fn losing_a_required_builtin_invalidates_both_admission_and_capture() {
    let mut sim = portable();
    sim.runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .remove_resource::<NetworkBindings>();
    let audit = sim.runner().coverage_audit();
    assert_eq!(
        audit.missing_capture,
        [std::any::type_name::<NetworkBindings>()]
    );
    assert_eq!(audit.missing_capture, audit.missing_digest);
    assert!(!audit.is_same_world_ready());
    assert!(sim.capture(&mut None).is_err());
    assert!(sim.encode_checkpoint(&mut vec![]).is_err());
}

#[test]
fn direct_handoff_is_atomic_and_retired_slots_can_be_dropped() {
    let mut sim = portable();
    let mut source = portable();
    let mut stale = vec![];
    source.encode_checkpoint(&mut stale).unwrap();
    source.step_standalone(BeforeFrame(0), &[]).unwrap();
    let mut bytes = vec![];
    let mut anchor = source.setup.as_ref().unwrap().state.anchor;
    anchor.running_prefix = [9; 32];
    source.encode_at(&mut bytes, Some((anchor, 1))).unwrap();
    sim.queue_fixed_message(Command(3)).unwrap();
    let mut rescue = None;
    sim.capture(&mut rescue).unwrap();
    sim.decode_checkpoint(&bytes).unwrap();
    assert!(
        sim.local_frame(Default::default())
            .unwrap()
            .host_messages
            .is_empty()
    );
    let mut exported = vec![];
    sim.encode_checkpoint(&mut exported).unwrap();
    assert_eq!(exported, bytes);
    sim.restore(rescue.as_ref().unwrap()).unwrap();
    assert_eq!(
        sim.local_frame(Default::default())
            .unwrap()
            .host_messages
            .len(),
        1
    );
    assert_eq!(sim.setup.as_ref().unwrap().state.delivered_through, 0);
    sim.decode_checkpoint(&bytes).unwrap();
    drop(rescue);
    assert!(sim.decode_checkpoint(&stale).is_err());
    sim.decode_checkpoint(&bytes).unwrap();
}
#[test]
#[cfg(feature = "simnet")]
fn chaos_uses_the_selected_predictor_for_one_shot_messages() {
    let mut source = portable();
    source.queue_fixed_message(Command(7)).unwrap();
    let one_shot = source.local_frame(Default::default()).unwrap();
    let rows = vec![[QuantizedInputFrame::default(), one_shot]; 32];
    let test = crate::sync_test::SyncTest::new(52, rows.len());
    let repeated = test.run_chaos(portable, &rows).unwrap();
    let stripped = test
        .run_chaos_with(portable, &rows, &crate::input::NaraInputPredictor)
        .unwrap();
    assert_eq!(stripped.planned_restores, 2);
    assert!(stripped.rollback_count > repeated.rollback_count);
    test.compare(&repeated.direct, &stripped.direct).unwrap();
}

#[test]
fn bad_message_tail_never_injects_the_valid_prefix() {
    let mut sim = portable();
    let before = sim.state_digest().unwrap();
    sim.queue_fixed_message(Command(7)).unwrap();
    let mut input = sim.local_frame(Default::default()).unwrap();
    input.host_messages.push(input.host_messages[0].clone());
    input.host_messages[1].payload.push(0);
    assert!(sim.step_standalone(BeforeFrame(0), &[input]).is_err());
    assert_eq!(before, sim.state_digest().unwrap());
}
#[test]
fn admission_checks_real_clock_and_codec() {
    use crate::rooms::{ArenaBackend, SettlementCoordinator};
    for clock in [true, false] {
        let mut sim = portable();
        let mut setup = sim.setup.take().unwrap();
        if clock {
            sim.dt = std::time::Duration::from_millis(16);
            setup.manifest.fixed_dt_nanos = 16_000_000;
        } else {
            setup.manifest.input_layout_version = 2;
        }
        assert!(
            sim.register_host(
                &setup.manifest,
                &mut SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0)
            )
            .is_err()
        );
        assert!(sim.enable_portable(setup).is_err());
    }
}
#[cfg(all(feature = "baryx-2d", feature = "baryx-3d"))]
#[test]
fn portable_audit_detects_live_physics_inputs_added_after_registration() {
    use nara_physics2d::{CharacterState2d, ExternalForce2d};
    use nara_physics3d::{CharacterState3d, VehicleWheelState3d};
    let mut sim = portable();
    sim.runner_mut().app_mut().world_mut().unwrap().spawn((
        ExternalForce2d {
            torque: 3.,
            ..Default::default()
        },
        CharacterState2d::default(),
        CharacterState3d::default(),
        VehicleWheelState3d {
            active: true,
            ..Default::default()
        },
    ));
    let audit = sim.runner().coverage_audit();
    for name in [
        "ExternalForce2d",
        "CharacterState2d",
        "CharacterState3d",
        "VehicleWheelState3d",
    ] {
        assert!(
            audit
                .missing_portable_participants
                .iter()
                .any(|id| id.ends_with(name))
        );
    }
    assert!(sim.encode_checkpoint(&mut Vec::new()).is_err());
}

#[test]
fn retiring_preflight_failure_keeps_the_published_world() {
    let mut sim = portable();
    let mut slot = None;
    sim.capture(&mut slot).unwrap();
    let mut bytes = vec![];
    let mut next = portable();
    next.step_standalone(BeforeFrame(0), &[]).unwrap();
    next.encode_checkpoint(&mut bytes).unwrap();
    sim.runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .remove_resource::<nara_input::ActionBuffer>();
    sim.decode_checkpoint(&bytes).unwrap();
    let digest = sim.state_digest().unwrap();
    assert!(sim.restore(slot.as_ref().unwrap()).is_err());
    assert_eq!(sim.state_digest().unwrap(), digest);
    assert_eq!(sim.restore_generation(), 1);
    sim.recycle_slot(&mut slot);
}

#[test]
fn framework_exit_source_is_reserved_at_both_settlement_registration_points() {
    use crate::participant::{SettledHostEffect, SettlementHook};
    struct Exit;
    impl SettlementHook for Exit {
        fn id(&self) -> &'static str {
            "custom"
        }
        fn source(&self) -> &'static str {
            "nara.exit"
        }
        fn settle(
            &self,
            _: &mut World,
            _: u64,
            _: u64,
            _: AuthorityDomain,
        ) -> Result<Vec<SettledHostEffect>, NetError> {
            unreachable!()
        }
    }
    assert!(runner().unwrap().register_settlement(Exit).is_err());
    let mut coordinator =
        crate::rooms::SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0);
    assert!(coordinator.register(Box::new(Exit)).is_err());
}

#[test]
fn closed_tick_gate_preserves_messages_and_boundary_for_retry() {
    #[derive(nara_ecs::Resource)]
    struct Closed;
    let mut sim = portable();
    let app = sim.runner_mut().app_mut();
    app.add_fixed_tick_gate(|world| !world.contains_resource::<Closed>());
    app.insert_resource(Closed).unwrap();
    sim.queue_fixed_message(Command(53)).unwrap();
    let input = sim.local_frame(Default::default()).unwrap();
    assert!(matches!(
        sim.step_standalone(BeforeFrame(0), std::slice::from_ref(&input)),
        Err(NetError::FixedTickBlocked)
    ));
    assert_eq!(sim.tick().unwrap(), BeforeFrame(0));
    assert!(
        sim.runner()
            .app()
            .world()
            .resource::<Messages<Command>>()
            .is_empty()
    );
    sim.runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .remove_resource::<Closed>();
    sim.step_standalone(BeforeFrame(0), &[input]).unwrap();
    let commands = sim
        .runner()
        .app()
        .world()
        .resource::<FixedEventLog<Command>>()
        .at(1);
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].0, 53);
}

#[derive(Clone, PartialEq, nara_ecs::Resource)]
struct Counter(u32);

struct Owner(std::any::TypeId);
impl CheckpointParticipant for Owner {
    fn id(&self) -> &'static str {
        "owner"
    }
    fn covers_resource(&self) -> Option<std::any::TypeId> {
        Some(self.0)
    }
    fn capture_into(&self, _: &mut World, _: &mut ParticipantSlot) -> Result<(), NetError> {
        unreachable!()
    }
    fn preflight_restore(&self, _: &World, _: &dyn Any) -> Result<(), NetError> {
        unreachable!()
    }
    fn restore(&self, _: &mut World, _: &dyn Any) -> Result<(), NetError> {
        unreachable!()
    }
    fn recycle(&self, _: &mut World, _: &mut ParticipantSlot) {
        unreachable!()
    }
    fn digest(&self, _: &World, _: &mut CanonicalDigest) -> Result<(), NetError> {
        Ok(())
    }
}
struct Hook(&'static str);
impl crate::participant::SettlementHook for Hook {
    fn id(&self) -> &'static str {
        self.0
    }
    fn settle(
        &self,
        _: &mut World,
        _: u64,
        _: u64,
        _: AuthorityDomain,
    ) -> Result<Vec<NaraEffect>, NetError> {
        Ok(vec![])
    }
}
impl crate::participant::PortableParticipant for Hook {
    fn section_id(&self) -> &'static str {
        self.0
    }
    fn export(&self, _: &World) -> Result<Vec<u8>, NetError> {
        Ok(vec![])
    }
    fn import(&self, _: &mut World, _: &[u8]) -> Result<(), NetError> {
        Ok(())
    }
}

#[test]
fn failed_resource_claims_leave_coverage_and_digest_unchanged() {
    use std::any::TypeId;
    let mut sim = portable();
    let r = sim.runner_mut();
    let audit = r.coverage_audit();
    let digest = r.canonical_digest().unwrap();
    assert!(matches!(
        r.register_resource::<Counter>("", |_, _| Ok(())),
        Err(NetError::InvalidConfig(_))
    ));
    assert!(matches!(
        r.register_resource_checkpoint::<Counter, _>("", |c| c.0, |_, _| {}, |_, _| Ok(())),
        Err(NetError::InvalidConfig(_))
    ));
    assert!(matches!(
        r.register_resource::<RollbackRng>("rng", |_, _| Ok(())),
        Err(NetError::InvalidConfig(_))
    ));
    assert!(matches!(
        r.register_participant(Owner(TypeId::of::<RollbackRng>())),
        Err(NetError::InvalidConfig(_))
    ));
    assert_eq!(r.coverage_audit(), audit);
    assert_eq!(r.canonical_digest().unwrap(), digest);
    r.require_coverage(true).unwrap();
    r.register_resource::<Counter>("counter", |_, _| Ok(()))
        .unwrap();
    let audit = r.coverage_audit();
    assert!(matches!(
        r.register_resource::<Counter>("duplicate", |_, _| Ok(())),
        Err(NetError::InvalidConfig(_))
    ));
    assert!(matches!(
        r.register_participant(Owner(TypeId::of::<Counter>())),
        Err(NetError::InvalidConfig(_))
    ));
    assert_eq!(r.coverage_audit(), audit);
    let mut other = runner().unwrap();
    other
        .register_participant(Owner(TypeId::of::<Counter>()))
        .unwrap();
    assert!(matches!(
        other.register_resource::<Counter>("other", |_, _| Ok(())),
        Err(NetError::InvalidConfig(_))
    ));
    assert!(matches!(
        other.register_resource_checkpoint::<Counter, _>(
            "other",
            |c| c.0,
            |_, _| {},
            |_, _| Ok(())
        ),
        Err(NetError::InvalidConfig(_))
    ));
}

#[test]
fn live_snapshots_lock_every_registration_path_until_recycled() {
    #[derive(nara_ecs::Component, Clone, PartialEq, nara_reflect::Schema)]
    #[schema(id = "test.Late", version = 1)]
    struct Late {
        value: u32,
    }
    let mut app = App::new();
    app.add_plugins(InputPlugin)
        .unwrap()
        .add_rollback_message::<Command>()
        .unwrap()
        .insert_fixed_state(0u32)
        .unwrap();
    let mut sim =
        NaraSimulation::<QuantizedInputFrame>::new(RollbackWorldRunner::new(app).unwrap()).unwrap();
    let r = sim.runner_mut();
    let snapshot = r.capture_checkpoint().unwrap();
    let audit = r.coverage_audit();
    let root = r.canonical_digest().unwrap();
    assert!(r.register_component::<Late>().is_err());
    assert!(
        r.register_resource::<Counter>("counter", |_, _| Ok(()))
            .is_err()
    );
    assert!(
        r.register_resource_checkpoint::<Counter, _>("counter", |c| c.0, |_, _| {}, |_, _| Ok(()))
            .is_err()
    );
    assert!(
        r.register_fixed_state::<u32>("phase", |_, _| Ok(()))
            .is_err()
    );
    assert!(r.register_digest("extra", |_, _| Ok(())).is_err());
    assert!(
        r.register_participant(Owner(std::any::TypeId::of::<Counter>()))
            .is_err()
    );
    assert!(r.register_settlement(Hook("effects")).is_err());
    assert!(r.register_portable(Hook("portable")).is_err());
    assert!(sim.register_message::<Command>(1, "command").is_err());
    assert_eq!(sim.runner().coverage_audit(), audit);
    assert_eq!(sim.runner().canonical_digest().unwrap(), root);
    sim.runner_mut().recycle_checkpoint(snapshot);
    sim.register_message::<Command>(1, "command").unwrap();
    sim.runner_mut()
        .register_component::<Late>()
        .unwrap()
        .register_fixed_state::<u32>("phase", |_, _| Ok(()))
        .unwrap();
}

#[test]
fn failed_host_registration_is_atomic_and_preserves_all_hooks() {
    use crate::rooms::{ArenaBackend, SettlementCoordinator};
    let mut sim = portable();
    let mut coordinator = SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0);
    coordinator.register(Box::new(Hook("b"))).unwrap();
    for id in ["a", "b", "c"] {
        sim.runner_mut().register_settlement(Hook(id)).unwrap();
    }
    let manifest = sim.setup.as_ref().unwrap().manifest.clone();
    assert!(sim.register_host(&manifest, &mut coordinator).is_err());
    assert_eq!(
        sim.runner().hooks.keys().copied().collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    // Retrying against the conflicting coordinator must still fail atomically.
    assert!(sim.register_host(&manifest, &mut coordinator).is_err());
    // A clean coordinator receives all three hooks atomically.
    let mut clean = SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0);
    sim.register_host(&manifest, &mut clean).unwrap();
    assert!(sim.runner().hooks.is_empty());
    for id in ["a", "b", "c"] {
        assert!(clean.register(Box::new(Hook(id))).is_err());
    }
}

#[test]
fn partial_multi_seat_commit_allows_later_message_claim_on_same_frame() {
    use nara_input::InputSeatId;
    let mut sim = portable();
    sim.queue_fixed_message(Command(7)).unwrap();
    let seat0 = sim.sample_local(0, &[InputSeatId::new(0)]).unwrap();
    let seat1 = sim.sample_local(0, &[InputSeatId::new(1)]).unwrap();
    assert_eq!(seat0.host_messages.len(), 1);
    assert!(seat1.host_messages.is_empty());
    sim.commit_local_at(&seat0, InputSeatId::new(0), BeforeFrame(0))
        .unwrap();
    sim.queue_fixed_message(Command(8)).unwrap();
    let seat2 = sim.sample_local(0, &[InputSeatId::new(2)]).unwrap();
    assert_eq!(seat2.host_messages.len(), 1);
    sim.commit_local_at(&seat2, InputSeatId::new(2), BeforeFrame(0))
        .unwrap();
    sim.commit_local_at(&seat1, InputSeatId::new(1), BeforeFrame(0))
        .unwrap();
}

#[cfg(target_pointer_width = "64")]
#[test]
fn seat_overflow_cannot_confirm_the_primary_seat() {
    use crate::rooms::ArenaBackend;
    let mut sim = portable();
    sim.queue_fixed_message(Command(4)).unwrap();
    let input = sim.local_frame(Default::default()).unwrap();
    assert!(
        sim.local_committed_at(&input, 1usize << 32, BeforeFrame(0))
            .is_err()
    );
    sim.local_committed_at(&input, 0, BeforeFrame(0)).unwrap();
}

#[test]
fn live_snapshots_also_freeze_host_and_portable_setup() {
    use crate::rooms::{ArenaBackend, SettlementCoordinator};
    let mut sim = portable();
    let setup = sim.setup.take().unwrap();
    let snapshot = sim.runner_mut().capture_checkpoint().unwrap();
    let mut coordinator = SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0);
    assert!(
        sim.register_host(&setup.manifest, &mut coordinator)
            .is_err()
    );
    assert!(sim.enable_portable(setup).is_err());
    sim.runner_mut().recycle_checkpoint(snapshot);
}
