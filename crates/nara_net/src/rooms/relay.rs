//! Lease-based shared authority independent of prediction history.
use crate::{NetError, schema::Reader};
use reelback_core::*;
use reelback_relay::{
    AuthorityStatus, MAX_RELAY_STATE_PAYLOAD, RelayClient, RelayClientError, RelayClientEvent,
    RoomRelayServer,
};
use std::collections::{BTreeMap, BTreeSet};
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
    tick: BeforeFrame,
    position: [f32; 3],
    bytes: Vec<u8>,
    epoch: u32,
    teleport: u32,
}
pub struct RelayClientHost<D> {
    client: RelayClient<D>,
    period: u64,
    sent: BTreeMap<EntityKey, Sent>,
    states: BTreeMap<EntityKey, RelayState>,
    migrating: BTreeSet<EntityKey>,
    settlement_epoch: Option<u32>,
}
impl<D: TransportDriver> RelayClientHost<D> {
    pub fn new(driver: D, recovery_period: u64) -> Self {
        Self {
            client: RelayClient::new(driver),
            period: recovery_period.max(1),
            sent: Default::default(),
            states: Default::default(),
            migrating: Default::default(),
            settlement_epoch: None,
        }
    }
    pub fn client(&self) -> &RelayClient<D> {
        &self.client
    }
    pub fn register(&mut self, e: EntityKey, pos: [f32; 3]) -> Result<(), RelayClientError> {
        self.client.register_entity(e, pos)
    }
    pub fn ownership(&self, e: EntityKey) -> EntityOwnership {
        if self.migrating.contains(&e) {
            return EntityOwnership::Migrating;
        }
        match self.client.authority_status(e) {
            AuthorityStatus::Local(_) => EntityOwnership::Local,
            AuthorityStatus::Remote(p) => EntityOwnership::Remote(p),
            AuthorityStatus::Migrating => EntityOwnership::Migrating,
            AuthorityStatus::Unknown => EntityOwnership::Unknown,
        }
    }
    pub fn release(&mut self, e: EntityKey) -> Result<(), RelayClientError> {
        self.client.release_authority(e)?;
        self.migrating.insert(e);
        self.sent.remove(&e);
        Ok(())
    }
    pub fn request_lease(&mut self, e: EntityKey, hops: u8) -> Result<(), RelayClientError> {
        self.client.request_guest_lease(e, hops)?;
        self.migrating.insert(e);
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
        self.states.get(&e)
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
            || self.sent.get(&e).is_some_and(|s| s.tick > t)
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
                tick: t,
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
        let mut events = vec![];
        let _ = self.client.poll(now, budget, &mut events);
        for event in &events {
            match event {
                RelayClientEvent::Disconnected { .. } | RelayClientEvent::TopologySynced { .. } => {
                    self.settlement_epoch = None;
                    self.migrating.clear();
                    self.sent.clear();
                    self.states.clear()
                }
                RelayClientEvent::EntityDespawned { entity, .. } => {
                    self.sent.remove(entity);
                    self.states.remove(entity);
                    self.migrating.remove(entity);
                }
                RelayClientEvent::AuthorityGranted { binding } => {
                    self.migrating.remove(&binding.entity);
                    self.sent.remove(&binding.entity);
                    self.states.remove(&binding.entity);
                }
                RelayClientEvent::TeleportAuthorized { entity, .. } => {
                    self.sent.remove(entity);
                    self.states.remove(entity);
                }
                RelayClientEvent::RemoteStateUpdated {
                    entity,
                    state_seq,
                    authority_epoch,
                    teleport_epoch,
                    position_m,
                    payload,
                } => {
                    let mut r = Reader(payload);
                    let simulation_tick = BeforeFrame(r.u64()?);
                    if payload.len() > MAX_RELAY_STATE_PAYLOAD
                        || self.client.lease(*entity).is_none_or(|b| {
                            b.authority_epoch != *authority_epoch
                                || simulation_tick < b.effective_tick
                        })
                        || self.client.teleport_epoch(*entity) != *teleport_epoch
                        || self.states.get(entity).is_some_and(|s| {
                            s.authority_epoch == *authority_epoch
                                && (s.state_seq >= *state_seq
                                    || s.simulation_tick > simulation_tick)
                        })
                    {
                        continue;
                    }
                    self.states.insert(
                        *entity,
                        RelayState {
                            simulation_tick,
                            authority_epoch: *authority_epoch,
                            state_seq: *state_seq,
                            teleport_epoch: *teleport_epoch,
                            position: *position_m,
                            bytes: r.0.to_vec(),
                        },
                    );
                }
                _ => {}
            }
        }
        for (&e, s) in &mut self.sent {
            if t.get().saturating_sub(s.tick.get()) >= self.period
                && matches!(self.client.authority_status(e),AuthorityStatus::Local(b) if b.authority_epoch==s.epoch)
                && self.client.teleport_epoch(e) == s.teleport
            {
                self.client
                    .send_state_update(e, s.position, &s.bytes)
                    .map_err(|err| NetError::Transport(format!("{err:?}")))?;
                s.tick = t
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
                .poll(now, &mut dropped, Default::default());
            assert!(
                dropped.iter().any(
                    |e| matches!(e,TransportEvent::Message(m) if m.lane==Lane::UnreliableFast)
                )
            );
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
