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
    source.step(BeforeFrame(0), &[input]).unwrap();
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
    sim.step(BeforeFrame(0), &[]).unwrap();
    mode.store(2, Ordering::Relaxed);
    assert!(sim.restore(slot.as_ref().unwrap()).is_err());
    assert_eq!(sim.tick().unwrap(), BeforeFrame(1));
    mode.store(0, Ordering::Relaxed);
    sim.restore(slot.as_ref().unwrap()).unwrap();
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
