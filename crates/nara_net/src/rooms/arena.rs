//! A single poller owns the transport. Arena sees fast traffic and lifecycle only.
use crate::NetError;
use reelback_core::wire_tags::WIRE_TAG_ARENA_INPUT_BUNDLE;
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
        if self.delivered_through != self.frame.get()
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
    poll_cost: (usize, usize),
    control: Vec<InboundMessage>,
    bulk: Vec<InboundMessage>,
    bound: BTreeSet<SessionId>,
    connected: BTreeSet<SessionId>,
    players: usize,
    validate: fn(usize, usize, &[u8]) -> bool,
}
impl<D> ArenaDemux<D> {
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            poll_cost: (0, 0),
            control: vec![],
            bulk: vec![],
            bound: Default::default(),
            connected: Default::default(),
            players: 0,
            validate: |_, _, _| true,
        }
    }
    // Inspect only the input records. Reelback checks sender against its binding,
    // timeline epoch and order before admitting these same records to its queues.
    fn accepts(&self, packet: &[u8]) -> bool {
        let [
            WIRE_TAG_ARENA_INPUT_BUNDLE,
            player,
            _,
            _,
            _,
            _,
            count,
            mut_rest @ ..,
        ] = packet
        else {
            return true;
        };
        let mut rest = mut_rest;
        for _ in 0..*count {
            let Some((header, tail)) = rest.split_first_chunk::<10>() else {
                return false;
            };
            let len = u16::from_le_bytes([header[8], header[9]]);
            let Some((record, tail)) = tail.split_at_checked(len.into()) else {
                return false;
            };
            if !(self.validate)(*player as usize, self.players, record) {
                return false;
            }
            rest = tail;
        }
        rest.is_empty()
    }
    fn retire(&mut self, session: SessionId) {
        self.connected.remove(&session);
        self.bound.remove(&session);
        self.control.retain(|m| m.session != session);
        self.bulk.retain(|m| m.session != session);
    }
    pub fn take_bulk(&mut self) -> Vec<InboundMessage> {
        std::mem::take(&mut self.bulk)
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
        self.poll_cost = (
            events.len(),
            events.iter().map(TransportEvent::budget_bytes).sum(),
        );
        for e in events {
            match e {
                TransportEvent::Connected { session, .. } => {
                    self.connected.insert(session);
                    out.push(e)
                }
                TransportEvent::Message(ref m) if !self.connected.contains(&m.session) => {}
                TransportEvent::Message(ref m)
                    if m.lane == Lane::UnreliableFast && !self.accepts(&m.payload) => {}
                TransportEvent::Message(m) if m.lane == Lane::ReliableBulk => self.bulk.push(m),
                TransportEvent::Message(m) if m.lane == Lane::ReliableOrdered => {
                    self.control.push(m)
                }
                TransportEvent::Disconnected { session, .. } => {
                    self.retire(session);
                    out.push(e)
                }
                _ => out.push(e),
            }
        }
        result
    }
    fn try_send(
        &mut self,
        s: SessionId,
        m: OutboundMessage,
        now: Timestamp,
    ) -> Result<(), RejectedMessage> {
        self.driver.try_send(s, m, now)
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.retire(s);
        self.driver.disconnect(s, r)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        self.driver.payload_limits(s)
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.driver.capabilities(s)
    }
    fn telemetry(&self, s: SessionId, now: Timestamp) -> Option<TransportTelemetry> {
        self.driver.telemetry(s, now)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}
