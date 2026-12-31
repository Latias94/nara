//! Lease-based shared authority independent of prediction history.
use crate::{NetError, schema::Reader};
use reelback_core::*;
use reelback_relay::{
    AuthorityStatus, MAX_RELAY_STATE_PAYLOAD, RelayClient, RelayClientEvent, RelayConfig,
    RelayError, RoomRelayServer, TopologyBarrier,
};
use std::collections::BTreeMap;
pub struct RelayServerHost {
    pub room: RoomRelayServer,
}
impl RelayServerHost {
    pub fn new(config: RelayConfig, owner: PeerId) -> Result<Self, RelayError> {
        Ok(Self {
            room: RoomRelayServer::new(config, owner)?,
        })
    }
    pub fn bind(&mut self, session: SessionId, peer: PeerId) -> Result<(), RelayError> {
        self.room.bind_session_peer(session, peer)
    }
    pub fn tick(
        &mut self,
        driver: &mut impl TransportDriver,
        now: Timestamp,
        frame: BeforeFrame,
        budget: PollBudget,
    ) -> PollOutcome {
        self.room.tick(driver, now, frame, budget)
    }
    pub fn barrier(&self) -> &TopologyBarrier {
        self.room.authority().barrier()
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntityOwnership {
    Local,
    Remote(PeerId),
    Migrating,
    Unknown,
}
/// The relay wire header owns sequence and epochs. The application payload
/// extends it with the simulation tick followed by a self-contained state.
#[derive(Clone, Debug)]
pub struct RelayState {
    pub simulation_tick: BeforeFrame,
    pub authority_epoch: u32,
    pub state_seq: u32,
    pub teleport_epoch: u32,
    pub position: [f32; 3],
    pub bytes: Vec<u8>,
}
fn payload(t: BeforeFrame, data: &[u8]) -> Result<Vec<u8>, NetError> {
    if data.len() > MAX_RELAY_STATE_PAYLOAD - 8 {
        return Err(NetError::MtuExceeded {
            encoded_bytes: data.len().saturating_add(8),
            usable_mtu: 1024,
        });
    }
    let mut o = t.get().to_le_bytes().to_vec();
    o.extend(data);
    Ok(o)
}
struct Sent {
    simulation_tick: BeforeFrame,
    last_sent_at: BeforeFrame,
    position: [f32; 3],
    bytes: Vec<u8>,
    epoch: u32,
    teleport: u32,
}
pub struct RelayClientHost<D> {
    client: RelayClient<D>,
    period: u64,
    sent: BTreeMap<EntityKey, Sent>,
    recovery_cursor: Option<EntityKey>,
    states: BTreeMap<EntityKey, RelayState>,
    migrating: BTreeMap<EntityKey, Timestamp>,
    now: Timestamp,
    last_poll_frame: BeforeFrame,
    bootstrapping: bool,
    settlement_epoch: Option<u32>,
}
impl<D: ClientTransport> RelayClientHost<D> {
    pub fn new(driver: D, recovery_period: u64) -> Self {
        Self {
            client: RelayClient::new(driver),
            period: recovery_period.max(1),
            sent: Default::default(),
            recovery_cursor: None,
            states: Default::default(),
            migrating: Default::default(),
            now: Timestamp(0),
            last_poll_frame: BeforeFrame(0),
            bootstrapping: false,
            settlement_epoch: None,
        }
    }
    pub fn transport_mut(&mut self) -> &mut D {
        self.client.driver_mut()
    }
    pub fn client(&self) -> &RelayClient<D> {
        &self.client
    }
    pub fn register(&mut self, e: EntityKey, pos: [f32; 3]) -> Result<(), RelayError> {
        self.client.register_entity(e, pos)
    }
    pub fn ownership(&self, e: EntityKey) -> EntityOwnership {
        if self.migrating.contains_key(&e) {
            return EntityOwnership::Migrating;
        }
        match self.client.authority_status(e) {
            AuthorityStatus::Local(_) => EntityOwnership::Local,
            AuthorityStatus::Remote(p) => EntityOwnership::Remote(p),
            AuthorityStatus::Migrating => EntityOwnership::Migrating,
            AuthorityStatus::Unknown => EntityOwnership::Unknown,
        }
    }
    pub fn release(&mut self, e: EntityKey) -> Result<(), RelayError> {
        self.client.release_authority(e)?;
        if self
            .client
            .lease(e)
            .is_some_and(|b| Some(b.owner) != self.client.session_owner())
        {
            self.migrating.insert(e, self.now);
        }
        Ok(())
    }
    pub fn request_lease(&mut self, e: EntityKey, hops: u8) -> Result<(), RelayError> {
        self.client.request_lease(e, hops)?;
        if !self.client.has_state_authority(e) {
            self.migrating.entry(e).or_insert(self.now);
        }
        Ok(())
    }
    /// Only call once the previous owner's ledger and watermark are installed.
    pub fn resume_settlement(&mut self, epoch: u32) {
        if epoch == self.client.topology_epoch() {
            self.settlement_epoch = Some(epoch)
        }
    }
    pub fn settlement_epoch(&self, e: EntityKey) -> Option<u64> {
        let p = self.client.local_peer_id()?;
        let epoch = self.client.topology_epoch();
        (self.client.session_owner() == Some(p)
            && self.settlement_epoch == Some(epoch)
            && self.ownership(e) == EntityOwnership::Local
            && self.migrating.is_empty())
        .then_some(epoch as u64)
    }
    pub fn state(&self, e: EntityKey) -> Option<&RelayState> {
        let binding = self.client.lease(e)?;
        self.states.get(&e).filter(|s| {
            !self.bootstrapping
                && s.authority_epoch == binding.authority_epoch
                && s.teleport_epoch == self.client.teleport_epoch(e)
        })
    }
    pub fn send(
        &mut self,
        e: EntityKey,
        t: BeforeFrame,
        pos: [f32; 3],
        full: &[u8],
    ) -> Result<(), NetError> {
        let b = self
            .client
            .lease(e)
            .ok_or(NetError::InvalidConfig("missing lease"))?;
        if self.ownership(e) != EntityOwnership::Local
            || t < b.effective_tick
            || self.sent.get(&e).is_some_and(|s| s.simulation_tick > t)
        {
            return Err(NetError::InvalidConfig("frozen relay write"));
        }
        let bytes = payload(t, full)?;
        self.client
            .send_state_update(e, pos, &bytes)
            .map_err(|e| NetError::Transport(format!("{e:?}")))?;
        self.sent.insert(
            e,
            Sent {
                simulation_tick: t,
                last_sent_at: self.last_poll_frame.max(t),
                position: pos,
                bytes,
                epoch: b.authority_epoch,
                teleport: self.client.teleport_epoch(e),
            },
        );
        Ok(())
    }
    pub fn poll(
        &mut self,
        now: Timestamp,
        t: BeforeFrame,
        budget: PollBudget,
    ) -> Result<Vec<RelayClientEvent>, NetError> {
        self.now = now;
        self.last_poll_frame = t;
        // A rejected lease has no wire reply. Fall back to the current grant
        // after two seconds. Late grants still supersede that binding.
        self.migrating
            .retain(|_, started| now.0.saturating_sub(started.0) < Timestamp::from_millis(2000).0);
        let mut events = vec![];
        let _ = self.client.poll(now, budget, &mut events);
        let mut refresh = std::collections::BTreeSet::new();
        for event in &events {
            match event {
                RelayClientEvent::Disconnected { .. } => {
                    self.settlement_epoch = None;
                    self.migrating.clear();
                    self.sent.clear();
                    self.recovery_cursor = None;
                    self.states.clear();
                    self.bootstrapping = false;
                }
                RelayClientEvent::TopologySynced { .. } => {
                    self.settlement_epoch = None;
                    self.migrating.clear();
                    self.bootstrapping = true;
                }
                RelayClientEvent::InitialStateReady { .. } => {
                    self.bootstrapping = false;
                    refresh.extend(self.states.keys().chain(self.sent.keys()).copied());
                }
                RelayClientEvent::EntityDespawned { entity, .. } => {
                    self.sent.remove(entity);
                    self.states.remove(entity);
                    self.migrating.remove(entity);
                }
                RelayClientEvent::AuthorityGranted { binding } => {
                    self.migrating.remove(&binding.entity);
                    refresh.insert(binding.entity);
                }
                RelayClientEvent::TeleportAuthorized { entity, .. }
                | RelayClientEvent::RemoteStateUpdated { entity, .. } => {
                    refresh.insert(*entity);
                }
                _ => {}
            }
        }
        for entity in refresh {
            let Some(binding) = self.client.lease(entity) else {
                continue;
            };
            let epoch = binding.authority_epoch;
            let teleport = self.client.teleport_epoch(entity);
            if !self.bootstrapping {
                if self.sent.get(&entity).is_some_and(|s| {
                    s.epoch != epoch
                        || s.teleport != teleport
                        || Some(binding.owner) != self.client.local_peer_id()
                }) {
                    self.sent.remove(&entity);
                }
                if self
                    .states
                    .get(&entity)
                    .is_some_and(|s| s.authority_epoch != epoch || s.teleport_epoch != teleport)
                {
                    self.states.remove(&entity);
                }
            }
            let Some(sample) = self.client.latest_state(entity) else {
                continue;
            };
            let mut r = Reader(&sample.payload);
            let Ok(raw) = r.u64() else { continue };
            let simulation_tick = BeforeFrame(raw);
            if sample.binding != binding
                || sample.teleport_epoch != teleport
                || simulation_tick < binding.effective_tick
                || self.states.get(&entity).is_some_and(|s| {
                    s.authority_epoch == epoch
                        && s.teleport_epoch == teleport
                        && (s.state_seq >= sample.state_seq || s.simulation_tick > simulation_tick)
                })
            {
                continue;
            }
            self.states.insert(
                entity,
                RelayState {
                    simulation_tick,
                    authority_epoch: epoch,
                    state_seq: sample.state_seq,
                    teleport_epoch: teleport,
                    position: sample.position_m,
                    bytes: r.0.to_vec(),
                },
            );
        }
        // Resume at a blocked record, or immediately after the last attempt.
        // A removed cursor naturally advances to its ordered successor.
        const MAX_RECOVERIES: usize = 32;
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let mut remaining = MAX_RECOVERIES;
        let start = self.recovery_cursor;
        let tail = (start.map_or(Unbounded, Included), Unbounded);
        let head = start.map(|key| (Unbounded, Excluded(key)));
        'poll: for range in std::iter::once(tail).chain(head) {
            for (&e, s) in self.sent.range_mut(range) {
                if remaining == 0 {
                    self.recovery_cursor = Some(e);
                    break 'poll;
                }
                if t.get().saturating_sub(s.last_sent_at.get()) >= self.period
                    && !self.migrating.contains_key(&e)
                    && matches!(self.client.authority_status(e),AuthorityStatus::Local(b) if b.authority_epoch==s.epoch)
                    && self.client.teleport_epoch(e) == s.teleport
                {
                    match self.client.send_state_update(e, s.position, &s.bytes) {
                        Ok(()) => s.last_sent_at = t,
                        Err(RelayError::Send(SendError::WouldBlock)) => {
                            self.recovery_cursor = Some(e);
                            break 'poll;
                        }
                        Err(error) => events.push(RelayClientEvent::Fault { error }),
                    }
                    remaining -= 1;
                }
            }
        }
        self.client.driver_mut().flush(now);
        Ok(events)
    }
}
#[test]
fn relay_budget_includes_simulation_tick() {
    assert_eq!(payload(BeforeFrame(1), &[0; 1016]).unwrap().len(), 1024);
    assert!(payload(BeforeFrame(1), &[0; 1017]).is_err())
}
#[test]
fn recovery_after_loss_and_freeze_on_migration() {
    let mut driver =
        InMemoryServerDriver::new(InMemoryConfig::default(), SequentialAuthHook::default());
    let mut owner = RelayClientHost::new(driver.connect_local_client(vec![]), 4);
    let mut guest = RelayClientHost::new(driver.connect_local_client(vec![]), 4);
    let mut server = RelayServerHost::new(RelayConfig::default(), PeerId(1)).unwrap();
    let entity = EntityKey::try_from_raw(1, 0).unwrap();
    for i in 0..40 {
        let t = BeforeFrame(i);
        let now = Timestamp::from_millis(i * 16);
        let _ = server.tick(&mut driver, now, t, Default::default());
        owner.poll(now, t, Default::default()).unwrap();
        if i == 11 {
            let mut dropped = vec![];
            let _ = guest
                .client
                .driver_mut()
                .poll_client(now, &mut dropped, Default::default());
            assert!(dropped.iter().any(|e| matches!(
                e,
                ClientTransportEvent::Message {
                    lane: Lane::UnreliableFast,
                    ..
                }
            )));
        } else {
            guest.poll(now, t, Default::default()).unwrap();
        }
        match i {
            5 => owner.register(entity, [0.; 3]).unwrap(),
            10 => {
                assert_eq!(owner.ownership(entity), EntityOwnership::Local);
                owner.resume_settlement(owner.client().topology_epoch());
                assert!(owner.settlement_epoch(entity).is_some());
                owner.send(entity, t, [1.; 3], b"full").unwrap();
            }

            20 => {
                let state = guest.state(entity).unwrap();
                assert_eq!(state.bytes, b"full");
                assert!(state.state_seq > 1);
                assert_eq!(state.simulation_tick, BeforeFrame(10));
                guest.request_lease(entity, 1).unwrap();
                assert_eq!(guest.ownership(entity), EntityOwnership::Migrating);
                assert!(guest.send(entity, t, [0.; 3], b"denied").is_err());
            }
            30 => {
                assert_eq!(guest.ownership(entity), EntityOwnership::Local);
                assert!(owner.settlement_epoch(entity).is_none());
                guest.release(entity).unwrap();
                assert!(guest.send(entity, t, [1.; 3], b"denied").is_err());
            }
            _ => {}
        }
    }
    assert_eq!(owner.ownership(entity), EntityOwnership::Local);
}

#[test]
fn renewal_rejection_and_owner_promotion_preserve_recovery() {
    let mut driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
    let mut peers = [0, 1, 2].map(|_| RelayClientHost::new(driver.connect_local_client(vec![]), 4));
    let mut server = RelayServerHost::new(
        RelayConfig {
            guest_lease_duration_us: 5_000_000,
            ..Default::default()
        },
        PeerId(1),
    )
    .unwrap();
    let e = EntityKey::try_from_raw(1, 0).unwrap();
    let mut seq = 0;
    for i in 0..170 {
        let now = Timestamp::from_millis(i * 16);
        let frame = BeforeFrame(i);
        if i == 19 {
            driver.disconnect(
                peers[0].client().driver().session_id(),
                DisconnectReason::LocalClose(0),
            );
        }
        let _ = server.tick(&mut driver, now, frame, Default::default());
        for p in &mut peers {
            p.poll(now, frame, Default::default()).unwrap();
        }
        match i {
            4 => peers[0].register(e, [0.; 3]).unwrap(),
            6 => {
                peers[0].release(e).unwrap();
                assert_eq!(peers[0].ownership(e), EntityOwnership::Local);
            }
            8 => peers[1].request_lease(e, 1).unwrap(),
            10 => {
                peers[1].request_lease(e, 1).unwrap();
                peers[1].send(e, frame, [0.; 3], b"first").unwrap();
            }
            15 => peers[1]
                .send(e, BeforeFrame(12), [0.; 3], b"newer")
                .unwrap(),
            18 => seq = peers[2].state(e).unwrap().state_seq,
            30 => {
                assert_eq!(server.barrier().session_owner, PeerId(2));
                let state = peers[2].state(e).unwrap();
                assert_eq!(state.bytes, b"newer");
                assert_eq!(state.simulation_tick, BeforeFrame(12));
                assert!(state.state_seq > seq);
                peers[2].request_lease(e, 255).unwrap();
            }
            _ => {}
        }
    }
    assert_eq!(peers[2].ownership(e), EntityOwnership::Remote(PeerId(2)));
}

#[test]
fn blocked_periodic_send_keeps_events_and_retries() {
    let mut d = InMemoryServerDriver::new(
        InMemoryConfig {
            max_pending_messages: 8,
            ..Default::default()
        },
        SequentialAuthHook::default(),
    );
    let mut owner = RelayClientHost::new(d.connect_local_client(vec![]), 2);
    let mut server = RelayServerHost::new(Default::default(), PeerId(1)).unwrap();
    let e = EntityKey::try_from_raw(1, 0).unwrap();
    let other = EntityKey::try_from_raw(2, 0).unwrap();
    for i in 0..15 {
        let now = Timestamp::from_millis(i * 16);
        let t = BeforeFrame(i);
        let _ = server.tick(&mut d, now, t, Default::default());
        if i == 12 {
            // Saturate the client-to-server direction after the second grant arrived.
            for _ in 0..8 {
                owner.release(e).unwrap();
            }
        }
        let events = owner.poll(now, t, Default::default()).unwrap();
        match i {
            5 => owner.register(e, [0.; 3]).unwrap(),
            10 => owner.send(e, t, [0.; 3], b"sample").unwrap(),
            11 => owner.register(other, [0.; 3]).unwrap(),
            12 => {
                assert!(events.iter().any(|ev|matches!(ev,RelayClientEvent::AuthorityGranted{binding} if binding.entity==other)));
                assert_eq!(owner.sent[&e].last_sent_at, BeforeFrame(10));
            }
            13 => assert_eq!(owner.sent[&e].last_sent_at, t),
            _ => {}
        }
    }
}

#[test]
fn one_periodic_send_per_poll_reaches_every_entity() {
    let mut driver = InMemoryServerDriver::new(
        InMemoryConfig {
            max_pending_messages: 8,
            ..Default::default()
        },
        SequentialAuthHook::default(),
    );
    let mut owner = RelayClientHost::new(driver.connect_local_client(vec![]), 1);
    let mut server = RelayServerHost::new(Default::default(), PeerId(1)).unwrap();
    let keys = [1, 2, 3].map(|i| EntityKey::try_from_raw(i, 0).unwrap());
    let mut sends = [0; 3];
    for i in 0..23 {
        let now = Timestamp::from_millis(i * 16);
        let t = BeforeFrame(i);
        let _ = server.tick(&mut driver, now, t, Default::default());
        if i >= 11 {
            for _ in 0..7 {
                owner.release(keys[0]).unwrap();
            }
        }
        owner.poll(now, t, Default::default()).unwrap();
        if i == 5 {
            for key in keys {
                owner.register(key, [0.; 3]).unwrap();
            }
        }
        if i == 10 {
            for key in keys {
                owner.send(key, t, [0.; 3], b"state").unwrap();
            }
        }
        if i >= 11 {
            for (count, key) in sends.iter_mut().zip(keys) {
                *count += usize::from(owner.sent[&key].last_sent_at == t);
            }
            assert_eq!(sends.iter().sum::<usize>(), (i - 10) as usize);
        }
    }
    assert_eq!(sends, [4; 3]);
}
