//! Portable state is installed into a disposable application before publication.
use crate::{
    NetError,
    participant::{AuthorityDomain, PortableParticipant},
    schema::{EntityIdentityRecord, HostManifest, Reader, put_entity},
};
use nara_app::{App, FixedCatchUpPolicy, FixedClockParts, FixedClockSnapshot, ScaledTimeRemainder};
use reelback_core::{
    BeforeFrame, CheckpointAnchor, ChecksumBasis, SessionId, SpawnKey, wire::ComponentId,
};
use std::{num::NonZeroU32, time::Duration};
pub const NARA_PORTABLE_V1: &[u8; 8] = b"NARANET1";
#[derive(Clone, Copy)]
pub struct PortableEnvelopeLimits {
    pub total_bytes: usize,
    pub section_bytes: usize,
    pub sections: u16,
    pub entities: u32,
}
impl Default for PortableEnvelopeLimits {
    fn default() -> Self {
        Self {
            total_bytes: 8 << 20,
            section_bytes: 5 << 20,
            sections: 128,
            entities: 65536,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableState {
    pub match_id: u64,
    pub domain: AuthorityDomain,
    pub delivered_through: u64,
    pub anchor: CheckpointAnchor,
    pub rng: [u64; 4],
    pub identities: Vec<EntityIdentityRecord>,
}
pub struct PortableEnvelope {
    pub state: PortableState,
    pub clock: FixedClockParts,
    pub canonical_digest: [u8; 32],
    pub manifest_digest: [u8; 32],
    pub sections: Vec<(String, Vec<u8>)>,
}
fn bad() -> NetError {
    NetError::PortableCheckpoint("invalid portable envelope".into())
}
fn clock_bytes(c: FixedClockParts, o: &mut Vec<u8>) {
    for d in [
        c.timestep,
        c.pending,
        c.delta,
        c.elapsed,
        c.discarded_this_frame,
    ] {
        o.extend(d.as_secs().to_le_bytes());
        o.extend(d.subsec_nanos().to_le_bytes())
    }
    for n in [
        c.max_steps_per_frame.get(),
        c.max_debt_steps.get(),
        c.steps_this_frame,
        c.unfinished_steps,
    ] {
        o.extend(n.to_le_bytes())
    }
    for w in c.scaled_remainder.words() {
        o.extend(w.to_le_bytes())
    }
    o.extend(c.tick.to_le_bytes());
    o.push(u8::from(
        c.catch_up_policy == FixedCatchUpPolicy::PreserveDebt,
    ));
    o.push(u8::from(c.capped_this_frame))
}
fn clock_read(r: &mut Reader<'_>) -> Result<FixedClockParts, NetError> {
    let mut duration = || {
        let s = r.u64()?;
        let n = r.u32()?;
        if n >= 1_000_000_000 {
            return Err(bad());
        }
        Ok(Duration::new(s, n))
    };
    let c = FixedClockParts {
        timestep: duration()?,
        pending: duration()?,
        delta: duration()?,
        elapsed: duration()?,
        discarded_this_frame: duration()?,
        max_steps_per_frame: NonZeroU32::new(r.u32()?).ok_or_else(bad)?,
        max_debt_steps: NonZeroU32::new(r.u32()?).ok_or_else(bad)?,
        steps_this_frame: r.u32()?,
        unfinished_steps: r.u32()?,
        scaled_remainder: ScaledTimeRemainder::from_words([r.u64()?, r.u64()?, r.u64()?])
            .ok_or_else(bad)?,
        tick: r.u64()?,
        catch_up_policy: match r.u8()? {
            0 => FixedCatchUpPolicy::DiscardExcess,
            1 => FixedCatchUpPolicy::PreserveDebt,
            _ => return Err(bad()),
        },
        capped_this_frame: match r.u8()? {
            0 => false,
            1 => true,
            _ => return Err(bad()),
        },
    };
    FixedClockSnapshot::try_from_parts(c)?;
    Ok(c)
}
impl PortableState {
    /// Refuse a stale delivery boundary even when the checkpoint digest is valid.
    pub fn verify_handoff(
        &self,
        match_id: u64,
        domain: AuthorityDomain,
        minimum_delivered: u64,
    ) -> Result<(), NetError> {
        if self.match_id != match_id
            || self.domain != domain
            || self.delivered_through < minimum_delivered
        {
            return Err(NetError::PortableCheckpoint(
                "wrong match, authority or delivery rewind".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn validate_mode(&self, manifest: &HostManifest) -> Result<(), NetError> {
        use crate::schema::NetMode;
        let expected = match self.domain {
            AuthorityDomain::ArenaCommitted => NetMode::Arena,
            AuthorityDomain::AuthoritativeServer
            | AuthorityDomain::AuthoritativeClientAllScopes => NetMode::Authoritative,
            AuthorityDomain::RelayOwner { .. } => NetMode::Relay,
        };
        if expected != manifest.mode {
            return Err(NetError::ManifestMismatch("authority domain".into()));
        }
        Ok(())
    }
}
impl PortableEnvelope {
    pub fn capture(
        app: &App,
        manifest: &HostManifest,
        state: PortableState,
        canonical_digest: [u8; 32],
        participants: &[&dyn PortableParticipant],
    ) -> Result<Self, NetError> {
        state.validate_mode(manifest)?;
        if app.is_checkpoint_tainted() {
            return Err(bad());
        }
        let mut sections = vec![];
        for p in participants {
            sections.push((p.section_id().to_owned(), p.export(app.world())?))
        }
        Ok(Self {
            state,
            clock: app.capture_fixed_clock()?.parts(),
            canonical_digest,
            manifest_digest: manifest.digest()?,
            sections,
        })
    }
    fn validate(&self, l: PortableEnvelopeLimits) -> Result<(), NetError> {
        let s = &self.state;
        FixedClockSnapshot::try_from_parts(self.clock)?;
        if s.delivered_through > self.clock.tick
            || s.anchor.basis.origin_frame.get() > self.clock.tick
            || s.identities.len() > l.entities as usize
            || s.identities
                .windows(2)
                .any(|w| w[0].entity.network_id >= w[1].entity.network_id)
            || self.sections.len() > l.sections as usize
            || self.sections.windows(2).any(|w| w[0].0 >= w[1].0)
            || self.sections.iter().any(|(id, b)| {
                id.is_empty() || id.len() > 255 || b.len() > l.section_bytes.min(u32::MAX as usize)
            })
        {
            return Err(bad());
        }
        Ok(())
    }
    /// Entities and participant IDs are in strictly ascending canonical order.
    pub fn encode(&self, l: PortableEnvelopeLimits) -> Result<Vec<u8>, NetError> {
        self.validate(l)?;
        let mut o = NARA_PORTABLE_V1.to_vec();
        o.extend(self.manifest_digest);
        o.extend(self.canonical_digest);
        clock_bytes(self.clock, &mut o);
        let s = &self.state;
        o.extend(s.match_id.to_le_bytes());
        match s.domain {
            AuthorityDomain::ArenaCommitted => o.push(0),
            AuthorityDomain::AuthoritativeServer => o.push(1),
            AuthorityDomain::AuthoritativeClientAllScopes => o.push(2),
            AuthorityDomain::RelayOwner { epoch } => {
                o.push(3);
                o.extend(epoch.to_le_bytes())
            }
        }
        for v in [
            s.delivered_through,
            s.anchor.basis.token,
            s.anchor.basis.origin_frame.get(),
        ]
        .into_iter()
        .chain(s.rng)
        {
            o.extend(v.to_le_bytes())
        }
        o.extend(s.anchor.running_prefix);
        o.extend((s.identities.len() as u32).to_le_bytes());
        for i in &s.identities {
            put_entity(&mut o, i.entity);
            o.extend(i.spawn_gen.to_le_bytes());
            o.extend(i.authority_epoch.to_le_bytes());
            o.push(i.spawn_key.is_some() as u8);
            if let Some(k) = i.spawn_key {
                for v in [
                    k.owner_session.index,
                    k.owner_session.generation,
                    k.input_command_id,
                ] {
                    o.extend(v.to_le_bytes())
                }
                o.extend(k.emitter_id.to_le_bytes());
                o.extend(k.emission_ordinal.to_le_bytes());
                o.extend(k.archetype_schema_id.0.to_le_bytes())
            }
            if o.len() > l.total_bytes {
                return Err(bad());
            }
        }
        o.extend((self.sections.len() as u16).to_le_bytes());
        for (id, b) in &self.sections {
            o.push(id.len() as u8);
            o.extend(id.as_bytes());
            o.extend((b.len() as u32).to_le_bytes());
            if b.len() > l.total_bytes.saturating_sub(o.len()) {
                return Err(bad());
            }
            o.extend(b)
        }
        o.extend(*blake3::hash(&o).as_bytes());
        if o.len() > l.total_bytes {
            return Err(bad());
        }
        Ok(o)
    }
    pub fn decode(bytes: &[u8], l: PortableEnvelopeLimits) -> Result<Self, NetError> {
        if bytes.len() > l.total_bytes || bytes.len() < 32 {
            return Err(bad());
        }
        let (data, sum) = bytes.split_at(bytes.len() - 32);
        if blake3::hash(data).as_bytes() != sum {
            return Err(bad());
        }
        let mut r = Reader(data);
        if r.take(8)? != NARA_PORTABLE_V1 {
            return Err(bad());
        }
        let manifest_digest = r.array()?;
        let canonical_digest = r.array()?;
        let clock = clock_read(&mut r)?;
        let match_id = r.u64()?;
        let domain = match r.u8()? {
            0 => AuthorityDomain::ArenaCommitted,
            1 => AuthorityDomain::AuthoritativeServer,
            2 => AuthorityDomain::AuthoritativeClientAllScopes,
            3 => AuthorityDomain::RelayOwner { epoch: r.u64()? },
            _ => return Err(bad()),
        };
        let delivered_through = r.u64()?;
        let basis = ChecksumBasis {
            token: r.u64()?,
            origin_frame: BeforeFrame(r.u64()?),
        };
        let rng = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
        let anchor = CheckpointAnchor {
            basis,
            running_prefix: r.array()?,
        };
        let mut identities = vec![];
        let n = r.u32()?;
        if n > l.entities {
            return Err(bad());
        }
        for _ in 0..n {
            identities.push(EntityIdentityRecord {
                entity: r.entity()?,
                spawn_gen: r.u64()?,
                authority_epoch: r.u32()?,
                spawn_key: match r.u8()? {
                    0 => None,
                    1 => Some(SpawnKey {
                        owner_session: SessionId::new(r.u32()?, r.u32()?),
                        input_command_id: r.u32()?,
                        emitter_id: r.u16()?,
                        emission_ordinal: r.u16()?,
                        archetype_schema_id: ComponentId(r.u64()?),
                    }),
                    _ => return Err(bad()),
                },
            })
        }
        let mut sections = vec![];
        let count = r.u16()?;
        if count > l.sections {
            return Err(bad());
        }
        for _ in 0..count {
            let size = r.u8()?;
            let id = std::str::from_utf8(r.take(size as usize)?).map_err(|_| bad())?;
            let len = r.u32()? as usize;
            if len > l.section_bytes {
                return Err(bad());
            }
            sections.push((id.to_owned(), r.take(len)?.to_vec()))
        }
        r.finish()?;
        let result = Self {
            manifest_digest,
            canonical_digest,
            clock,
            state: PortableState {
                match_id,
                domain,
                delivered_through,
                anchor,
                rng,
                identities,
            },
            sections,
        };
        result.validate(l)?;
        Ok(result)
    }
}
/// The factory verifies match/domain policy and installs RNG and identity bindings
/// in a fresh world. No reference to the running world is needed.
pub fn import_into_candidate_app(
    bytes: &[u8],
    limits: PortableEnvelopeLimits,
    manifest: &HostManifest,
    frame: BeforeFrame,
    participants: &[&dyn PortableParticipant],
    factory: impl FnOnce(&PortableState) -> Result<App, NetError>,
    digest: impl FnOnce(&App) -> Result<[u8; 32], NetError>,
) -> Result<(App, PortableState), NetError> {
    let e = PortableEnvelope::decode(bytes, limits)?;
    e.state.validate_mode(manifest)?;
    if e.manifest_digest != manifest.digest()? {
        return Err(NetError::ManifestMismatch("checkpoint".into()));
    }
    if e.clock.tick != frame.get()
        || e.clock.timestep.as_nanos() != manifest.fixed_dt_nanos as u128
        || e.sections.len() != participants.len()
        || participants
            .iter()
            .zip(&e.sections)
            .any(|(p, (id, _))| p.section_id() != id)
    {
        return Err(bad());
    }
    let mut app = factory(&e.state)?;
    let snapshot = FixedClockSnapshot::try_from_parts(e.clock)?;
    app.import_fixed_clock(snapshot)?;
    for (p, (_, b)) in participants.iter().zip(e.sections) {
        p.import(app.world_mut()?, &b)?
    }
    if app.is_checkpoint_tainted()
        || app.capture_fixed_clock()? != snapshot
        || digest(&app)? != e.canonical_digest
    {
        return Err(bad());
    }
    Ok((app, e.state))
}
#[test]
fn candidate_is_atomic() {
    let mut app = App::new();
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let mut m = crate::schema::manifest::fixture();
    m.fixed_dt_nanos = clock.parts().timestep.as_nanos() as u64;
    let state = PortableState {
        match_id: 5,
        domain: AuthorityDomain::ArenaCommitted,
        delivered_through: 1,
        anchor: CheckpointAnchor {
            basis: Default::default(),
            running_prefix: [0; 32],
        },
        rng: [1; 4],
        identities: vec![],
    };
    let mut bytes = PortableEnvelope::capture(&app, &m, state, [1; 32], &[])
        .unwrap()
        .encode(Default::default())
        .unwrap();
    let run = |b: &[u8], d| {
        import_into_candidate_app(
            b,
            Default::default(),
            &m,
            BeforeFrame(1),
            &[],
            |_| Ok(App::new()),
            |_| Ok([d; 32]),
        )
    };
    assert_eq!(
        run(&bytes, 1).unwrap().0.capture_fixed_clock().unwrap(),
        clock
    );
    assert!(run(&bytes, 2).is_err());
    bytes[10] ^= 1;
    assert!(run(&bytes, 1).is_err());
    assert_eq!(app.capture_fixed_clock().unwrap(), clock);
}
#[test]
fn participant_failure_and_bounds_prevent_publication() {
    struct Section(bool);
    impl PortableParticipant for Section {
        fn section_id(&self) -> &'static str {
            "game.v1"
        }
        fn export(&self, _: &nara_ecs::World) -> Result<Vec<u8>, NetError> {
            Ok(vec![7; 8])
        }
        fn import(&self, w: &mut nara_ecs::World, bytes: &[u8]) -> Result<(), NetError> {
            assert_eq!(bytes, [7; 8]);
            w.spawn_empty();
            if self.0 {
                return Err(bad());
            }
            Ok(())
        }
    }
    let live = App::new();
    let mut m = crate::schema::manifest::fixture();
    m.fixed_dt_nanos = live
        .capture_fixed_clock()
        .unwrap()
        .parts()
        .timestep
        .as_nanos() as u64;
    let state = PortableState {
        match_id: 9,
        domain: AuthorityDomain::ArenaCommitted,
        delivered_through: 0,
        anchor: CheckpointAnchor {
            basis: ChecksumBasis::new(m.seed, BeforeFrame(0)),
            running_prefix: [1; 32],
        },
        rng: [2; 4],
        identities: vec![EntityIdentityRecord {
            entity: reelback_core::EntityKey::try_from_raw(1, 2).unwrap(),
            spawn_gen: 3,
            spawn_key: Some(SpawnKey {
                owner_session: SessionId::new(4, 5),
                input_command_id: 6,
                emitter_id: 7,
                emission_ordinal: 8,
                archetype_schema_id: ComponentId(9),
            }),
            authority_epoch: 10,
        }],
    };
    let e =
        PortableEnvelope::capture(&live, &m, state.clone(), [0; 32], &[&Section(false)]).unwrap();
    let bytes = e.encode(Default::default()).unwrap();
    let tiny = PortableEnvelopeLimits {
        section_bytes: 7,
        ..Default::default()
    };
    assert!(e.encode(tiny).is_err());
    assert!(PortableEnvelope::decode(&bytes, tiny).is_err());
    assert_eq!(
        PortableEnvelope::decode(&bytes, Default::default())
            .unwrap()
            .state,
        state
    );
    let before = live.world().entities().len();
    let result = import_into_candidate_app(
        &bytes,
        Default::default(),
        &m,
        BeforeFrame(0),
        &[&Section(true)],
        |s| {
            s.verify_handoff(9, AuthorityDomain::ArenaCommitted, 0)?;
            Ok(App::new())
        },
        |_| panic!("must not verify a failed candidate"),
    );
    assert!(result.is_err());
    assert_eq!(before, live.world().entities().len())
}
