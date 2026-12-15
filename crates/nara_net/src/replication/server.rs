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
    snapshot::{Replica, ReplicaState, payload},
};

// Postcard encodes a byte vector as a length varint and raw bytes. Account for
// changed rows using metadata alone, retaining the baseline cost for unchanged rows.
fn row_size(id: NetEntityId, row: &Replica) -> Result<usize, NetError> {
    use postcard::experimental::serialized_size as size;
    let mut total = size(&(row.key(id), row.components.len()))?;
    for (component, bytes) in row.components.iter() {
        total = total
            .saturating_add(size(&(component, bytes.len()))?)
            .saturating_add(bytes.len());
    }
    Ok(total)
}

struct Sent {
    tick: NetTick,
    state: ReplicaState,
    row_bytes: usize,
}

pub struct ServerReplicator {
    pub(super) registry: Arc<ReplicationRegistry>,
    pub(super) prepared: Option<PreparedTick>,
    handshake: NetHandshake,
    pub(super) limits: NetDecodeLimits,
    history_size: NonZeroUsize,
    clients: BTreeMap<NetClientId, ClientHistory>,
}

type Authority = BTreeMap<NetEntityId, (NetGeneration, bool)>;

#[derive(Default)]
struct ClientHistory {
    acknowledged: Option<NetTick>,
    sent: VecDeque<Sent>,
    /// Includes entities outside interest, so a visibility change cannot look like ID reuse.
    authority: Arc<Authority>,
    individual: bool,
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
            prepared: None,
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
        if !history.sent.iter().any(|sent| sent.tick == tick) {
            return Err(NetError::MissingBaseline(tick));
        }
        history.acknowledged = Some(tick);
        Ok(())
    }

    /// Canonicalize a complete authority once. Each client still selects interest and
    /// computes deltas against its own acknowledged baseline.
    pub fn prepare_tick(
        &mut self,
        tick: NetTick,
        entities: &[ReplicationEntity],
    ) -> Result<(), NetError> {
        self.check_tick(tick)?;
        let limits = NetDecodeLimits {
            max_entities: self.limits.max_known_entities,
            ..self.limits
        };
        cap(
            "authority entities",
            entities.len(),
            limits.max_known_entities,
        )?;
        let state = build_state(
            entities.iter().map(|row| &row.state),
            &self.registry,
            &limits,
            self.prepared.as_ref().map(|p| &p.state),
        )?;
        self.install_tick(tick, entities.to_vec(), state)
    }

    pub(super) fn check_tick(&self, tick: NetTick) -> Result<(), NetError> {
        if let Some(previous) = &self.prepared
            && previous.tick >= tick
        {
            return Err(NetError::StalePacket {
                received: tick,
                current: previous.tick,
            });
        }
        Ok(())
    }

    pub(super) fn install_tick(
        &mut self,
        tick: NetTick,
        entities: Vec<ReplicationEntity>,
        state: ReplicaState,
    ) -> Result<(), NetError> {
        let authority = validate_authority(
            &entities,
            self.prepared
                .as_ref()
                .map_or(&BTreeMap::new(), |p| &p.authority),
            &self.limits,
        )?;
        self.prepared = Some(PreparedTick {
            tick,
            entities,
            state,
            authority: Arc::new(authority),
        });
        Ok(())
    }

    /// Build a packet without decoding or serializing any component values.
    pub fn build_for_client(
        &mut self,
        client: NetClientId,
        filter: &InterestFilter<'_>,
    ) -> Result<NetPacket, NetError> {
        let prepared = self
            .prepared
            .as_ref()
            .ok_or(NetError::InvalidConfig("prepare a replication tick first"))?;
        let history = self
            .clients
            .get_mut(&client)
            .ok_or(NetError::HandshakeRequired)?;
        history.send(
            self.handshake.session_id,
            &self.limits,
            self.history_size,
            prepared.tick,
            AuthorityInput::Prepared(prepared),
            |_| {
                let mut visible = ReplicaState::new();
                for row in prepared.entities.iter().filter(|row| filter.includes(row)) {
                    let id = row.state.entity.id;
                    visible.insert(id, prepared.state[&id].clone());
                    cap("visible entities", visible.len(), self.limits.max_entities)?;
                }
                Ok(visible)
            },
        )
    }

    #[cfg(feature = "ecs")]
    pub(super) fn register_ecs<T: nara_ecs::Component + nara_reflect::Schema>(
        &mut self,
    ) -> Result<crate::NetComponentId, NetError> {
        if !self.clients.is_empty() || self.prepared.is_some() {
            return Err(NetError::InvalidConfig(
                "register components before connecting or preparing ticks",
            ));
        }
        let registry = Arc::get_mut(&mut self.registry).ok_or(NetError::InvalidConfig(
            "replication registry is already shared",
        ))?;
        let id = registry.register_ecs::<T>()?;
        self.handshake = registry.handshake(self.handshake.session_id);
        Ok(id)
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
        history.send(
            self.handshake.session_id,
            &self.limits,
            self.history_size,
            tick,
            AuthorityInput::Individual(entities),
            |baseline| {
                build_state(
                    entities
                        .iter()
                        .filter(|entity| filter.includes(entity))
                        .map(|entity| &entity.state),
                    &self.registry,
                    &self.limits,
                    baseline,
                )
            },
        )
    }
}

pub(super) struct PreparedTick {
    tick: NetTick,
    entities: Vec<ReplicationEntity>,
    pub(super) state: ReplicaState,
    authority: Arc<Authority>,
}

