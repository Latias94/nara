use super::{CanonicalDigest, NaraSimulation, RollbackRng, RollbackWorldRunner, StagedEffects};
use crate::{
    NetError,
    input::NetworkInput,
    portable::{NARA_PORTABLE_V1, PortableEnvelope, PortableEnvelopeLimits, PortableState},
    schema::{EntityIdentityRecord, HostManifest},
};
use nara_app::FixedClockSnapshot;
use nara_ecs::{Entity, Resource, World};
use nara_input::{ActionBuffer, FixedActionState, InputSeatId, RecordedActions};
use nara_scene_data::spatial::WorldOriginOffset3d;
use reelback_core::{BeforeFrame, CheckpointAnchor, PortableCheckpoint, RollbackBackend};
use std::time::Duration;

/// Authoritative incarnations and predictive spawn counters are branch state.
#[derive(Default, Clone, PartialEq, Eq, Resource)]
pub struct NetworkBindings {
    pub identities: Vec<EntityIdentityRecord>,
    pub next_spawn: u64,
}
impl NetworkBindings {
    pub(super) fn digest(&self, d: &mut CanonicalDigest) -> Result<(), NetError> {
        if self
            .identities
            .windows(2)
            .any(|pair| pair[0].entity.network_id >= pair[1].entity.network_id)
        {
            return Err(NetError::InvalidConfig(
                "network identities must be unique and sorted",
            ));
        }
        d.push_u64(self.next_spawn);
        d.push_u64(self.identities.len() as u64);
        for i in &self.identities {
            d.push_u64(i.entity.network_id.get());
            d.push_u32(i.entity.spawn_incarnation);
            d.push_u64(i.spawn_gen);
            d.push_u32(i.authority_epoch);
            d.push_bool(i.spawn_key.is_some());
            if let Some(k) = i.spawn_key {
                d.push_u32(k.owner_session.index);
                d.push_u32(k.owner_session.generation);
                d.push_u32(k.input_command_id);
                d.push_u32(k.emitter_id.into());
                d.push_u32(k.emission_ordinal.into());
                d.push_u64(k.archetype_schema_id.0);
            }
        }
        Ok(())
    }
}
type RunnerFactory = dyn Fn(&PortableState) -> Result<RollbackWorldRunner, NetError>;

/// Build a fully configured, independent runner. The factory owns game content and topology.
pub struct PortableSetup {
    pub manifest: HostManifest,
    pub state: PortableState,
    pub limits: PortableEnvelopeLimits,
    pub factory: Box<RunnerFactory>,
}
impl PortableSetup {
    /// Canonical topology identity for host portable sections, including physics bindings.
    pub fn entity_key(world: &World, entity: Entity) -> Result<[u8; 17], NetError> {
        if world.get::<super::RollbackLocal>(entity).is_some() {
            return Err(NetError::PortableCheckpoint(
                "rollback-local entity cannot carry a portable identity".into(),
            ));
        }
        super::topology::identity(world, entity)
    }

    /// Index identified simulation entities once per candidate import, including disabled ones.
    pub fn entity_map(
        world: &World,
    ) -> Result<std::collections::BTreeMap<[u8; 17], Entity>, NetError> {
        let mut map = std::collections::BTreeMap::new();
        for row in world.archetypes().iter().flat_map(|a| a.entities()) {
            let e = row.id();
            if world.get::<super::RollbackLocal>(e).is_some() {
                continue;
            }
            if let Some(key) = super::topology::optional_identity(world, e)?
                && map.insert(key, e).is_some()
            {
                return Err(NetError::PortableCheckpoint(
                    "duplicate portable entity identity".into(),
                ));
            }
        }
        Ok(map)
    }
}

