//! A single poller owns the transport. Arena sees fast traffic and lifecycle only.
use crate::NetError;
use reelback_core::*;
use std::collections::BTreeSet;

pub struct ArenaRosterPolicy<I> {
    pub reserved_players: usize,
    pub anchor: CheckpointAnchor,
    pub frame: BeforeFrame,
    pub bridge: Vec<(BeforeFrame, I)>,
    /// Verified delivery watermark for this anchor, in Nara ticks.
    pub delivered_through: u64,
}
impl<I> ArenaRosterPolicy<I> {
    pub fn validate(
        &self,
        cfg: &RollbackConfig,
        delay: u8,
        basis: ChecksumBasis,
        committed: Option<CompletedTick>,
    ) -> Result<(), NetError> {
        if self.delivered_through > self.frame.get()
            || self.reserved_players != cfg.player_count
            || self.frame < self.anchor.basis.origin_frame
            || self.anchor.basis == basis && committed.is_some_and(|t| t.0 >= self.frame.get())
            || self.bridge.len() != delay as usize
            || self
                .bridge
                .iter()
                .enumerate()
                .any(|(i, (f, _))| self.frame.checked_add(i as u64) != Some(*f))
        {
            return Err(NetError::InvalidConfig("roster or bridge requires resync"));
        }
        Ok(())
    }
}