enum AuthorityInput<'a> {
    Individual(&'a [ReplicationEntity]),
    Prepared(&'a PreparedTick),
}

impl ClientHistory {
    fn send(
        &mut self,
        session_id: NetSessionId,
        limits: &NetDecodeLimits,
        history_size: NonZeroUsize,
        tick: NetTick,
        input: AuthorityInput<'_>,
        build: impl FnOnce(Option<&ReplicaState>) -> Result<ReplicaState, NetError>,
    ) -> Result<NetPacket, NetError> {
        if let Some(current) = self.sent.back().filter(|current| tick <= current.tick) {
            return Err(NetError::StalePacket {
                received: tick,
                current: current.tick,
            });
        }
        // A client using only prepared ticks shares the session generation ledger.
        // Mixing in individual ticks requires preserving its own additional ID history.
        let authority = match input {
            AuthorityInput::Prepared(tick) if !self.individual => tick.authority.clone(),
            AuthorityInput::Prepared(tick) => {
                Arc::new(validate_authority(&tick.entities, &self.authority, limits)?)
            }
            AuthorityInput::Individual(rows) => {
                Arc::new(validate_authority(rows, &self.authority, limits)?)
            }
        };
        let baseline = self
            .sent
            .iter()
            .find(|sent| Some(sent.tick) == self.acknowledged);
        let state = build(baseline.map(|sent| &sent.state))?;
        let (delta, row_bytes) = if let Some(previous) = baseline {
            let (delta, bytes) = build_delta(tick, previous, &state)?;
            (
                Some(NetPacket {
                    session_id,
                    message: NetMessage::Delta(delta),
                }),
                bytes,
            )
        } else {
            let mut bytes = 0usize;
            for (&id, row) in &state {
                bytes = bytes.saturating_add(row_size(id, row)?);
            }
            (None, bytes)
        };
        // Reserve the longest possible tick and substitute the actual sequence length.
        use postcard::experimental::serialized_size as size;
        let empty = NetPacket {
            session_id,
            message: NetMessage::Snapshot(NetSnapshot {
                server_tick: NetTick(u64::MAX),
                entities: Vec::new(),
            }),
        };
        let header = packet_size(&empty)? - size(&0usize)? + size(&state.len())?;
        cap(
            "packet bytes",
            header.saturating_add(row_bytes),
            limits.max_packet_bytes,
        )?;
        let packet = delta
            .filter(|packet| {
                check_message(packet, limits)
                    .and_then(|()| check_packet_size(packet, limits))
                    .is_ok()
            })
            .unwrap_or_else(|| NetPacket {
                session_id,
                message: NetMessage::Snapshot(NetSnapshot {
                    server_tick: tick,
                    entities: state.iter().map(|(&id, row)| row.row(id)).collect(),
                }),
            });
        self.individual |= matches!(input, AuthorityInput::Individual(_));
        self.authority = authority;
        self.sent.push_back(Sent {
            tick,
            state,
            row_bytes,
        });
        if self.sent.len() > history_size.get() {
            self.sent.pop_front();
        }
        Ok(packet)
    }
}

fn validate_authority(
    entities: &[ReplicationEntity],
    prior: &Authority,
    limits: &NetDecodeLimits,
) -> Result<Authority, NetError> {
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
    baseline: &Sent,
    after: &ReplicaState,
) -> Result<(NetDelta, usize), NetError> {
    let before = &baseline.state;
    let mut bytes = baseline.row_bytes;
    let mut delta = NetDelta {
        server_tick: tick,
        baseline_tick: baseline.tick,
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
            bytes -= row_size(id, old)?;
            delta.despawns.push(old.key(id));
        }
    }
    for (&id, new) in after {
        let Some(old) = before
            .get(&id)
            .filter(|old| old.generation == new.generation)
        else {
            bytes = bytes.saturating_add(row_size(id, new)?);
            delta.spawns.push(new.row(id));
            continue;
        };
        if Arc::ptr_eq(&old.components, &new.components) {
            continue;
        }
        bytes = (bytes - row_size(id, old)?).saturating_add(row_size(id, new)?);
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
    Ok((delta, bytes))
}

#[test]
fn delta_recovery_accounting_matches_postcard_after_replacements_and_removals() {
    use crate::NetComponentId;
    let row = |generation, len| Replica {
        generation: NetGeneration(generation),
        components: Arc::new(BTreeMap::from([(
            NetComponentId(128),
            Arc::<[u8]>::from(vec![7; len]),
        )])),
    };
    let shared = row(1, 1024);
    let before = BTreeMap::from([
        (NetEntityId(1), row(1, 127)),
        (NetEntityId(2), row(1, 128)),
        (NetEntityId(3), row(1, 0)),
        (NetEntityId(4), shared.clone()),
    ]);
    let after = BTreeMap::from([
        (NetEntityId(1), row(1, 128)),
        (NetEntityId(2), row(2, 127)),
        (NetEntityId(4), shared),
        (NetEntityId(128), row(1, 0)),
    ]);
    let encoded = |state: &ReplicaState| {
        state
            .iter()
            .map(|(&id, row)| postcard::to_allocvec(&row.row(id)).unwrap().len())
            .sum::<usize>()
    };
    let baseline = Sent {
        tick: NetTick(1),
        row_bytes: encoded(&before),
        state: before,
    };
    let (delta, bytes) = build_delta(NetTick(2), &baseline, &after).unwrap();
    assert_eq!(bytes, encoded(&after));
    assert_eq!(delta.updates.len(), 1);
    assert_eq!(delta.spawns.len(), 2);
    assert_eq!(delta.despawns.len(), 2);
}