const BUILTIN: &str = "nara.fixed.v1";
#[derive(serde::Serialize, serde::Deserialize)]
struct FixedSection {
    actions: RecordedActions,
    pending: Vec<(u32, String, Duration)>,
    origin: Option<([f64; 3], u64, [f32; 3])>,
    next_spawn: u64,
    topology: Vec<super::topology::Node>,
}
fn invalid() -> NetError {
    NetError::PortableCheckpoint("incompatible Nara checkpoint".into())
}
impl<I: NetworkInput> NaraSimulation<I> {
    pub fn enable_portable(&mut self, setup: PortableSetup) -> Result<(), NetError> {
        self.runner.require_coverage(true)?;
        setup.state.validate_mode(&setup.manifest)?;
        self.validate_manifest(&setup.manifest)?;
        if self.runner.portable.contains_key(BUILTIN) {
            return Err(invalid());
        }
        self.setup = Some(setup);
        Ok(())
    }
}
impl<I: NetworkInput> PortableCheckpoint for NaraSimulation<I> {
    type Error = NetError;
    fn checkpoint_format_tag(&self) -> &'static [u8] {
        NARA_PORTABLE_V1
    }
    fn encode_checkpoint(&self, out: &mut Vec<u8>) -> Result<BeforeFrame, NetError> {
        self.encode_at(out, None)
    }
    fn decode_checkpoint(&mut self, bytes: &[u8]) -> Result<BeforeFrame, NetError> {
        self.release_retired();
        if self.is_tainted() || self.retiring.is_some() {
            return Err(invalid());
        }
        let setup = self.setup.as_ref().ok_or_else(invalid)?;
        let e = PortableEnvelope::decode(bytes, setup.limits)?;
        e.state.verify_handoff(
            setup.state.match_id,
            setup.state.domain,
            setup.state.delivered_through,
        )?;
        if e.manifest_digest != setup.manifest.digest()?
            || e.clock.timestep != self.dt
            || e.state.anchor.basis != setup.state.anchor.basis
        {
            return Err(invalid());
        }
        let clock = FixedClockSnapshot::try_from_parts(e.clock)?;
        let mut candidate = (setup.factory)(&e.state)?;
        for (&tag, codec) in &self.codecs {
            (codec.install)(&mut candidate, tag, codec.key)?
        }
        candidate.require_coverage(true)?;
        if candidate.portable.keys().ne(self.runner.portable.keys())
            || e.sections.len() != candidate.portable.len() + 1
        {
            return Err(invalid());
        }
        let fixed = e
            .sections
            .iter()
            .find(|(id, _)| id == BUILTIN)
            .ok_or_else(invalid)?;
        let (f, tail) = postcard::take_from_bytes::<FixedSection>(&fixed.1)?;
        if !tail.is_empty() {
            return Err(invalid());
        }
        f.actions.validate()?;
        // The active host owns settlement hooks outside branch state.
        if self.runner.hooks.is_empty() {
            candidate.hooks.clear();
        }
        let app = candidate.app_mut();
        app.import_fixed_clock(clock)?;
        let w = app.world_mut()?;
        w.insert_resource(StagedEffects::default());
        w.insert_resource(NetworkBindings {
            identities: e.state.identities.clone(),
            next_spawn: f.next_spawn,
        });
        w.insert_resource(RollbackRng(nara_core::DeterministicRng::from_state(
            e.state.rng,
        )));
        w.resource_mut::<FixedActionState>().restore(&f.actions);
        let mut buffer = ActionBuffer::default();
        for (seat, a, t) in f.pending {
            buffer.record_for_seat(InputSeatId::new(seat), a, t)
        }
        w.resource_mut::<ActionBuffer>().restore(&buffer.snapshot());
        if let Some((accumulated_offset, generation, last)) = f.origin {
            w.insert_resource(WorldOriginOffset3d {
                accumulated_offset,
                generation,
                last_delta: last.into(),
            })
        } else {
            w.remove_resource::<WorldOriginOffset3d>();
        }
        let w = candidate.app.world_mut()?;
        for (id, b) in e.sections {
            if id != BUILTIN {
                let p = candidate.portable.get(id.as_str()).ok_or_else(invalid)?;
                p.import(w, &b)?
            }
        }
        super::topology::install(&mut candidate, f.topology, setup.limits.entities)?;
        if candidate.app().capture_fixed_clock()? != clock
            || candidate.canonical_digest()? != e.canonical_digest
        {
            return Err(invalid());
        }
        self.install_candidate(candidate, e.state);
        self.generation = self.generation.saturating_add(1);
        Ok(BeforeFrame(e.clock.tick))
    }
}

