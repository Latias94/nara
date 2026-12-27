use super::{CanonicalDigest, NaraSimulation, RollbackRng, RollbackWorldRunner, StagedEffects};
use crate::{
    NetError,
    input::NetworkInput,
    portable::{NARA_PORTABLE_V1, PortableEnvelope, PortableEnvelopeLimits, PortableState},
    schema::{EntityIdentityRecord, HostManifest},
};
use nara_app::FixedClockSnapshot;
use nara_ecs::Resource;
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
        if self.dt.as_nanos() != setup.manifest.fixed_dt_nanos as u128
            || self.runner.portable.contains_key(BUILTIN)
        {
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
            identities: e.state.identities,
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
        let old = std::mem::replace(&mut self.runner, candidate);
        if std::sync::Arc::strong_count(&old.owner) > 1 {
            self.retiring = Some(old)
        }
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
        if e.state.anchor != policy.anchor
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