pub struct ArenaDemux<D> {
    driver: D,
    control: Vec<InboundMessage>,
    bound: BTreeSet<SessionId>,
}
impl<D> ArenaDemux<D> {
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            control: vec![],
            bound: Default::default(),
        }
    }
    pub fn take_control(&mut self) -> Vec<InboundMessage> {
        std::mem::take(&mut self.control)
    }
}
impl<D: TransportDriver> TransportDriver for ArenaDemux<D> {
    fn poll(
        &mut self,
        now: Timestamp,
        out: &mut Vec<TransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        let mut events = vec![];
        let result = self.driver.poll(now, &mut events, budget);
        for e in events {
            match e {
                TransportEvent::Message(m) if m.lane != Lane::UnreliableFast => {
                    self.control.push(m)
                }
                TransportEvent::Disconnected { session, .. } => {
                    self.bound.remove(&session);
                    out.push(e)
                }
                _ => out.push(e),
            }
        }
        result
    }
    fn try_send(&mut self, s: SessionId, m: OutboundMessage) -> Result<(), RejectedMessage> {
        self.driver.try_send(s, m)
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.driver.disconnect(s, r)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        self.driver.payload_limits(s)
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.driver.capabilities(s)
    }
    fn telemetry(&self, s: SessionId) -> Option<TransportTelemetry> {
        self.driver.telemetry(s)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}
#[cfg(feature = "rollback")]
pub use prediction::*;
#[cfg(feature = "rollback")]
mod prediction {
    use super::*;
    use crate::{
        input::validate_input_mtu,
        participant::{AuthorityDomain, SettledHostEffect},
        rooms::SettlementCoordinator,
        schema::{HostManifest, NetMode},
    };
    type Room<S, D, P> = ArenaRoom<ArenaDemux<D>, S, P, SettledHostEffect>;
    pub struct ArenaPoll<E> {
        pub events: Vec<ArenaRoomEvent<E>>,
        pub control: Vec<InboundMessage>,
        pub outcome: PollOutcome,
        pub committed: Option<CompletedTick>,
        pub total_replay_steps: u64,
        pub reconciled_before_abort: bool,
    }
    /// Disconnected slots remain reserved. Stop until the same player rebinds
    /// or install a negotiated checkpoint with explicit delay bridge inputs.
    pub struct ArenaHost<
        S: RollbackBackend<Input = I>,
        I: InputCodec<I> + Clone + PartialEq,
        D: TransportDriver,
        P: InputPredictor<I> = RepeatLastInputPredictor,
    > {
        room: Option<Room<S, D, P>>,
        sim: S,
        pub settlement: SettlementCoordinator,
        manifest: HostManifest,
        poisoned: bool,
        taint_check: fn(&S) -> bool,
        mtu: usize,
    }
    impl<
        S: RollbackBackend<Input = I>,
        I: InputCodec<I> + Clone + PartialEq,
        D: TransportDriver,
        P: InputPredictor<I>,
    > Drop for ArenaHost<S, I, D, P>
    {
        fn drop(&mut self) {
            if let Some(room) = self.room.take() {
                room.into_session().close(&mut self.sim)
            }
        }
    }
    fn transport(e: impl std::fmt::Debug) -> NetError {
        NetError::Transport(format!("{e:?}"))
    }
    impl<S, I, D, P> ArenaHost<S, I, D, P>
    where
        S: EffectfulBackend<SettledHostEffect> + RollbackBackend<Input = I, Error = NetError>,
        I: InputCodec<I> + Clone + PartialEq,
        D: TransportDriver,
        P: InputPredictor<I>,
    {
        pub fn new(
            mut sim: S,
            driver: D,
            predictor: P,
            default: I,
            config: RollbackConfig,
            manifest: HostManifest,
            mtu: usize,
        ) -> Result<Self, NetError> {
            if config.mode != SessionMode::DeterministicRollback
                || manifest.mode != NetMode::Arena
                || manifest.seed != config.match_seed
                || manifest.max_seats as usize != config.player_count
            {
                return Err(NetError::ManifestMismatch("arena roster".into()));
            }
            manifest.encode()?;
            let mut bytes = vec![];
            I::encode_input(&default, &mut bytes).map_err(transport)?;
            validate_input_mtu(bytes.len(), mtu, false)?;
            let mut session = RollbackSession::new(config, default.clone()).map_err(transport)?;
            if let Err(e) = session.initialize_from_host(&mut sim) {
                session.close(&mut sim);
                return Err(transport(e));
            }
            Ok(Self {
                room: Some(ArenaRoom::new(
                    ArenaDemux::new(driver),
                    session,
                    predictor,
                    default,
                    3,
                )),
                sim,
                settlement: SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0),
                manifest,
                poisoned: false,
                taint_check: |_| false,
                mtu,
            })
        }
        /// App-backed simulations supply App::is_checkpoint_tainted here.
        pub fn with_taint_check(mut self, check: fn(&S) -> bool) -> Self {
            self.taint_check = check;
            self
        }
        pub fn session(&self) -> &RollbackSession<S::Snapshot, I, SettledHostEffect> {
            self.room.as_ref().expect("open until drop").session()
        }
        pub fn close(self) {
            drop(self)
        }
        pub fn simulation(&self) -> Option<&S> {
            (!self.poisoned && !(self.taint_check)(&self.sim)).then_some(&self.sim)
        }
        pub fn poll(&mut self, now: Timestamp, budget: PollBudget) -> ArenaPoll<NetError> {
            let room = self.room.as_mut().expect("open until drop");
            let mut events = vec![];
            let outcome = room.poll(now, budget, &mut events);
            let mut reconciled_before_abort = false;
            for e in &events {
                if let ArenaRoomEvent::RollbackAborted(a) = e {
                    self.poisoned |= matches!(a.disposition, AbortDisposition::WorldMutated { .. });
                    reconciled_before_abort |= a.reconciled_before_abort.is_some()
                }
            }
            ArenaPoll {
                events,
                control: room.driver_mut().take_control(),
                outcome,
                committed: room.session().frontier().committed,
                total_replay_steps: room.session().total_replay_steps(),
                reconciled_before_abort,
            }
        }
        pub fn bind_peer_player(
            &mut self,
            id: SessionId,
            player: usize,
            peer: &HostManifest,
        ) -> Result<(), NetError> {
            self.manifest.verify_compatible(peer)?;
            let room = self.room.as_mut().expect("open until drop");
            room.bind_peer_player(id, player).map_err(transport)?;
            room.driver_mut().bound.insert(id);
            Ok(())
        }
        pub fn send_control(
            &mut self,
            id: SessionId,
            m: OutboundMessage,
        ) -> Result<(), RejectedMessage> {
            if m.lane == Lane::UnreliableFast {
                return Err(RejectedMessage {
                    message: m,
                    error: SendError::UnsupportedLane,
                });
            }
            self.room
                .as_mut()
                .expect("open until drop")
                .driver_mut()
                .try_send(id, m)
        }
        pub fn advance(&mut self, input: I, now: Timestamp) -> Result<AdvanceOutcome, NetError> {
            let room = self.room.as_mut().expect("open until drop");
            let s = room.session();
            let players = s.config().player_count;
            let target = s
                .current_frame()
                .checked_add(s.input_delay() as u64)
                .ok_or(NetError::TimelineOverflow("arena delay"))?;
            let input = s
                .local_sent_history()
                .get(&target)
                .cloned()
                .unwrap_or(input);
            let mut bytes = vec![];
            I::encode_input(&input, &mut bytes).map_err(transport)?;
            validate_input_mtu(bytes.len(), self.mtu, false)?;
            let driver = room.driver_mut();
            if self.poisoned || (self.taint_check)(&self.sim) || driver.bound.len() + 1 != players {
                return Err(NetError::InvalidConfig("arena paused"));
            }
            for id in &driver.bound {
                let path = driver
                    .payload_limits(*id)
                    .ok_or_else(|| transport(SendError::NotConnected))?;
                validate_input_mtu(bytes.len(), path.max_unreliable_payload, false)?
            }
            let result = room.advance_local_frame_effectful(&mut self.sim, input, now);
            self.poisoned |= room.session().status() == SessionStatus::Poisoned;
            result.map_err(transport)
        }
        pub fn settle(
            &mut self,
            generation: u64,
            world: impl FnOnce(&mut S) -> Result<&mut nara_ecs::World, NetError>,
            publish: impl FnOnce(&[SettledHostEffect]) -> Result<(), NetError>,
        ) -> Result<(), NetError> {
            if self.simulation().is_none() {
                return Err(NetError::InvalidConfig("poisoned arena"));
            }
            let room = self.room.as_mut().expect("open until drop");
            let world = world(&mut self.sim)?;
            self.settlement.reconcile_after_restore(world, generation)?;
            if let Some(t) = room.session().frontier().committed {
                self.settlement.drive(
                    world,
                    Some(AuthorityDomain::ArenaCommitted),
                    t,
                    generation,
                    || room.drain_confirmed_effects(),
                    publish,
                )?
            }
            Ok(())
        }
        pub fn export_confirmed_portable_checkpoint(
            &self,
            out: &mut Vec<u8>,
        ) -> Result<(BeforeFrame, CheckpointAnchor), NetError>
        where
            S: PortableCheckpoint<Error = NetError>,
        {
            let s = self.room.as_ref().expect("open until drop").session();
            if self.poisoned
                || (self.taint_check)(&self.sim)
                || !s.is_live_world_settled()
                || self.settlement.has_pending()
            {
                return Err(NetError::PortableCheckpoint("unsettled arena".into()));
            }
            s.export_portable_checkpoint(&self.sim, out)
        }
        pub fn resume(
            &mut self,
            bytes: &[u8],
            policy: &ArenaRosterPolicy<I>,
        ) -> Result<BeforeFrame, NetError>
        where
            S: PortableCheckpoint<Error = NetError>,
        {
            let room = self.room.as_mut().expect("open until drop");
            let s = room.session();
            if self.poisoned
                || (self.taint_check)(&self.sim)
                || self.settlement.has_pending()
                || s.basis() == policy.anchor.basis
                    && policy.delivered_through < self.settlement.delivered_through()
            {
                return Err(NetError::PortableCheckpoint(
                    "unsafe delivery handoff".into(),
                ));
            }
            policy.validate(
                s.config(),
                s.input_delay(),
                s.basis(),
                s.frontier().committed,
            )?;
            let result = room.resume_from_checkpoint(
                &mut self.sim,
                bytes,
                Some(policy.anchor),
                CheckpointDelayPolicy::BridgeInputs(&policy.bridge),
                &mut NoopTelemetrySink,
            );
            self.poisoned |= room.session().status() == SessionStatus::Poisoned;
            let frame = result.map_err(crate::rooms::settlement::aborted)?;
            if frame != policy.frame {
                self.poisoned = true;
                return Err(NetError::PortableCheckpoint("wrong anchor frame".into()));
            }
            self.settlement.install_watermark(policy.delivered_through);
            Ok(frame)
        }
    }
}
