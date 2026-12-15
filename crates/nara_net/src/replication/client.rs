use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroUsize,
    sync::Arc,
};

use crate::{
    NetComponentId, NetDecodeLimits, NetEntityId, NetError, NetGeneration, NetHandshake,
    NetMessage, NetPacket, NetSessionId, NetTick,
    codec::{check_message, check_packet_size, decode_packet},
    protocol::cap,
};

use super::{
    NetDelta, NetEntityKey, NetEntitySnapshot, ReplicationRegistry,
    snapshot::{Replica, ReplicaState},
};

pub struct ClientReplicator {
    pub(super) registry: Arc<ReplicationRegistry>,
    pub(super) limits: NetDecodeLimits,
    handshake: NetHandshake,
    ready: bool,
    history: VecDeque<(NetTick, ReplicaState)>,
    history_size: NonZeroUsize,
    generations: BTreeMap<NetEntityId, NetGeneration>,
}

pub(super) struct PreparedReplica {
    tick: NetTick,
    pub(super) state: ReplicaState,
    generations: BTreeMap<NetEntityId, NetGeneration>,
}

/// Changes from the client's previous visible state to its newly applied state, in entity ID
/// order. Replacing a generation despawns the old key and spawns the new key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplicationDeltaSummary {
    pub spawned: Vec<NetEntityKey>,
    pub updated: Vec<NetEntityKey>,
    pub despawned: Vec<NetEntityKey>,
}

/// Result of applying a snapshot or delta, including the acknowledgement to send back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationApplyOutcome {
    pub ack: NetPacket,
    pub delta: ReplicationDeltaSummary,
}

impl ClientReplicator {
    pub fn new(
        session: NetSessionId,
        registry: Arc<ReplicationRegistry>,
        limits: NetDecodeLimits,
        history_size: NonZeroUsize,
    ) -> Self {
        Self {
            handshake: registry.handshake(session),
            registry,
            limits,
            ready: false,
            history: VecDeque::new(),
            history_size,
            generations: BTreeMap::new(),
        }
    }

    pub const fn handshake(&self) -> NetHandshake {
        self.handshake
    }

    pub fn accept_handshake(&mut self, peer: &NetHandshake) -> Result<(), NetError> {
        self.handshake.verify(peer)?;
        self.ready = true;
        Ok(())
    }

    pub fn server_tick(&self) -> Option<NetTick> {
        self.history.back().map(|(tick, _)| *tick)
    }

    pub fn entity(&self, id: NetEntityId) -> Option<NetEntitySnapshot> {
        self.current()?.get(&id).map(|entry| entry.row(id))
    }

    /// Iterates visible entity keys in ascending network ID order without cloning payloads.
    pub fn entities(&self) -> impl Iterator<Item = NetEntityKey> + '_ {
        self.current()
            .into_iter()
            .flatten()
            .map(|(&id, row)| row.key(id))
    }

    pub(super) fn current(&self) -> Option<&ReplicaState> {
        self.history.back().map(|(_, state)| state)
    }

    /// Decodes and applies a packet. The summary includes changes relative to the client's
    /// current view even when the packet is a snapshot or its baseline is older than that view.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<ReplicationApplyOutcome, NetError> {
        let packet = decode_packet(bytes, &self.limits)?;
        self.apply(&packet)
    }

    pub fn apply(&mut self, packet: &NetPacket) -> Result<ReplicationApplyOutcome, NetError> {
        let staged = self.prepare(packet)?;
        Ok(self.commit(staged))
    }

    pub(super) fn prepare(&self, packet: &NetPacket) -> Result<PreparedReplica, NetError> {
        if !self.ready {
            return Err(NetError::HandshakeRequired);
        }
        self.handshake.check_session(packet.session_id)?;
        check_message(packet, &self.limits)?;
        check_packet_size(packet, &self.limits)?;
        let tick = match &packet.message {
            NetMessage::Snapshot(snapshot) => snapshot.server_tick,
            NetMessage::Delta(delta) => delta.server_tick,
            _ => {
                return Err(NetError::Malformed(
                    "expected a replication snapshot or delta",
                ));
            }
        };
        if let Some(current) = self.server_tick().filter(|current| tick <= *current) {
            return Err(NetError::StalePacket {
                received: tick,
                current,
            });
        }
        let state = match &packet.message {
            NetMessage::Snapshot(snapshot) => {
                build_state(snapshot.entities.iter(), &self.registry, &self.limits, None)?
            }
            NetMessage::Delta(delta) => {
                let (_, base) = self
                    .history
                    .iter()
                    .find(|(tick, _)| *tick == delta.baseline_tick)
                    .ok_or(NetError::MissingBaseline(delta.baseline_tick))?;
                self.expand_delta(base, delta)?
            }
            _ => unreachable!(),
        };
        let generations = checked_generations(&self.generations, &state, &self.limits)?;
        Ok(PreparedReplica {
            tick,
            state,
            generations,
        })
    }

    pub(super) fn commit(&mut self, staged: PreparedReplica) -> ReplicationApplyOutcome {
        let previous = self.current();
        let mut delta = ReplicationDeltaSummary::default();
        for (&id, old) in previous.into_iter().flatten() {
            if !staged
                .state
                .get(&id)
                .is_some_and(|row| row.generation == old.generation)
            {
                delta.despawned.push(old.key(id));
            }
        }
        for (&id, row) in &staged.state {
            match previous.and_then(|state| state.get(&id)) {
                Some(old) if old == row => (),
                Some(old) if old.generation == row.generation => delta.updated.push(row.key(id)),
                _ => delta.spawned.push(row.key(id)),
            }
        }
        self.generations = staged.generations;
        self.history.push_back((staged.tick, staged.state));
        if self.history.len() > self.history_size.get() {
            self.history.pop_front();
        }
        ReplicationApplyOutcome {
            ack: NetPacket {
                session_id: self.handshake.session_id,
                message: NetMessage::Ack(staged.tick),
            },
            delta,
        }
    }

    fn expand_delta(
        &self,
        base: &ReplicaState,
        delta: &NetDelta,
    ) -> Result<ReplicaState, NetError> {
        let mut state = base.clone();
        for &key in &delta.despawns {
            get_row(&mut state, key)?;
            state.remove(&key.id);
        }
        let spawns = build_state(delta.spawns.iter(), &self.registry, &self.limits, None)?;
        for (&id, spawn) in &spawns {
            if state.contains_key(&id) {
                return Err(NetError::InvalidEntity { id });
            }
            if base
                .get(&id)
                .is_some_and(|old| spawn.generation <= old.generation)
            {
                return Err(spawn.key(id).generation_error());
            }
        }
        let updates = build_state(delta.updates.iter(), &self.registry, &self.limits, None)?;
        let mut removed = BTreeSet::new();
        for removal in &delta.removals {
            let id = removal.entity.id;
            let component = removal.component_id;
            self.registry.entry(component)?;
            if !removed.insert((id, component))
                || updates
                    .get(&id)
                    .is_some_and(|row| row.components.contains_key(&component))
            {
                return Err(NetError::DuplicateComponent(component));
            }
            let row = get_row(&mut state, removal.entity)?;
            if Arc::make_mut(&mut row.components)
                .remove(&component)
                .is_none()
            {
                return Err(NetError::Malformed(
                    "component removal targets an absent component",
                ));
            }
        }
        for (id, update) in updates {
            let row = get_row(&mut state, update.key(id))?;
            Arc::make_mut(&mut row.components).extend(Arc::unwrap_or_clone(update.components));
            cap(
                "components per resulting entity",
                row.components.len(),
                self.limits.max_components_per_entity,
            )?;
        }
        state.extend(spawns);
        cap("resulting entities", state.len(), self.limits.max_entities)?;
        Ok(state)
    }
}