#[cfg(feature = "rollback")]
#[path = "arena_control.rs"]
mod control;
#[cfg(feature = "rollback")]
pub use prediction::*;
#[cfg(feature = "rollback")]
mod prediction {
    use super::*;
    use crate::{
        input::validate_input_mtu,
        participant::{AuthorityDomain, SettledHostEffect},
        rollback::{DesyncForensicsRecorder, ForensicsConfig, StepObservation, StepTick},
        rooms::SettlementCoordinator,
        schema::{HostManifest, NetMode},
    };
    /// Host-specific admission, settlement and rollback poison checks. Called before
    /// the room captures its first frame and after every successful local commit.
    pub trait ArenaBackend: RollbackBackend<Effect = SettledHostEffect, Error = NetError> {
        fn register_host(
            &mut self,
            _: &HostManifest,
            _: &mut SettlementCoordinator,
        ) -> Result<(), NetError> {
            Ok(())
        }
        fn validate_input(_: &Self::Input, _: usize, _: usize) -> Result<(), NetError> {
            Ok(())
        }
        fn needs_resync(&self) -> bool {
            false
        }
        fn checkpoint_tainted(&self) -> bool {
            false
        }
        fn local_committed_at(
            &mut self,
            input: &Self::Input,
            _seat: usize,
            _target: BeforeFrame,
        ) -> Result<(), NetError> {
            self.local_committed(input)
        }
        fn local_committed(&mut self, _: &Self::Input) -> Result<(), NetError> {
            Ok(())
        }
        /// Opens a step capture transaction before entering Reelback. Return true to receive
        /// its committed replay and forward boundaries when the call returns.
        fn begin_step_capture(&mut self, _: ChecksumBasis, _: BeforeFrame) -> bool {
            false
        }
        fn finish_step_capture(&mut self, _: BeforeFrame, _: u64, _: Option<CompletedTick>) {}
        fn update_step_settlement(&mut self, _: Option<CompletedTick>) {}
    }
    type Room<S, D, P> = ArenaRoom<
        ArenaDemux<D>,
        <S as RollbackBackend>::Snapshot,
        <S as RollbackBackend>::Input,
        SettledHostEffect,
        P,
    >;
    pub struct ArenaPoll {
        pub events: Vec<ArenaRoomEvent>,
        pub control: Vec<InboundMessage>,
        pub bulk: Vec<InboundMessage>,
        pub outcome: PollOutcome,
        pub committed: Option<CompletedTick>,
        pub total_replay_steps: u64,
    }
    /// Disconnected slots remain reserved. Stop until the same player rebinds
    /// or install a negotiated checkpoint with explicit delay bridge inputs.
    pub struct ArenaHost<
        S: RollbackBackend<Input = I>,
        I: InputCodec + Clone + PartialEq,
        D: TransportDriver,
        P: InputPredictor<I> = RepeatLastInputPredictor,
    > {
        room: Option<Room<S, D, P>>,
        sim: S,
        pub settlement: SettlementCoordinator,
        manifest: HostManifest,
        pub(super) cached: Option<control::Checkpoint>,
        poisoned: bool,
        mtu: usize,
    }
    impl<
        S: RollbackBackend<Input = I>,
        I: InputCodec + Clone + PartialEq,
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
        S: ArenaBackend + RollbackBackend<Input = I>,
        I: InputCodec + Clone + PartialEq,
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
            if manifest.mode != NetMode::Arena || manifest.max_seats as usize != config.player_count
            {
                return Err(NetError::ManifestMismatch("arena roster".into()));
            }
            manifest.encode()?;
            let mut bytes = vec![];
            I::encode_input(&default, &mut bytes).map_err(transport)?;
            validate_input_mtu(bytes.len(), mtu, false)?;
            let mut driver = ArenaDemux::new(driver);
            driver.players = config.player_count;
            driver.validate = |player, players, bytes| {
                I::decode_input(bytes)
                    .is_ok_and(|input| S::validate_input(&input, player, players).is_ok())
            };
            for player in 0..config.player_count {
                S::validate_input(&default, player, config.player_count)?;
            }
            let mut settlement = SettlementCoordinator::new(AuthorityDomain::ArenaCommitted, 0);
            sim.register_host(&manifest, &mut settlement)?;
            let mut session = DeterministicSession::new(config, default).map_err(transport)?;
            if let Err(e) = session.initialize(&mut sim, manifest.seed) {
                session.close(&mut sim);
                return Err(transport(e));
            }
            Ok(Self {
                room: Some(ArenaRoom::new(driver, session, predictor, 3)),
                sim,
                settlement,
                manifest,
                cached: None,
                poisoned: false,
                mtu,
            })
        }
        pub fn session(&self) -> &DeterministicSession<S::Snapshot, I, SettledHostEffect> {
            self.room.as_ref().expect("open until drop").session()
        }
        pub fn close(self) {
            drop(self)
        }
        pub fn increase_input_delay(&mut self, delay: u8) -> Result<(), NetError> {
            let room = self.room.as_mut().expect("open until drop");
            let s = room.session();
            if delay < s.input_delay()
                || delay > s.config().max_input_delay
                || s.local_input(
                    s.current_frame()
                        .checked_add(s.input_delay().into())
                        .ok_or(NetError::TimelineOverflow("delay"))?,
                )
                .is_some()
            {
                return Err(NetError::InvalidConfig(
                    "invalid delay or frozen local input",
                ));
            }
            room.increase_input_delay(delay);
            Ok(())
        }
        pub fn simulation_mut(&mut self) -> Option<&mut S> {
            (!self.poisoned && !self.sim.needs_resync() && !self.sim.checkpoint_tainted())
                .then_some(&mut self.sim)
        }
        pub fn simulation(&self) -> Option<&S> {
            (!self.poisoned && !self.sim.needs_resync() && !self.sim.checkpoint_tainted())
                .then_some(&self.sim)
        }
        pub fn poll(&mut self, now: Timestamp, budget: PollBudget) -> ArenaPoll {
            let room = self.room.as_mut().expect("open until drop");
            let mut events = vec![];
            let outcome = room.poll(now, budget, &mut events);
            let committed = room.session().frontier().committed();
            self.sim.update_step_settlement(committed);
            ArenaPoll {
                events,
                control: room.driver_mut().take_control(),
                bulk: room.driver_mut().take_bulk(),
                outcome,
                committed,
                total_replay_steps: room.session().total_replay_steps(),
            }
        }
        pub fn bind_peer_player(
            &mut self,
            id: SessionId,
            player: usize,
            peer: &HostManifest,
        ) -> Result<(), NetError> {
            self.bind(id, player, peer, None)
        }

        /// Resume a reserved slot on a new authenticated session. The peer supplies the
        /// settled prefix immediately before its first missing input. A missing or stale
        /// prefix requires checkpoint recovery. Reelback checks the prior peer identity.
        pub fn rebind_reconnecting_peer(
            &mut self,
            id: SessionId,
            player: usize,
            peer: &HostManifest,
            first_missing: BeforeFrame,
            anchor: CheckpointAnchor,
        ) -> Result<(), NetError> {
            self.bind(id, player, peer, Some((first_missing, anchor)))
        }

        fn bind(
            &mut self,
            id: SessionId,
            player: usize,
            peer: &HostManifest,
            progress: Option<(BeforeFrame, CheckpointAnchor)>,
        ) -> Result<(), NetError> {
            self.manifest.verify_compatible(peer)?;
            let room = self.room.as_mut().expect("open until drop");
            if !room.driver_mut().connected.contains(&id) {
                return Err(transport(SendError::NotConnected));
            }
            let result = if let Some((first_missing, anchor)) = progress {
                let session = room.session();
                let prefix = first_missing
                    .checked_sub(1)
                    .and_then(|frame| session.settled_log().prefix_at(frame.after_step()));
                if anchor.basis != session.basis()
                    || first_missing <= session.input_window_origin()
                    || first_missing > session.current_frame()
                    || prefix != Some((anchor.basis.token, anchor.running_prefix))
                {
                    return Err(NetError::Arena(Box::new(ArenaRoomError::NeedsResync(
                        ResyncReason::InputGap,
                    ))));
                }
                let slot = PlayerSlot::try_from(player)
                    .map_err(|_| NetError::Arena(Box::new(ArenaRoomError::InvalidBinding)))?;
                room.rebind_reconnecting_peer(id, slot, Some(first_missing))
            } else {
                room.bind_peer_player(id, player)
            };
            result.map_err(|error| match error {
                ArenaRoomError::NeedsResync(reason) => {
                    NetError::Arena(Box::new(ArenaRoomError::NeedsResync(reason)))
                }
                ArenaRoomError::InvalidBinding => {
                    NetError::Arena(Box::new(ArenaRoomError::InvalidBinding))
                }
                other => transport(other),
            })?;
            room.driver_mut().bound.insert(id);
            Ok(())
        }
        pub(super) fn demux(&mut self) -> &mut ArenaDemux<D> {
            self.room.as_mut().expect("open until drop").driver_mut()
        }
        pub fn disconnect(&mut self, id: SessionId, reason: DisconnectReason) {
            self.demux().disconnect(id, reason)
        }
        pub fn flush(&mut self, now: Timestamp) {
            self.demux().flush(now)
        }
        pub fn send_control(
            &mut self,
            id: SessionId,
            m: OutboundMessage,
            now: Timestamp,
        ) -> Result<(), RejectedMessage> {
            if m.lane != Lane::ReliableOrdered {
                return Err(RejectedMessage {
                    message: m,
                    error: SendError::UnsupportedLane,
                });
            }
            self.room
                .as_mut()
                .expect("open until drop")
                .driver_mut()
                .try_send(id, m, now)
        }
        fn preflight(&mut self, input: &I) -> Result<(), NetError> {
            let room = self.room.as_mut().expect("open until drop");
            let cfg = room.session().config();
            S::validate_input(input, cfg.local_player, cfg.player_count)?;
            let mut bytes = vec![];
            I::encode_input(input, &mut bytes).map_err(transport)?;
            validate_input_mtu(bytes.len(), self.mtu, false)?;
            let driver = room.driver_mut();
            for id in &driver.bound {
                let path = driver
                    .payload_limits(*id)
                    .ok_or_else(|| transport(SendError::NotConnected))?;
                validate_input_mtu(bytes.len(), path.max_unreliable_payload, false)?;
            }
            Ok(())
        }
        pub fn advance(&mut self, input: I, now: Timestamp) -> Result<AdvanceOutcome, NetError> {
            self.advance_lazy(|| input, now)
        }
        /// Sample once per target. Reelback freezes even a waiting frame's input.
        pub fn advance_lazy(
            &mut self,
            input: impl FnOnce() -> I,
            now: Timestamp,
        ) -> Result<AdvanceOutcome, NetError> {
            let room = self.room.as_mut().expect("open until drop");
            let s = room.session();
            let players = s.config().player_count;
            let target = s
                .current_frame()
                .checked_add(s.input_delay() as u64)
                .ok_or(NetError::TimelineOverflow("arena delay"))?;
            if self.sim.needs_resync() {
                return Err(NetError::Arena(Box::new(ArenaRoomError::NeedsResync(
                    ResyncReason::SnapshotUnreachable,
                ))));
            }
            if self.poisoned
                || self.sim.checkpoint_tainted()
                || room.driver_mut().bound.len() + 1 != players
            {
                return Err(NetError::InvalidConfig("arena paused"));
            }
            let input = room
                .session()
                .local_input(target)
                .cloned()
                .unwrap_or_else(input);
            self.preflight(&input)?;
            let room = self.room.as_mut().expect("open until drop");
            let before = room.session().current_frame();
            let replay = self
                .sim
                .begin_step_capture(room.session().basis(), before)
                .then(|| room.session().total_replay_steps());
            let result = room.advance_local_frame(&mut self.sim, input.clone(), now);
            if let Some(prior_replay) = replay {
                let session = room.session();
                // Reelback commits a correction before attempting the live step. The replay
                // counter advances only on commit, even when the returned outcome is an error
                // or WaitingForInputs.
                self.sim.finish_step_capture(
                    session.current_frame(),
                    session.total_replay_steps() - prior_replay,
                    session.frontier().committed(),
                );
            }
            // A send error can follow a committed step. Never consume a wait or retry.
            if room.session().current_frame() > before
                && let Err(e) = self.sim.local_committed_at(
                    &input,
                    room.session().config().local_player,
                    target,
                )
            {
                self.poisoned = true;
                return Err(e);
            }
            self.poisoned |= room.session().status() == SessionStatus::Poisoned;
            if self.sim.needs_resync() {
                return Err(NetError::Arena(Box::new(ArenaRoomError::NeedsResync(
                    ResyncReason::SnapshotUnreachable,
                ))));
            }
            result.map_err(|error| match error {
                ArenaRoomError::RollbackAborted(abort) => {
                    self.poisoned |=
                        matches!(abort.disposition, AbortDisposition::WorldMutated { .. });
                    NetError::Rollback(Box::new(abort))
                }
                other => NetError::Arena(Box::new(other)),
            })
        }
        pub fn settle(
            &mut self,
            generation: u64,
            world: impl FnOnce(&mut S) -> Result<&mut nara_ecs::World, NetError>,
            publish: impl FnMut(&[SettledHostEffect]) -> Result<(), NetError>,
        ) -> Result<(), NetError> {
            if self.simulation().is_none() {
                return Err(NetError::InvalidConfig("poisoned arena"));
            }
            let room = self.room.as_mut().expect("open until drop");
            let world = world(&mut self.sim)?;
            self.settlement.reconcile_after_restore(world, generation)?;
            if let Some(t) = room.session().frontier().committed() {
                self.settlement.drive(
                    world,
                    Some(AuthorityDomain::ArenaCommitted),
                    nara_app::SettlementBoundary {
                        completed_fixed_tick: crate::timeline::settled_to_nara_tick(t)?,
                        restore_generation: generation,
                    },
                    || room.drain_confirmed_effects(),
                    publish,
                )?;
            }
            Ok(())
        }
    }
    impl<I: crate::input::NetworkInput, D: TransportDriver, P: InputPredictor<I>>
        ArenaHost<crate::rollback::NaraSimulation<I>, I, D, P>
    {
        pub fn set_step_observer<T: 'static>(
            &mut self,
            extract: impl Fn(&nara_ecs::World, StepTick) -> T + 'static,
        ) {
            self.sim.set_step_observer(extract);
        }

        pub fn clear_step_observer(&mut self) {
            self.sim.clear_step_observer();
        }

        /// Available even if the next advance or its rescue failed. Captures from an earlier
        /// committed correction can already be ready to present.
        pub fn drain_step_observations<T: 'static>(
            &mut self,
        ) -> Result<Vec<StepObservation<T>>, NetError> {
            self.sim.drain_step_observations()
        }

        pub fn enable_forensics(&mut self, config: ForensicsConfig) {
            self.sim.enable_forensics(config);
        }

        pub fn forensics(&self) -> Option<&DesyncForensicsRecorder> {
            self.sim.forensics()
        }

        pub fn take_forensics(&mut self) -> Option<DesyncForensicsRecorder> {
            self.sim.take_forensics()
        }

        pub fn export_confirmed_portable_checkpoint(
            &self,
            out: &mut Vec<u8>,
        ) -> Result<(BeforeFrame, CheckpointAnchor), NetError> {
            let s = self.room.as_ref().expect("open until drop").session();
            if self.poisoned
                || self.sim.needs_resync()
                || self.sim.checkpoint_tainted()
                || !s.is_live_world_settled()
                || self.settlement.has_pending()
            {
                return Err(NetError::PortableCheckpoint("unsettled arena".into()));
            }
            // Reelback computes the anchor after encoding. Bind the same prefix to the
            // Nara envelope up front, while the committed frontier is stable.
            let anchor = CheckpointAnchor {
                basis: s.basis(),
                running_prefix: s.settled_log().running_prefix(),
            };
            let frame = s.current_frame();
            let delivered = self.settlement.delivered_through();
            if self.sim.tick()? != frame || delivered != frame.get() {
                return Err(NetError::PortableCheckpoint(
                    "undelivered arena effects".into(),
                ));
            }
            self.sim.encode_at(out, Some((anchor, delivered)))?;
            Ok((frame, anchor))
        }
        pub fn resume(
            &mut self,
            bytes: &[u8],
            policy: &ArenaRosterPolicy<I>,
        ) -> Result<BeforeFrame, NetError> {
            let room = self.room.as_mut().expect("open until drop");
            let s = room.session();
            if self.poisoned
                || self.sim.checkpoint_tainted()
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
                s.frontier().committed(),
            )?;
            for (_, input) in &policy.bridge {
                self.preflight(input)?;
            }
            let room = self.room.as_mut().expect("open until drop");
            self.sim.verify_arena_checkpoint(bytes, policy)?;
            let result = room.resume_from_checkpoint(
                &mut self.sim,
                bytes,
                Some(policy.anchor),
                CheckpointDelayPolicy::BridgeInputs(&policy.bridge),
            );
            self.poisoned |= room.session().status() == SessionStatus::Poisoned;
            let frame = result.map_err(crate::rooms::settlement::aborted)?;
            if frame != policy.frame {
                self.poisoned = true;
                return Err(NetError::PortableCheckpoint("wrong anchor frame".into()));
            }
            self.cached = None;
            self.sim.clear_input_conflict();
            self.settlement.install_watermark(policy.delivered_through);
            Ok(frame)
        }
    }
}
