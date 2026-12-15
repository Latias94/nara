use std::{
    collections::{BTreeMap, VecDeque},
    num::NonZeroUsize,
    sync::Arc,
};

use crate::{
    NetClientId, NetDecodeLimits, NetEntityId, NetError, NetGeneration, NetHandshake, NetMessage,
    NetPacket, NetSessionId, NetTick,
    codec::{check_message, check_packet_size, decode_packet, packet_size},
    protocol::cap,
};

use super::{
    InterestFilter, NetComponentRemoval, NetDelta, NetEntitySnapshot, NetSnapshot,
    ReplicationEntity, ReplicationRegistry,
    client::build_state,
    snapshot::{ReplicaState, payload},
};

const MAX_TICK_BYTES: usize = 10;

pub struct ServerReplicator {
    registry: Arc<ReplicationRegistry>,
    handshake: NetHandshake,
    limits: NetDecodeLimits,
    history_size: NonZeroUsize,
    clients: BTreeMap<NetClientId, ClientHistory>,
}

#[derive(Default)]
struct ClientHistory {
    acknowledged: Option<NetTick>,
    sent: VecDeque<(NetTick, ReplicaState)>,
    /// Includes entities outside interest, so a visibility change cannot look like ID reuse.
    authority: BTreeMap<NetEntityId, (NetGeneration, bool)>,
}

impl ServerReplicator {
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
            history_size,
            clients: BTreeMap::new(),
        }
    }

    pub const fn handshake(&self) -> NetHandshake {
        self.handshake
    }

    pub fn connect(&mut self, client: NetClientId, peer: &NetHandshake) -> Result<(), NetError> {
        self.handshake.verify(peer)?;
        self.clients.entry(client).or_default();
        Ok(())
    }

    pub fn disconnect(&mut self, client: NetClientId) {
        self.clients.remove(&client);
    }

    pub fn acknowledged(&self, client: NetClientId) -> Option<NetTick> {
        self.clients.get(&client)?.acknowledged
    }

    pub fn receive_ack(&mut self, client: NetClientId, bytes: &[u8]) -> Result<(), NetError> {
        let packet = decode_packet(bytes, &self.limits)?;
        self.apply_ack(client, &packet)
    }

    pub fn apply_ack(&mut self, client: NetClientId, packet: &NetPacket) -> Result<(), NetError> {
        self.handshake.check_session(packet.session_id)?;
        let history = self
            .clients
            .get_mut(&client)
            .ok_or(NetError::HandshakeRequired)?;
        let NetMessage::Ack(tick) = packet.message else {
            return Err(NetError::Malformed(
                "expected a replication acknowledgement",
            ));
        };
        if history.acknowledged.is_some_and(|ack| tick <= ack) {
            return Ok(());
        }
        if !history.sent.iter().any(|(sent, _)| *sent == tick) {
            return Err(NetError::MissingBaseline(tick));
        }
        history.acknowledged = Some(tick);
        Ok(())
    }

    /// Supplies the complete list of authority entities at a new tick for this client. Use a
    /// higher generation to reuse a destroyed ID. The interest predicate selects a visible subset.
    /// The visible state must fit a recovery snapshot at any tick before it can be sent.
    pub fn replicate(
        &mut self,
        client: NetClientId,
        tick: NetTick,
        entities: &[ReplicationEntity],
        filter: &InterestFilter<'_>,
    ) -> Result<NetPacket, NetError> {
        let history = self
            .clients
            .get_mut(&client)
            .ok_or(NetError::HandshakeRequired)?;
        if let Some((current, _)) = history.sent.back().filter(|(current, _)| tick <= *current) {
            return Err(NetError::StalePacket {
                received: tick,
                current: *current,
            });
        }
        let authority = validate_authority(entities, &history.authority, &self.limits)?;
        let state = build_state(
            entities
                .iter()
                .filter(|entity| filter.includes(entity))
                .map(|entity| &entity.state),
            &self.registry,
            &self.limits,
        )?;
        let mut packet = NetPacket {
            session_id: self.handshake.session_id,
            message: NetMessage::Snapshot(NetSnapshot {
                server_tick: tick,
                entities: state.iter().map(|(&id, row)| row.row(id)).collect(),
            }),
        };
        check_message(&packet, &self.limits)?;
        // A recovery snapshot may be needed at a later tick with a longer Postcard varint.
        let tick_reserve = MAX_TICK_BYTES - postcard::experimental::serialized_size(&tick)?;
        cap(
            "packet bytes",
            packet_size(&packet)?.saturating_add(tick_reserve),
            self.limits.max_packet_bytes,
        )?;
        if let Some((baseline, previous)) = history
            .sent
            .iter()
            .find(|(tick, _)| Some(*tick) == history.acknowledged)
        {
            let delta = NetPacket {
                session_id: packet.session_id,
                message: NetMessage::Delta(build_delta(tick, *baseline, previous, &state)),
            };
            if check_message(&delta, &self.limits)
                .and_then(|()| check_packet_size(&delta, &self.limits))
                .is_ok()
            {
                packet = delta;
            }
        }
        history.authority = authority;
        history.sent.push_back((tick, state));
        if history.sent.len() > self.history_size.get() {
            history.sent.pop_front();
        }
        Ok(packet)
    }
}

fn validate_authority(
    entities: &[ReplicationEntity],
    prior: &BTreeMap<NetEntityId, (NetGeneration, bool)>,
    limits: &NetDecodeLimits,
) -> Result<BTreeMap<NetEntityId, (NetGeneration, bool)>, NetError> {
    cap(
        "authority entities",
        entities.len(),
        limits.max_known_entities,
    )?;
    let mut next = prior.clone();
    for (_, present) in next.values_mut() {
        *present = false;
    }
    for row in entities {
        let key = row.state.entity;
        key.validate()?;
        if let Some(&(generation, present)) = prior.get(&key.id)
            && (key.generation < generation || (key.generation == generation && !present))
        {
            return Err(key.generation_error());
        }
        if next
            .insert(key.id, (key.generation, true))
            .is_some_and(|(_, seen)| seen)
        {
            return Err(NetError::InvalidEntity { id: key.id });
        }
    }
    cap("session entity IDs", next.len(), limits.max_known_entities)?;
    Ok(next)
}

fn build_delta(
    tick: NetTick,
    baseline: NetTick,
    before: &ReplicaState,
    after: &ReplicaState,
) -> NetDelta {
    let mut delta = NetDelta {
        server_tick: tick,
        baseline_tick: baseline,
        spawns: Vec::new(),
        despawns: Vec::new(),
        updates: Vec::new(),
        removals: Vec::new(),
    };
    for (&id, old) in before {
        if !after
            .get(&id)
            .is_some_and(|new| new.generation == old.generation)
        {
            delta.despawns.push(old.key(id));
        }
    }
    for (&id, new) in after {
        let Some(old) = before
            .get(&id)
            .filter(|old| old.generation == new.generation)
        else {
            delta.spawns.push(new.row(id));
            continue;
        };
        let entity = new.key(id);
        delta.removals.extend(
            old.components
                .keys()
                .filter(|id| !new.components.contains_key(id))
                .map(|&component_id| NetComponentRemoval {
                    entity,
                    component_id,
                }),
        );
        let components: Vec<_> = new
            .components
            .iter()
            .filter(|(id, bytes)| old.components.get(id) != Some(*bytes))
            .map(payload)
            .collect();
        if !components.is_empty() {
            delta.updates.push(NetEntitySnapshot { entity, components });
        }
    }
    delta
}