fn get_row(state: &mut ReplicaState, key: NetEntityKey) -> Result<&mut Replica, NetError> {
    let row = state
        .get_mut(&key.id)
        .ok_or(NetError::InvalidEntity { id: key.id })?;
    if row.generation != key.generation {
        return Err(key.generation_error());
    }
    Ok(row)
}

pub(super) fn build_state<'a>(
    rows: impl IntoIterator<Item = &'a NetEntitySnapshot>,
    registry: &ReplicationRegistry,
    limits: &NetDecodeLimits,
    baseline: Option<&ReplicaState>,
) -> Result<ReplicaState, NetError> {
    let mut state = BTreeMap::new();
    for row in rows {
        row.check_limits(limits)?;
        if state.contains_key(&row.entity.id) {
            return Err(NetError::InvalidEntity { id: row.entity.id });
        }
        let prior = baseline
            .and_then(|state| state.get(&row.entity.id))
            .filter(|old| old.generation == row.entity.generation);
        // Exact canonical rows can share their validated map. Comparing ordered IDs as
        // well as bytes keeps duplicate or reordered input on the normal validation path.
        if let Some(old) = prior
            && old.components.len() == row.components.len()
            && old
                .components
                .iter()
                .zip(&row.components)
                .all(|((&id, bytes), p)| id == p.component_id && bytes.as_ref() == p.bytes)
        {
            state.insert(row.entity.id, old.clone());
            cap("visible entities", state.len(), limits.max_entities)?;
            continue;
        }
        let mut components = BTreeMap::<NetComponentId, Arc<[u8]>>::new();
        for payload in &row.components {
            let bytes = match prior.and_then(|old| old.components.get(&payload.component_id)) {
                Some(bytes) if bytes.as_ref() == payload.bytes => Arc::clone(bytes),
                _ => registry.canonical_bytes(payload, limits)?.into(),
            };
            if components.insert(payload.component_id, bytes).is_some() {
                return Err(NetError::DuplicateComponent(payload.component_id));
            }
        }
        state.insert(
            row.entity.id,
            Replica {
                generation: row.entity.generation,
                components: Arc::new(components),
            },
        );
        cap("visible entities", state.len(), limits.max_entities)?;
    }
    Ok(state)
}

pub(super) fn checked_generations(
    known: &BTreeMap<NetEntityId, NetGeneration>,
    state: &ReplicaState,
    limits: &NetDecodeLimits,
) -> Result<BTreeMap<NetEntityId, NetGeneration>, NetError> {
    let mut next = known.clone();
    for (&id, row) in state {
        if next
            .get(&id)
            .is_some_and(|&previous| row.generation < previous)
        {
            return Err(row.key(id).generation_error());
        }
        next.insert(id, row.generation);
        cap("session entity IDs", next.len(), limits.max_known_entities)?;
    }
    Ok(next)
}
