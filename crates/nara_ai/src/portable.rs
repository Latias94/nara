//! NSAV payloads use Krisix section codecs directly. Host data has one private required kind.
use crate::{checkpoint::HostState, *};
use krisix::{prelude::*, snapshot::CanonicalHasher, wire_codec::*};
#[cfg(feature = "crowd")]
use krisix_crowd::prelude::*;
#[cfg(feature = "htn")]
use krisix_htn::{prelude::HtnPlannerSetView, wire_section::*};
#[cfg(feature = "spatial")]
use krisix_spatial::wire_section::*;
use std::collections::BTreeMap;
pub(crate) fn required<'a>(
    view: &EnvelopeView<'a>,
    kind: SectionKind,
) -> Result<&'a [u8], AiError> {
    Ok(view.section(kind).ok_or(WireError::MissingSection(kind))?)
}

/// One little-endian KRISIXCP envelope. Only the final word may contain zero padding.
#[derive(Clone, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct AiSnapshot {
    pub payload_words: Vec<u64>,
    pub payload_byte_len: u32,
}

// SchemaValue derives the nested codec. A transparent root shares that exact layout.
#[derive(nara_reflect::Schema)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ai.Snapshot",
    version = 1,
    transparent
)]
struct SnapshotRoot(AiSnapshot);
impl nara_reflect::Schema for AiSnapshot {
    const COMPONENT_ID: &'static str = SnapshotRoot::COMPONENT_ID;
    fn type_schema() -> Result<nara_reflect::TypeSchema, nara_reflect::ComponentCodecError> {
        SnapshotRoot::type_schema()
    }
    fn encode_component(
        &self,
    ) -> Result<nara_reflect::ComponentValue, nara_reflect::ComponentCodecError> {
        nara_reflect::SchemaValue::encode(self)
    }
    fn decode_component(
        value: nara_reflect::ComponentValueRef<'_>,
    ) -> Result<Self, nara_reflect::ComponentCodecError> {
        nara_reflect::SchemaValue::decode(value, "value")
    }
    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, nara_reflect::ComponentCodecError> {
            let mut out = Vec::new();
            nara_reflect::__macro_support::write_postcard_field(&mut out, self, "value")?;
            Ok(out)
        }
        fn decode_postcard(mut bytes: &[u8]) -> Result<Self, nara_reflect::ComponentCodecError> {
            let value: Self = nara_reflect::__macro_support::read_postcard_field(&mut bytes, "value")?;
            nara_reflect::__macro_support::finish_postcard(bytes)?;
            Ok(value)
        }
        fn visit_postcard_references(
            &self, _: &mut dyn FnMut(nara_reflect::PostcardReference),
        ) -> Result<(), nara_reflect::ComponentCodecError> {
            Ok(())
        }
    }
}

