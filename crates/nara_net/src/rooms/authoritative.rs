//! Explicit complete, immutable, per-scope authoritative projections.
use crate::{
    NetError,
    schema::{Reader, put_entity},
};
use reelback_core::{
    wire::{ComponentId, ViewMask},
    *,
};
use std::collections::{BTreeMap, BTreeSet};
const MAX_CUT_BYTES: usize = 256 * 1024;
const MAX_SCOPES: usize = 8;
const MAX_CUTS: usize = 32;
fn invalid(reason: &str) -> NetError {
    NetError::AuthorityCutInvalid(reason.into())
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorityEntry {
    pub entity: EntityKey,
    pub spawn_gen: u64,
    pub component: ComponentId,
    pub revision: u64,
    pub view: ViewMask,
    pub words: Vec<u32>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorityCutV1 {
    pub scope: ScopeId,
    pub tick: CompletedTick,
    pub required_structural_epoch: u32,
    pub part_index: u8,
    pub expected_parts: u8,
    pub members: Vec<EntityKey>,
    pub entries: Vec<AuthorityEntry>,
}
fn entry_bytes(words: usize) -> usize {
    12 + 3 * 8 + 1 + 2 + words * 4
}
fn header_bytes(members: usize) -> usize {
    26 + members * 12
}

/// Per-connection layout of a complete fixed-width projection. Preflight before
/// sending deltas, even if every current baseline is acknowledged.
pub struct RecoveryPlan {
    counts: Vec<usize>,
}
impl RecoveryPlan {
    pub fn single(
        table: &wire::SchemaTable,
        members: usize,
        budget: usize,
    ) -> Result<Self, NetError> {
        Self::build(table, members, budget, 1)
    }
    pub fn for_peer(
        table: &wire::SchemaTable,
        members: usize,
        limits: PayloadLimits,
    ) -> Result<Self, NetError> {
        Self::build(table, members, recovery_budget(limits), 64)
    }
    fn build(
        table: &wire::SchemaTable,
        members: usize,
        budget: usize,
        max_parts: usize,
    ) -> Result<Self, NetError> {
        if members > 4096 {
            return Err(invalid("too many visible members"));
        }
        let header = header_bytes(members);
        let limit = budget.min(MAX_CUT_BYTES);
        let overflow = |actual| NetError::BudgetExceeded {
            kind: "full recovery bytes",
            actual,
            limit,
        };
        if header > limit {
            return Err(overflow(header));
        }
        let mut counts = vec![0];
        let mut bytes = header;
        let mut total = header;
        let mut components = table.schemas().to_vec();
        components.sort_by_key(|s| s.id());
        for _ in 0..members {
            for schema in &components {
                let size = entry_bytes(schema.word_count());
                if bytes + size > limit || counts.last() == Some(&4096) {
                    if counts.len() == max_parts || header + size > limit {
                        return Err(overflow(bytes + size));
                    }
                    counts.push(0);
                    bytes = header;
                    total += header;
                }
                total += size;
                if total > MAX_CUT_BYTES {
                    return Err(overflow(total));
                }
                *counts.last_mut().expect("initial shard") += 1;
                bytes += size;
            }
        }
        Ok(Self { counts })
    }
    /// Number of reliable messages needed for this connection.
    pub fn shard_count(&self) -> usize {
        self.counts.len()
    }
    #[cfg(feature = "ecs")]
    pub(crate) fn split(self, cut: AuthorityCutV1) -> Result<Vec<AuthorityCutV1>, NetError> {
        let expected_parts = self.shard_count() as u8;
        let mut parts = Vec::with_capacity(self.shard_count());
        let mut entries = cut.entries.into_iter();
        for (index, count) in self.counts.into_iter().enumerate() {
            let part = AuthorityCutV1 {
                tick: cut.tick,
                scope: cut.scope,
                required_structural_epoch: cut.required_structural_epoch,
                members: cut.members.clone(),
                expected_parts,
                part_index: index as u8,
                entries: entries.by_ref().take(count).collect(),
            };
            part.encoded_len()?;
            parts.push(part);
        }
        Ok(parts)
    }
}
impl AuthorityEntry {
    pub(crate) fn encoded_len(&self) -> usize {
        // Entity, generation, component, revision, view, word count and words.
        entry_bytes(self.words.len())
    }
}
impl AuthorityCutV1 {
    fn header_len(&self) -> usize {
        header_bytes(self.members.len())
    }
    pub(crate) fn encoded_len(&self) -> Result<usize, NetError> {
        self.validate()?;
        let size = self.header_len()
            + self
                .entries
                .iter()
                .map(AuthorityEntry::encoded_len)
                .sum::<usize>();
        if size > MAX_CUT_BYTES {
            return Err(invalid("oversize cut"));
        }
        Ok(size)
    }
    fn validate_header(&self) -> Result<(), NetError> {
        if !(1..=64).contains(&self.expected_parts)
            || self.part_index >= self.expected_parts
            || self.members.len() > 4096
            || self
                .members
                .windows(2)
                .any(|w| w[0].network_id >= w[1].network_id)
        {
            return Err(invalid("invalid cut layout"));
        }
        crate::timeline::completed_next_before(self.tick)?;
        Ok(())
    }
    fn validate(&self) -> Result<(), NetError> {
        self.validate_header()?;
        if self.entries.len() > 4096
            || self.entries.iter().any(|e| {
                e.spawn_gen == 0
                    || e.words.len() > 4096
                    || !e.view.is_valid()
                    || e.view == ViewMask::NONE
                    || self.members.binary_search(&e.entity).is_err()
            })
        {
            return Err(invalid("invalid cut layout"));
        }
        Ok(())
    }
    fn part(&self) -> ConfirmationCutPart {
        ConfirmationCutPart {
            scope: self.scope,
            tick: self.tick,
            required_structural_epoch: self.required_structural_epoch,
            part_index: self.part_index,
            expected_parts: self.expected_parts,
        }
    }
    pub fn encode(&self) -> Result<Vec<u8>, NetError> {
        let mut o = Vec::with_capacity(self.encoded_len()?);
        o.extend(b"NAC1");
        o.extend(self.scope.0.to_le_bytes());
        o.extend(self.tick.0.to_le_bytes());
        o.extend(self.required_structural_epoch.to_le_bytes());
        o.extend([self.part_index, self.expected_parts]);
        o.extend((self.members.len() as u16).to_le_bytes());
        o.extend((self.entries.len() as u16).to_le_bytes());
        for &m in &self.members {
            put_entity(&mut o, m)
        }
        for e in &self.entries {
            put_entity(&mut o, e.entity);
            for v in [e.spawn_gen, e.component.0, e.revision] {
                o.extend(v.to_le_bytes())
            }
            o.push(e.view.0);
            o.extend((e.words.len() as u16).to_le_bytes());
            for w in &e.words {
                o.extend(w.to_le_bytes())
            }
        }
        Ok(o)
    }
    pub fn decode(input: &[u8]) -> Result<Self, NetError> {
        let mut r = Reader(input);
        if input.len() > MAX_CUT_BYTES || r.take(4)? != b"NAC1" {
            return Err(invalid("bad framing"));
        }
        let mut c = Self {
            scope: ScopeId(r.u32()?),
            tick: CompletedTick(r.u64()?),
            required_structural_epoch: r.u32()?,
            part_index: r.u8()?,
            expected_parts: r.u8()?,
            members: vec![],
            entries: vec![],
        };
        let m = r.u16()?;
        let n = r.u16()?;
        if n > 4096 || m > 4096 {
            return Err(invalid("record limit"));
        }
        for _ in 0..m {
            c.members.push(r.entity()?)
        }
        for _ in 0..n {
            let mut e = AuthorityEntry {
                entity: r.entity()?,
                spawn_gen: r.u64()?,
                component: ComponentId(r.u64()?),
                revision: r.u64()?,
                view: ViewMask(r.u8()?),
                words: vec![],
            };
            let len = r.u16()?;
            if len > 4096 {
                return Err(invalid("word limit"));
            }
            for _ in 0..len {
                e.words.push(r.u32()?)
            }
            c.entries.push(e)
        }
        r.finish()?;
        c.validate()?;
        Ok(c)
    }
}
type Key = (CompletedTick, ScopeId);
#[derive(Default)]
struct Records {
    bytes: usize,
    generations: BTreeMap<EntityKey, u64>,
    seen: BTreeSet<(EntityKey, ComponentId)>,
}
impl Records {
    // Stage only the new shard. A bad final shard must leave its slot retryable.
    fn admit(&mut self, c: &AuthorityCutV1, size: usize, complete: bool) -> Result<(), NetError> {
        let mut fresh = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for e in &c.entries {
            let key = (e.entity, e.component);
            if self.seen.contains(&key) || !seen.insert(key) {
                return Err(invalid("conflicting records"));
            }
            let generation = self
                .generations
                .get(&e.entity)
                .copied()
                .unwrap_or_else(|| *fresh.entry(e.entity).or_insert(e.spawn_gen));
            if generation != e.spawn_gen {
                return Err(invalid("conflicting records"));
            }
        }
        if complete && self.generations.len() + fresh.len() != c.members.len() {
            return Err(invalid("missing member"));
        }
        self.bytes += size;
        self.generations.extend(fresh);
        self.seen.extend(seen);
        Ok(())
    }
}
fn consistent(a: &AuthorityCutV1, b: &AuthorityCutV1) -> bool {
    a.tick == b.tick
        && a.scope == b.scope
        && a.members == b.members
        && a.expected_parts == b.expected_parts
        && a.required_structural_epoch == b.required_structural_epoch
}
struct Group {
    records: Records,
    pending: Vec<Option<AuthorityCutV1>>,
    first: usize,
    received: usize,
    parts: Vec<AuthorityCutV1>,
}
impl Group {
    fn get(&self, index: usize) -> Option<&AuthorityCutV1> {
        self.parts
            .get(index)
            .or_else(|| self.pending.get(index)?.as_ref())
    }
}
/// Complete, structurally confirmed records borrowed from a queue or a checked slice.
#[derive(Clone, Copy)]
pub struct VerifiedCut<'a>(&'a [AuthorityCutV1]);
impl<'a> VerifiedCut<'a> {
    pub fn parts(self) -> &'a [AuthorityCutV1] {
        self.0
    }
    pub fn verify(
        parts: &'a [AuthorityCutV1],
        epochs: &ScopeEpochTracker,
    ) -> Result<Self, NetError> {
        let first = parts.first().ok_or_else(|| invalid("missing cut"))?;
        if parts.len() != usize::from(first.expected_parts)
            || epochs.epoch(first.scope) < first.required_structural_epoch
        {
            return Err(invalid("incomplete cut"));
        }
        let mut indices = 0u64;
        let mut records = Records::default();
        for (i, c) in parts.iter().enumerate() {
            let size = c.encoded_len()?;
            let bit = 1u64 << c.part_index;
            if indices & bit != 0 || !consistent(first, c) || records.bytes + size > MAX_CUT_BYTES {
                return Err(invalid("inconsistent group"));
            }
            indices |= bit;
            records.admit(c, size, i + 1 == parts.len())?;
        }
        Ok(Self(parts))
    }
}
/// Every part repeats the canonical membership. Empty members represent an
/// explicitly empty scope. No previous baseline is read during replay.
#[derive(Default)]
pub struct CutQueue {
    groups: BTreeMap<Key, Group>,
    resync: bool,
}
impl CutQueue {
    pub fn needs_resync(&self) -> bool {
        self.resync
    }
    pub fn insert(&mut self, c: AuthorityCutV1) -> Result<bool, NetError> {
        let size = c.encoded_len()?;
        let key = (c.tick, c.scope);
        if self.resync {
            return Err(invalid("resync required"));
        }
        if !self.groups.contains_key(&key) {
            let count = self.groups.keys().filter(|k| k.1 == c.scope).count();
            if count >= MAX_CUTS
                || count == 0
                    && self
                        .groups
                        .keys()
                        .map(|k| k.1)
                        .collect::<BTreeSet<_>>()
                        .len()
                        >= MAX_SCOPES
            {
                self.resync = true;
                return Err(invalid("queue overflow, resync required"));
            }
        }
        let index = usize::from(c.part_index);
        let count = usize::from(c.expected_parts);
        let mut empty = Group {
            records: Default::default(),
            pending: vec![],
            first: index,
            received: 0,
            parts: vec![],
        };
        let g = self.groups.get_mut(&key).unwrap_or(&mut empty);
        if let Some(old) = g.get(index) {
            return if *old == c {
                Ok(false)
            } else {
                Err(invalid("conflicting part"))
            };
        }
        if g.get(g.first).is_some_and(|first| !consistent(first, &c)) {
            return Err(invalid("inconsistent group"));
        }
        if g.records.bytes + size > MAX_CUT_BYTES {
            self.resync = true;
            return Err(invalid("cut overflow, resync required"));
        }
        let complete = g.received + 1 == count;
        g.records.admit(&c, size, complete)?;
        if g.received == 0 {
            g.pending.resize_with(count, || None);
        }
        g.pending[index] = Some(c);
        g.received += 1;
        if complete {
            g.parts = std::mem::take(&mut g.pending)
                .into_iter()
                .map(|p| p.expect("all slots filled"))
                .collect();
        }
        if empty.received != 0 {
            self.groups.insert(key, empty);
        }
        Ok(complete)
    }
    pub fn materialize(
        &self,
        tick: CompletedTick,
        scope: ScopeId,
        epochs: &ScopeEpochTracker,
        tracker: &mut ConfirmationCutTracker,
    ) -> Option<&[AuthorityCutV1]> {
        if self.resync {
            return None;
        }
        let g = self.groups.get(&(tick, scope))?;
        let first = g.parts.first()?;
        if g.parts.len() != first.expected_parts as usize
            || epochs.epoch(scope) < first.required_structural_epoch
        {
            return None;
        }
        for p in &g.parts {
            tracker.record_part(p.part(), epochs);
        }
        (tracker.materialized_tick(scope) == Some(tick)).then_some(&g.parts)
    }
    pub fn verified(
        &self,
        tick: CompletedTick,
        scope: ScopeId,
        epochs: &ScopeEpochTracker,
        tracker: &mut ConfirmationCutTracker,
    ) -> Option<VerifiedCut<'_>> {
        self.materialize(tick, scope, epochs, tracker)
            .map(VerifiedCut)
    }
    pub fn retire_through(&mut self, t: CompletedTick) {
        self.groups.retain(|k, _| k.0 > t)
    }
}
/// Maximum encoded NAC1 bytes for one ordered application message. Each
/// shard repeats the cut header and membership. Reserve those bytes per shard.
pub fn recovery_budget(limits: PayloadLimits) -> usize {
    limits
        .max_reliable_message
        .saturating_sub(1)
        .min(MAX_CUT_BYTES)
}
impl AuthorityCutV1 {
    /// Remaining entry bytes after the envelope, repeated members and app tag.
    pub fn entry_budget(&self, limits: PayloadLimits) -> Result<usize, NetError> {
        self.validate_header()?;
        recovery_budget(limits)
            .checked_sub(self.header_len())
            .ok_or_else(|| invalid("recovery header exceeds path budget"))
    }
}
pub struct AuthorityServerHost {
    manifest: crate::schema::HostManifest,
    admitted: BTreeSet<SessionId>,
    pub room: ServerRoom,
    pub grid: SpatialGridInterest,
    pub radii: DualRadiusInterest,
}
impl AuthorityServerHost {
    pub fn new(
        room: ServerRoom,
        grid: SpatialGridInterest,
        enter: u32,
        exit: u32,
        manifest: crate::schema::HostManifest,
    ) -> Result<Self, NetError> {
        if manifest.mode != crate::schema::NetMode::Authoritative
            || manifest.schema_fingerprint != room.schemas().fingerprint()
        {
            return Err(NetError::ManifestMismatch(
                "mode or server schema mismatch".into(),
            ));
        }
        manifest.encode()?;
        Ok(Self {
            manifest,
            admitted: BTreeSet::new(),
            room,
            grid,
            radii: DualRadiusInterest::new(u64::from(enter).pow(2), u64::from(exit).pow(2)),
        })
    }
    /// Reply on the ordered lane after Reelback's schema handshake. A rejected
    /// send leaves admission closed and can be retried with the same manifest.
    pub fn admit(&mut self, session: SessionId, bytes: &[u8]) -> Result<(), NetError> {
        self.manifest
            .verify_compatible(&crate::schema::HostManifest::decode(bytes)?)?;
        self.room
            .send_app_message(session, Lane::ReliableOrdered, &self.manifest.encode()?)
            .map_err(|e| NetError::Transport(e.to_string()))?;
        self.admitted.insert(session);
        Ok(())
    }
    pub fn send_cut(&mut self, session: SessionId, part: &AuthorityCutV1) -> Result<(), NetError> {
        if !self.admitted.contains(&session) {
            return Err(invalid("manifest not confirmed"));
        }
        let bytes = part.encode()?;
        let limit = recovery_budget(
            self.room
                .peer_limits(session)
                .ok_or_else(|| invalid("disconnected"))?,
        );
        if bytes.len() > limit {
            return Err(NetError::BudgetExceeded {
                kind: "recovery bytes",
                actual: bytes.len(),
                limit,
            });
        }
        self.room
            .send_app_message(session, Lane::ReliableOrdered, &bytes)
            .map_err(|e| NetError::Transport(e.to_string()))
    }
    pub fn take_input(&mut self, session: SessionId, t: CompletedTick) -> Option<Vec<u8>> {
        if !self.admitted.contains(&session) {
            return None;
        }
        self.room.take_peer_input(session, t)
    }
    pub fn poll(
        &mut self,
        tick: CompletedTick,
        now: Timestamp,
        budget: PollBudget,
        events: &mut Vec<ServerRoomEvent>,
    ) -> PollOutcome {
        self.room.set_simulation_tick(tick);
        let result = self.room.poll(now, budget, events);
        self.admitted
            .retain(|s| self.room.peer_stage(*s) == Some(PeerStage::InGame));
        result
    }
    /// Preflight every AOI before publishing any changes. The projection callback
    /// supplies the full visibility closure including parents and support bodies.
    pub fn broadcast(
        &mut self,
        tick: CompletedTick,
        now: Timestamp,
        mut center: impl FnMut(PeerId) -> SpatialPos,
        mut project: impl FnMut(
            PeerId,
            &[(EntityKey, u64)],
            &mut Vec<(EntityKey, ViewMask)>,
            &mut Vec<PriorityCandidate>,
        ) -> Result<(), NetError>,
        telemetry: &mut impl TelemetrySink,
    ) -> Result<usize, NetError> {
        let mut prepared = BTreeMap::new();
        for (s, p) in self.room.in_game_peers() {
            if !self.admitted.contains(&s) {
                continue;
            }
            let mut hits = vec![];
            let scope = self
                .room
                .peer_scope(s)
                .ok_or_else(|| invalid("missing peer scope"))?;
            self.grid
                .query_hysteresis_into(center(p), &self.radii, scope, &mut hits)
                .map_err(|_| invalid("AOI query failed"))?;
            let mut pair = (vec![], vec![]);
            project(p, &hits, &mut pair.0, &mut pair.1)?;
            // Reelback intersects masks for duplicate rows. Budget and send the
            // same canonical closure, excluding removed shadow entities.
            let schemas = self.room.schemas().schemas();
            pair.0.retain(|(key, _)| {
                schemas.is_empty()
                    || schemas
                        .iter()
                        .any(|schema| self.room.shadow().slot_of(*key, schema.id()).is_some())
            });
            pair.0.sort_unstable_by_key(|row| row.0);
            pair.0.dedup_by(|next, prev| {
                if next.0 != prev.0 {
                    return false;
                }
                prev.1.0 &= next.1.0;
                true
            });
            let limits = self
                .room
                .peer_limits(s)
                .ok_or_else(|| invalid("disconnected"))?;
            RecoveryPlan::for_peer(self.room.schemas(), pair.0.len(), limits)?;
            prepared.insert(s, pair);
        }
        self.room
            .broadcast_tick_with_interest(
                tick,
                now,
                |s, _, _, _, vis, candidates| {
                    if let Some((mut v, mut c)) = prepared.remove(&s) {
                        vis.append(&mut v);
                        candidates.append(&mut c)
                    }
                },
                telemetry,
            )
            .map_err(|e| invalid(&format!("broadcast: {e:?}")))
    }
}
#[cfg(feature = "rollback")]
pub use prediction::*;
#[cfg(feature = "rollback")]
#[path = "prediction.rs"]
mod prediction;
#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn cut(t: u64) -> AuthorityCutV1 {
        AuthorityCutV1 {
            scope: ScopeId::DEFAULT,
            tick: CompletedTick(t),
            required_structural_epoch: 1,
            part_index: 0,
            expected_parts: 2,
            members: vec![],
            entries: vec![],
        }
    }
    #[test]
    fn bounds_and_duplicates() {
        let mut q = CutQueue::default();
        let c = cut(0);
        assert_eq!(AuthorityCutV1::decode(&c.encode().unwrap()).unwrap(), c);
        for t in 0..32 {
            let mut bad = cut(t);
            bad.expected_parts = 1;
            bad.members.push(EntityKey::try_from_raw(1, 1).unwrap());
            assert!(q.insert(bad.clone()).is_err());
            bad.members.push(EntityKey::try_from_raw(1, 2).unwrap());
            assert!(bad.encode().is_err());
        }
        assert!(q.groups.is_empty());
        for t in 0..32 {
            assert!(!q.insert(cut(t)).unwrap())
        }
        assert!(!q.insert(c.clone()).unwrap());
        assert!(
            q.insert(AuthorityCutV1 {
                expected_parts: 3,
                ..c
            })
            .is_err()
        );
        assert!(q.insert(cut(32)).is_err());
        assert!(q.needs_resync())
    }
    #[test]
    fn epoch_and_parts_required() {
        let mut q = CutQueue::default();
        let mut e = ScopeEpochTracker::new();
        let mut t = ConfirmationCutTracker::new();
        let c = cut(0);
        q.insert(AuthorityCutV1 {
            part_index: 1,
            ..c.clone()
        })
        .unwrap();
        assert!(q.insert(c.clone()).unwrap());
        assert!(q.materialize(c.tick, c.scope, &e, &mut t).is_none());
        e.advance_to(c.scope, 1);
        assert_eq!(q.materialize(c.tick, c.scope, &e, &mut t).unwrap().len(), 2)
    }
}