impl<I: NetworkInput> NaraSimulation<I> {
    pub(crate) fn verify_arena_checkpoint(
        &self,
        bytes: &[u8],
        policy: &crate::rooms::ArenaRosterPolicy<I>,
    ) -> Result<(), NetError> {
        let setup = self.setup.as_ref().ok_or_else(invalid)?;
        let e = PortableEnvelope::decode(bytes, setup.limits)?;
        if policy.delivered_through != policy.frame.get()
            || e.state.anchor != policy.anchor
            || e.state.delivered_through != policy.delivered_through
            || e.clock.tick != policy.frame.get()
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub(crate) fn encode_at(
        &self,
        out: &mut Vec<u8>,
        boundary: Option<(CheckpointAnchor, u64)>,
    ) -> Result<BeforeFrame, NetError> {
        let setup = self.setup.as_ref().ok_or_else(invalid)?;
        self.runner.require_coverage(true)?;
        let app = self.runner.app();
        let world = app.world();
        let bindings = world
            .get_resource::<NetworkBindings>()
            .ok_or_else(invalid)?;
        let mut state = setup.state.clone();
        if let Some((anchor, delivered)) = boundary {
            state.anchor = anchor;
            state.delivered_through = delivered;
        }
        state.rng = world.resource::<RollbackRng>().0.state();
        state.identities.clone_from(&bindings.identities);
        let mut e = PortableEnvelope::capture(
            app,
            &setup.manifest,
            state,
            self.state_digest()?,
            &self
                .runner
                .portable
                .values()
                .map(|p| p.as_ref())
                .collect::<Vec<_>>(),
        )?;
        if e.clock.timestep != self.dt {
            return Err(invalid());
        }
        let fixed = FixedSection {
            actions: world.resource::<FixedActionState>().snapshot(),
            pending: world
                .resource::<ActionBuffer>()
                .snapshot()
                .presses()
                .map(|(s, a, t)| (s.get(), a.to_owned(), t))
                .collect(),
            origin: world
                .get_resource::<WorldOriginOffset3d>()
                .map(|o| (o.accumulated_offset, o.generation, o.last_delta.to_array())),
            next_spawn: bindings.next_spawn,
            topology: super::topology::capture(&self.runner, setup.limits.entities)?,
        };
        e.sections
            .push((BUILTIN.into(), postcard::to_stdvec(&fixed)?));
        e.sections.sort_by(|a, b| a.0.cmp(&b.0));
        let bytes = e.encode(setup.limits)?;
        out.clear();
        out.extend(bytes);
        Ok(BeforeFrame(e.clock.tick))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        input::QuantizedInputFrame,
        participant::{AuthorityDomain, PortableParticipant},
        rollback::RollbackIdentity,
        schema::NetMode,
    };
    use nara_app::{App, FixedBytes, FixedCheckpoint, FixedTime};
    use nara_ecs::{Component, Disabled, On, ResMut, bevy_ecs::lifecycle::Insert};
    use nara_input::InputPlugin;
    use nara_scene_data::{DespawnAfter, EntityIdentity, spatial::SpatialPlugin};
    use reelback::wire::SchemaFingerprint;
    use reelback_core::EntityKey;

    const DT: Duration = Duration::from_millis(16);
    #[derive(Component, Clone, PartialEq)]
    struct Claim;
    impl FixedCheckpoint for Claim {
        const KEY: &'static str = "test.claim";
        fn same_fixed_state(&self, saved: &Self) -> bool {
            self == saved
        }
        fn encode(&self, w: &World, owner: Entity, out: &mut FixedBytes<'_>) {
            out.flag(w.get::<Disabled>(owner).is_some());
        }
    }
    #[derive(Resource, Default)]
    struct Inserts(u32);
    struct Claims;
    impl PortableParticipant for Claims {
        fn section_id(&self) -> &'static str {
            "claims"
        }
        fn covered_checkpoint_keys(&self) -> &'static [&'static str] {
            &[Claim::KEY]
        }
        fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
            let owner = crate::rollback::scope::entities_with::<Claim>(world)
                .next()
                .ok_or_else(invalid)?;
            Ok(PortableSetup::entity_key(world, owner)?.to_vec())
        }
        fn import(&self, w: &mut World, bytes: &[u8]) -> Result<(), NetError> {
            let key: [u8; 17] = bytes.try_into().map_err(|_| invalid())?;
            let owner = *PortableSetup::entity_map(w)?
                .get(&key)
                .ok_or_else(invalid)?;
            assert!(w.get::<Disabled>(owner).is_none());
            w.entity_mut(owner).insert((Claim, Disabled));
            Ok(())
        }
    }

    fn runner(reverse: bool) -> RollbackWorldRunner {
        let mut app = App::new();
        app.add_plugins((InputPlugin, SpatialPlugin)).unwrap();
        app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
        app.register_fixed_checkpoint::<Claim>().unwrap();
        let world = app.world_mut().unwrap();
        world.init_resource::<Inserts>();
        world.add_observer(|_: On<Insert<Disabled>>, mut count: ResMut<Inserts>| count.0 += 1);
        for index in if reverse { [2, 1, 0] } else { [0, 1, 2] } {
            if index == 2 {
                let mut owner =
                    world.spawn(RollbackIdentity(EntityKey::try_from_raw(42, 7).unwrap()));
                if !reverse {
                    owner.insert((Claim, Disabled));
                }
            } else {
                world.spawn((
                    EntityIdentity(nara_core::EntityUuid::try_from_bytes([index + 1; 16]).unwrap()),
                    DespawnAfter::new(DT * (10 + u32::from(index))).with_fixed_time(true),
                ));
            }
        }
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        runner.register_portable(Claims).unwrap();
        runner
    }

    #[test]
    fn spatial_timers_and_host_claims_survive_reordered_portable_import() {
        let mut sim = NaraSimulation::<QuantizedInputFrame>::new(runner(false)).unwrap();
        sim.enable_portable(PortableSetup {
            manifest: HostManifest {
                mode: NetMode::Arena,
                fixed_dt_nanos: DT.as_nanos() as u64,
                seed: 11,
                input_layout_version: 1,
                max_seats: 2,
                schema_fingerprint: SchemaFingerprint([0; 32]),
                content_digest: [1; 32],
                ai_nav_digest: [2; 32],
                dictionary_digest: [3; 32],
                quantization_version: 1,
                physics_backend_tag: 0,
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
            factory: Box::new(|_| Ok(runner(true))),
        })
        .unwrap();
        sim.step(BeforeFrame(0), &[]).unwrap();
        sim.step(BeforeFrame(1), &[]).unwrap();
        let digest = sim.state_digest().unwrap();
        let before = PortableSetup::entity_map(sim.runner().app().world()).unwrap();
        let mut bytes = vec![];
        sim.encode_checkpoint(&mut bytes).unwrap();
        assert_eq!(sim.decode_checkpoint(&bytes).unwrap(), BeforeFrame(2));
        assert_eq!(sim.state_digest().unwrap(), digest);
        let world = sim.runner().app().world();
        assert_eq!(world.resource::<Inserts>().0, 1);
        let after = PortableSetup::entity_map(world).unwrap();
        assert_ne!(before, after);
        assert_eq!(after.len(), 3);
        for (key, entity) in after {
            if key[0] == 0 {
                let timer = world.get::<DespawnAfter>(entity).unwrap().timer();
                assert_eq!(timer.elapsed(), DT * 2);
                assert_eq!(timer.duration(), DT * (9 + u32::from(key[1])));
            } else {
                assert!(world.get::<Claim>(entity).is_some());
            }
        }
        let mut restored = vec![];
        sim.encode_checkpoint(&mut restored).unwrap();
        assert_eq!(bytes, restored);
    }
}