const HOST_VERSION: u16 = 2;
const HOST: SectionKind = SectionKind(u32::from_be_bytes(*b"NARA"));
fn section_version(kind: SectionKind) -> Option<u16> {
    match kind {
        SectionKind::CORE => Some(CORE_SCHEMA_VERSION),
        HOST => Some(HOST_VERSION),
        #[cfg(feature = "spatial")]
        SectionKind::SPATIAL_GRID
        | SectionKind::SPATIAL_FLOW_FIELD
        | SectionKind::SPATIAL_GRAPH
        | SectionKind::SPATIAL_EQS => Some(SPATIAL_SCHEMA_VERSION),
        #[cfg(feature = "htn")]
        SectionKind::HTN_PLANNER_SET => Some(HTN_SCHEMA_VERSION),
        #[cfg(feature = "crowd")]
        SectionKind::CROWD_STATE => Some(CROWD_SCHEMA_VERSION),
        _ => None,
    }
}
fn supported(k: SectionKind, v: u16) -> bool {
    section_version(k) == Some(v)
}
/// Integrity of encoded sections, independent of local and peer state digests.
fn checksum<'a>(sections: impl Iterator<Item = (SectionKind, &'a [u8])>, host: &[u8]) -> [u8; 32] {
    let mut h = CanonicalHasher::new(b"nara.ai.checkpoint.v1");
    for (k, data) in sections {
        h.update(&k.0.to_le_bytes());
        h.update(data);
    }
    h.update(host);
    h.finalize()
}
impl AiSnapshot {
    pub fn capture(rt: &AiRuntime) -> Result<Self, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if let Some(e) = rt.fault() {
            return Err(e.clone());
        }
        Self::capture_limited(rt, WireLimits::default())
    }
    pub(crate) fn capture_limited(rt: &AiRuntime, limits: WireLimits) -> Result<Self, AiError> {
        let mut parts = BTreeMap::new();
        let mut core = rt.kernel.alloc_snapshot();
        rt.kernel.capture(&mut core)?;
        parts.insert(SectionKind::CORE, encode_snapshot_payload_owned(&core)?);
        #[cfg(feature = "spatial")]
        if let Some(s) = &rt.spatial {
            let mut graph = s.graph.alloc_snapshot();
            let mut eqs = s.eqs.alloc_snapshot();
            s.graph.capture(&mut graph)?;
            s.eqs.capture(&mut eqs)?;
            parts.insert(
                SectionKind::SPATIAL_GRID,
                encode_grid_checkpoint_owned(&s.grid)?,
            );
            parts.insert(
                SectionKind::SPATIAL_FLOW_FIELD,
                encode_flow_checkpoint_owned(&s.flow)?,
            );
            parts.insert(
                SectionKind::SPATIAL_GRAPH,
                encode_graph_checkpoint_owned(&graph)?,
            );
            parts.insert(SectionKind::SPATIAL_EQS, encode_eqs_checkpoint_owned(&eqs)?);
        }
        #[cfg(feature = "htn")]
        if !rt.planners.live.is_empty() {
            let saved = rt.planners.save()?;
            parts.insert(
                SectionKind::HTN_PLANNER_SET,
                encode_htn_planner_set_owned(&saved.values().collect::<Vec<_>>())?,
            );
        }
        #[cfg(feature = "crowd")]
        if let Some(c) = &rt.crowd {
            parts.insert(
                SectionKind::CROWD_STATE,
                encode_crowd_checkpoint_owned(&c.world)?,
            );
        }
        let mut host = HostState::capture(rt).encode(
            limits
                .max_section_bytes
                .min(limits.max_bytes)
                .saturating_sub(32),
        )?;
        let digest = checksum(parts.iter().map(|(&k, v)| (k, v.as_slice())), &host);
        host.extend(digest);
        parts.insert(HOST, host);
        let count = parts.len() as u32;
        if count > limits.max_sections
            || parts
                .values()
                .any(|section| section.len() as u64 > limits.max_section_bytes)
        {
            return Err(WireError::LimitExceeded.into());
        }
        let size = parts.values().try_fold(0usize, |n, v| {
            n.checked_add(v.len()).ok_or(WireError::Overflow)
        })?;
        let total = SectionWriter::envelope_len(count, size)?;
        if total as u64 > limits.max_bytes {
            return Err(WireError::LimitExceeded.into());
        }
        let mut bytes = vec![0; total];
        let mut writer = SectionWriter::new(&mut bytes, KRISIXCP_MAGIC, count)?;
        for (kind, payload) in parts {
            let version = section_version(kind).ok_or(AiError::InvalidSnapshot)?;
            writer.push(kind, version, SectionFlags::REQUIRED, &payload)?;
        }
        Self::from_bytes(writer.finish()?)
    }
    /// Pack a bounded KRISIXCP frame. Restore validates the envelope and all runtime bindings.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AiError> {
        if bytes.len() as u64 > WireLimits::default().max_bytes {
            return Err(WireError::LimitExceeded.into());
        }
        let payload_words = bytes
            .chunks(8)
            .map(|c| {
                let mut w = [0; 8];
                w[..c.len()].copy_from_slice(c);
                u64::from_le_bytes(w)
            })
            .collect();
        Ok(Self {
            payload_words,
            payload_byte_len: bytes
                .len()
                .try_into()
                .map_err(|_| WireError::LimitExceeded)?,
        })
    }
    pub fn bytes(&self) -> Result<Vec<u8>, AiError> {
        let n = self.payload_byte_len as usize;
        if n as u64 > WireLimits::default().max_bytes {
            return Err(WireError::LimitExceeded.into());
        }
        if n.div_ceil(8) != self.payload_words.len() {
            return Err(AiError::InvalidSnapshot);
        }
        let mut bytes: Vec<_> = self
            .payload_words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        if bytes[n..].iter().any(|b| *b != 0) {
            return Err(AiError::InvalidSnapshot);
        }
        bytes.truncate(n);
        Ok(bytes)
    }
    /// Apply a save to an installed runtime and retire the projections from the old branch.
    /// Host-owned ECS identities and the simulation clock must come from the same save.
    pub fn restore_world(&self, world: &mut nara_ecs::World) -> Result<(), AiError> {
        let mut rt = world
            .get_resource_mut::<AiRuntime>()
            .ok_or(AiError::InvalidConfiguration)?;
        self.restore(&mut rt)?;
        plugin::invalidate_projections(world);
        Ok(())
    }
    pub fn restore(&self, rt: &mut AiRuntime) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        let bytes = self.bytes()?;
        let v = EnvelopeView::parse_with_support(&bytes, &WireLimits::default(), supported)?;
        if v.header().magic != KRISIXCP_MAGIC {
            return Err(WireError::InvalidMagic.into());
        }
        if v.entries()
            .any(|e| !supported(e.kind, e.schema_version) || e.flags != SectionFlags::REQUIRED)
        {
            return Err(AiError::InvalidSnapshot);
        }
        let raw = required(&v, HOST)?;
        let (host, hash) = raw.split_at(raw.len().checked_sub(32).ok_or(AiError::InvalidSnapshot)?);
        if checksum(
            v.entries()
                .filter(|e| e.kind != HOST)
                .filter_map(|e| v.section(e.kind).map(|p| (e.kind, p))),
            host,
        ) != hash
        {
            return Err(AiError::InvalidSnapshot);
        }
        let host = decode_host(host, rt)?.prepare_restore(rt)?;
        let epoch = rt.next_epoch()?;
        // Recycling changes CoW pool epochs. Do it before preparing any wire tokens.
        let mut lease = rt.take_lease()?;
        let slot = lease.slot.as_mut().ok_or(AiError::SnapshotPoolExhausted)?;
        slot.host = host.clone();

        let simulation_bytes = host.simulation_bytes()?;
        decode_snapshot_payload_into(required(&v, SectionKind::CORE)?, &mut slot.core)?;
        if host
            .deferred
            .last_tick()
            .is_some_and(|tick| tick >= slot.core.min_next_tick())
        {
            return Err(AiError::InvalidSnapshot);
        }
        let core_token = rt.kernel.prepare_restore(&slot.core)?;
        #[cfg(feature = "htn")]
        let plans = if let Some(p) = v.section(SectionKind::HTN_PLANNER_SET) {
            let mut saved = planning::SavedPlans::new();
            for entry in HtnPlannerSetView::parse(p)?.iter() {
                if saved.len() >= rt.kernel.config().max_agents {
                    return Err(AiError::InvalidSnapshot);
                }
                let mut slot = rt.planners.make(entry.agent)?.alloc_snapshot();
                decode_htn_checkpoint_into(entry.payload, &mut slot)?;
                saved.insert(entry.agent, slot);
            }
            saved
        } else {
            Default::default()
        };
        #[cfg(feature = "htn")]
        let htn = {
            slot.plans = plans;
            rt.planners.prepare_restore(&slot.plans)?
        };
        // Decode directly into the publication slot. CoW participants preflight
        // both storage dimensions and retain headroom before wire token creation.
        #[cfg(feature = "spatial")]
        let spatial = if let Some(s) = &mut rt.spatial {
            // Validate the redundant HOST table against the prepared wire field before publishing either.
            let payload = required(&v, SectionKind::SPATIAL_FLOW_FIELD)?;
            let mut probe = krisix_spatial::prelude::FlowField::new_owned(s.flow.config())?;
            restore_flow_wire(&mut probe, payload)?;
            if probe.portals().len() != host.navigation.portals.len()
                || probe
                    .portals()
                    .any(|p| host.navigation.portals.get(&(p.from, p.to)) != Some(&p.cost))
            {
                return Err(AiError::InvalidSnapshot);
            }
            let f = slot.fields.as_mut().ok_or(AiError::InvalidSnapshot)?;
            f.graph = s.graph.alloc_snapshot();
            f.eqs = s.eqs.alloc_snapshot();
            decode_graph_checkpoint_into(required(&v, SectionKind::SPATIAL_GRAPH)?, &mut f.graph)?;
            decode_eqs_checkpoint_into(required(&v, SectionKind::SPATIAL_EQS)?, &mut f.eqs)?;
            s.grid.capture_with_digest(&mut f.grid)?;
            s.grid.recycle(&mut f.grid)?;
            s.flow.capture_with_digest(&mut f.flow)?;
            s.flow.recycle(&mut f.flow)?;
            Some((
                prepare_grid_wire_restore(&s.grid, required(&v, SectionKind::SPATIAL_GRID)?)?,
                prepare_flow_wire_restore(&s.flow, required(&v, SectionKind::SPATIAL_FLOW_FIELD)?)?,
                s.graph.prepare_restore(&f.graph)?,
                s.eqs.prepare_restore(&f.eqs)?,
                &mut f.grid,
                &mut f.flow,
            ))
        } else {
            if [
                SectionKind::SPATIAL_GRID,
                SectionKind::SPATIAL_FLOW_FIELD,
                SectionKind::SPATIAL_GRAPH,
                SectionKind::SPATIAL_EQS,
            ]
            .iter()
            .any(|&k| v.section(k).is_some())
            {
                return Err(AiError::InvalidSnapshot);
            }
            None
        };
        #[cfg(feature = "crowd")]
        let crowd = match (&mut rt.crowd, v.section(SectionKind::CROWD_STATE)) {
            (Some(c), Some(data)) => {
                let snapshot = slot.crowd.as_mut().ok_or(AiError::InvalidSnapshot)?;
                c.world.capture_with_digest(snapshot)?;
                c.world.recycle(snapshot)?;
                let token = prepare_crowd_wire_restore(&c.world, data)?;
                validate_units(data, &host)?;
                Some((token, snapshot))
            }
            (None, None) => None,
            _ => return Err(AiError::InvalidSnapshot),
        };

        rt.kernel.publish_restore(core_token);
        #[cfg(feature = "htn")]
        rt.planners.publish_restore(htn);
        #[cfg(feature = "spatial")]
        if let (Some(s), Some((grid, flow, g, e, grid_slot, flow_slot))) =
            (&mut rt.spatial, spatial)
        {
            publish_grid_wire_restore(&mut s.grid, grid);
            publish_flow_wire_restore(&mut s.flow, flow);
            s.graph.publish_restore(g);
            s.eqs.publish_restore(e);
            // Wire publication only keeps existing pages or creates exclusive
            // pages, so retain counts cannot exceed the preflighted counts.
            s.grid
                .capture_with_digest(grid_slot)
                .expect("preflighted grid slot");
            s.flow
                .capture_with_digest(flow_slot)
                .expect("preflighted flow slot");
        }
        #[cfg(feature = "crowd")]
        if let (Some(c), Some((t, snapshot))) = (&mut rt.crowd, crowd) {
            publish_crowd_wire_restore(&mut c.world, t);
            c.world
                .capture_with_digest(snapshot)
                .expect("preflighted crowd slot");
        }
        host.publish_restore(rt, epoch);
        let lease = AiRuntime::finish_lease(lease, &simulation_bytes);
        rt.publish_lease(lease);
        Ok(())
    }
}
fn decode_host(data: &[u8], rt: &AiRuntime) -> Result<HostState, AiError> {
    let mut r = WireReader::new(data);
    let mut host = HostState {
        budget: r.u32()?,
        ..Default::default()
    };
    let count = r.count()?;
    rt.check_deferred(count)?;
    let mut chunk = Vec::<AiEffect>::new();
    for _ in 0..count {
        let tick = Tick(r.u64()?);
        if chunk.last().is_some_and(|e| e.tick != tick) {
            host.deferred.append(&chunk)?;
            chunk.clear();
        }
        let key = FeedbackKey {
            agent: AgentId(r.u64()?),
            activation: ActivationId(r.u64()?),
            channel: ChannelId(r.u8()?),
            execution: ExecutionId(r.u64()?),
        };
        let slot = IntentSlot {
            key,
            action: ActionId(r.u16()?),
            target: r.target()?,
            resources: ResourceMask(r.u32()?),
        };
        chunk.push(AiEffect {
            tick,
            slot,
            delivery: EffectDelivery::DeferredUntilSettlement,
        });
    }
    host.deferred.append(&chunk)?;
    #[cfg(feature = "spatial")]
    if let Some(s) = &rt.spatial {
        let nav = &mut host.navigation;
        nav.source = r.u8()?;
        nav.next = r.u64()?;
        let count = r.count()?;
        if nav.source > 3
            || (nav.source == 0 && nav.next != 0)
            || count > usize::from(s.flow.config().max_portals)
        {
            return Err(AiError::InvalidSnapshot);
        }
        for _ in 0..count {
            let mut cell = || -> Result<CellKey, WireError> {
                Ok(CellKey {
                    chunk_x: r.u32()? as i32,
                    chunk_y: r.u32()? as i32,
                    floor: r.u16()?,
                    local_x: r.u16()?,
                    local_y: r.u16()?,
                })
            };
            let pair = (cell()?, cell()?);
            if nav
                .portals
                .last_key_value()
                .is_some_and(|(&last, _)| last >= pair)
            {
                return Err(AiError::InvalidSnapshot);
            }
            nav.portals.insert(
                pair,
                std::num::NonZeroU16::new(r.u16()?).ok_or(AiError::InvalidSnapshot)?,
            );
        }
        host.budgets = Some([r.u32()?, r.u32()?, r.u32()?, r.u32()?]);
    }
    #[cfg(feature = "crowd")]
    if let Some(c) = &rt.crowd {
        let dt = r.f32_bits()?;
        let n = r.count()?;
        if n > c.world.config().max_units {
            return Err(AiError::InvalidSnapshot);
        }
        let mut motion = CrowdKinematics::default();
        for _ in 0..n {
            let id = CrowdUnitId(r.u64()?);
            if motion
                .0
                .last_key_value()
                .is_some_and(|(&last, _)| last >= id)
            {
                return Err(AiError::InvalidSnapshot);
            }
            motion.0.insert(
                id,
                CrowdMotion {
                    position: [r.f32_bits()?, r.f32_bits()?],
                    velocity: [r.f32_bits()?, r.f32_bits()?],
                },
            );
        }
        host.motion = Some((dt, motion));
    }
    host.htn = match r.u8()? {
        0 => None,
        1 => {
            let mut identity = [0; 32];
            for b in &mut identity {
                *b = r.u8()?;
            }
            Some(identity)
        }
        _ => return Err(AiError::InvalidSnapshot),
    };
    r.finish()?;
    Ok(host)
}
#[cfg(feature = "crowd")]
fn validate_units(data: &[u8], host: &HostState) -> Result<(), AiError> {
    // prepare_crowd_wire_restore has validated all records. CROWD_STATE v1 ends
    // with sorted, fixed-size units after the variable order and cadence tables.
    const UNIT_BYTES: usize = 39;
    let (_, motion) = host.motion.as_ref().ok_or(AiError::InvalidSnapshot)?;
    let mut r = WireReader::new(data);
    r.bytes(72)?;
    if r.count()? != motion.0.len() {
        return Err(AiError::InvalidSnapshot);
    }
    let unit_bytes = motion
        .0
        .len()
        .checked_mul(UNIT_BYTES)
        .ok_or(WireError::Overflow)?;
    let start = data
        .len()
        .checked_sub(unit_bytes)
        .ok_or(AiError::InvalidSnapshot)?;
    let mut r = WireReader::new(&data[start..]);
    for &id in motion.0.keys() {
        if r.u64()? != id.0 {
            return Err(AiError::InvalidSnapshot);
        }
        r.bytes(UNIT_BYTES - size_of::<u64>())?;
    }
    r.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_version_ssot_matches_constants_and_snapshot_roundtrip() {
        let expected: &[(SectionKind, u16)] = &[
            (SectionKind::CORE, CORE_SCHEMA_VERSION),
            (HOST, HOST_VERSION),
            #[cfg(feature = "spatial")]
            (SectionKind::SPATIAL_GRID, SPATIAL_SCHEMA_VERSION),
            #[cfg(feature = "spatial")]
            (SectionKind::SPATIAL_FLOW_FIELD, SPATIAL_SCHEMA_VERSION),
            #[cfg(feature = "spatial")]
            (SectionKind::SPATIAL_GRAPH, SPATIAL_SCHEMA_VERSION),
            #[cfg(feature = "spatial")]
            (SectionKind::SPATIAL_EQS, SPATIAL_SCHEMA_VERSION),
            #[cfg(feature = "htn")]
            (SectionKind::HTN_PLANNER_SET, HTN_SCHEMA_VERSION),
            #[cfg(feature = "crowd")]
            (SectionKind::CROWD_STATE, CROWD_SCHEMA_VERSION),
        ];

        for &(kind, version) in expected {
            assert_eq!(section_version(kind), Some(version));
            assert!(supported(kind, version));
            assert!(!supported(kind, version.wrapping_add(1)));
        }
        assert_eq!(section_version(SectionKind::DEBUG_SYMBOLS), None);
        assert!(!supported(SectionKind::DEBUG_SYMBOLS, 1));

        let mut rt = crate::tests::simple();
        rt.sync_agents([crate::tests::agent(1)]).unwrap();
        #[cfg(feature = "spatial")]
        rt.attach_spatial(crate::tests::spatial(1)).unwrap();
        #[cfg(feature = "crowd")]
        rt.attach_crowd(crate::tests::crowd(4, 1)).unwrap();
        #[cfg(feature = "htn")]
        {
            use krisix_htn::prelude::*;
            let domain = std::sync::Arc::new(
                CompiledDomain::bind_owned(DomainSpec {
                    facts: &[FactDef {
                        kind: FactKind::Bool,
                        default: FactValue::Bool(false),
                    }],
                    tasks: &[TaskDef::Primitive {
                        action: ActionId(0),
                        default_target: TargetKey::None,
                        target_fact: None,
                        precond_start: 0,
                        precond_len: 0,
                        exec_cond_start: 0,
                        exec_cond_len: 0,
                        effect_start: 0,
                        effect_len: 0,
                    }],
                    methods: &[],
                    subtasks: &[],
                    conditions: &[],
                    effects: &[],
                })
                .unwrap(),
            );
            rt.configure_htn(
                domain,
                PlannerLimits {
                    max_depth: 4,
                    max_frames: 8,
                    max_facts: 1,
                    max_expansions: 16,
                    max_plan_steps: 4,
                    max_undo_entries: 4,
                },
            )
            .unwrap();
            rt.planner_mut(AgentId(1))
                .unwrap()
                .begin_plan(TaskId(0), Tick(0), TickDelta(8), ReplanMode::Replace)
                .unwrap();
        }
        rt.step(Tick(0), &AiReadView::default(), &mut AiInputs::default())
            .unwrap();
        let digest = rt.checkpoint().unwrap().simulation_digest();

        let snap = AiSnapshot::capture(&rt).unwrap();
        let bytes = snap.bytes().unwrap();
        let view =
            EnvelopeView::parse_with_support(&bytes, &WireLimits::default(), supported).unwrap();
        let mut seen = BTreeMap::new();
        for entry in view.entries() {
            assert_eq!(Some(entry.schema_version), section_version(entry.kind));
            seen.insert(entry.kind, entry.schema_version);
        }
        for &(kind, version) in expected {
            assert_eq!(seen.get(&kind), Some(&version));
        }

        snap.restore(&mut rt).unwrap();
        assert_eq!(rt.checkpoint().unwrap().simulation_digest(), digest);
    }
}
