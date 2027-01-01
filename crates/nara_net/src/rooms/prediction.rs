use super::*;
use crate::{participant::SettledHostEffect, timeline::completed_next_before};
/// Compare against the retained prediction at the supplied post-step boundary.
pub trait AuthoritySimulation:
    RollbackBackend<Effect = SettledHostEffect, Error = NetError>
{
    /// Override for custom input codecs with their negotiated versions.
    fn verify_input(manifest: &crate::schema::HostManifest) -> Result<(), NetError> {
        manifest.verify_input::<crate::input::QuantizedInputFrame>()
    }
    /// Override for App-backed simulations to stop on a tainted checkpoint.
    fn is_checkpoint_tainted(&self) -> bool {
        false
    }
    fn needs_correction(
        &self,
        boundary: BeforeFrame,
        projection: &[AuthorityCutV1],
    ) -> Result<bool, NetError>;
    fn apply_projection(&mut self, projection: &[AuthorityCutV1]) -> Result<(), NetError>;
    /// Replace speculative output at the corrected tick. Multi-scope games can
    /// remove individual IDs and re-emit validated effects instead of clearing.
    fn correct_effects(
        _projection: &[AuthorityCutV1],
        effects: &mut AuthoritativeEffects<'_, SettledHostEffect>,
    ) {
        effects.clear()
    }
}
use crate::rooms::settlement::aborted;
type Prediction<S> = AuthoritativeSession<
    <S as RollbackBackend>::Snapshot,
    <S as RollbackBackend>::Input,
    SettledHostEffect,
>;
/// Mode B admission. Poisoned simulations require a new session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredictionState {
    Normal,
    NeedsBaseline,
    Readmitting,
    Unrecoverable,
}

use std::sync::Arc;

/// Tracks connection identity even when independent servers reuse a SessionId.
pub struct PredictionRoom<D: ClientTransport> {
    inner: ClientRoom<D>,
    connection: Arc<()>,
}
impl<D: ClientTransport> From<ClientRoom<D>> for PredictionRoom<D> {
    fn from(inner: ClientRoom<D>) -> Self {
        Self {
            inner,
            connection: Arc::new(()),
        }
    }
}
impl<D: ClientTransport> std::ops::Deref for PredictionRoom<D> {
    type Target = ClientRoom<D>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl<D: ClientTransport> PredictionRoom<D> {
    pub fn poll(
        &mut self,
        now: Timestamp,
        budget: PollBudget,
        events: &mut Vec<ClientRoomEvent>,
    ) -> PollOutcome {
        let start = events.len();
        let outcome = self.inner.poll(now, budget, events);
        if events[start..]
            .iter()
            .any(|e| matches!(e, ClientRoomEvent::Connected { .. }))
        {
            self.connection = Arc::new(());
        }
        outcome
    }
    pub fn signal_in_game(&mut self) -> Result<(), SendError> {
        self.inner.signal_in_game()
    }
}

pub struct AuthorityClientHost<S: AuthoritySimulation, D: ClientTransport> {
    pub room: PredictionRoom<D>,
    connection: Arc<()>,
    admitted: bool,
    connected: bool,
    state: PredictionState,
    default_input: S::Input,
    #[cfg(test)]
    offline: bool,
    pub settlement: crate::rooms::SettlementCoordinator,
    simulation: S,
    prediction: Prediction<S>,
    submitted: Option<BeforeFrame>,
    match_seed: u64,
    scopes: BTreeSet<ScopeId>,
    queue: CutQueue,
    applied: BTreeSet<Key>,
    pub epochs: ScopeEpochTracker,
    pub quarantine: QuarantineTable,
}
impl<S: AuthoritySimulation, D: ClientTransport> Drop for AuthorityClientHost<S, D> {
    fn drop(&mut self) {
        self.prediction.close(&mut self.simulation)
    }
}
impl<S: AuthoritySimulation, D: ClientTransport> AuthorityClientHost<S, D> {
    pub fn new(
        room: ClientRoom<D>,
        mut simulation: S,
        cfg: RollbackConfig,
        match_seed: u64,
        default: S::Input,
        required: &[ScopeId],
    ) -> Result<Self, NetError> {
        if required.is_empty() || required.len() > MAX_SCOPES {
            return Err(invalid("scope count"));
        }
        if simulation.is_checkpoint_tainted() {
            return Err(invalid("tainted simulation"));
        }
        let mut prediction = AuthoritativeSession::new(cfg, default.clone())
            .map_err(|_| invalid("prediction config"))?;
        if let Err(e) = prediction.initialize(&mut simulation, match_seed) {
            prediction.close(&mut simulation);
            return Err(invalid(&format!("{e:?}")));
        }
        prediction.set_required_scopes(required, &mut NoopTelemetrySink);
        let room = PredictionRoom::from(room);
        Ok(Self {
            connection: room.connection.clone(),
            connected: room.is_connected(),
            state: PredictionState::Readmitting,
            default_input: default,
            #[cfg(test)]
            offline: false,
            room,
            admitted: false,
            settlement: crate::rooms::SettlementCoordinator::new(
                crate::participant::AuthorityDomain::AuthoritativeClientAllScopes,
                0,
            ),
            simulation,
            prediction,
            submitted: None,
            match_seed,
            scopes: required.iter().copied().collect(),
            queue: Default::default(),
            applied: Default::default(),
            epochs: ScopeEpochTracker::new(),
            quarantine: QuarantineTable::new(),
        })
    }
    #[cfg(test)]
    pub(crate) fn offline(
        room: ClientRoom<D>,
        simulation: S,
        cfg: RollbackConfig,
        match_seed: u64,
        default: S::Input,
        required: &[ScopeId],
    ) -> Result<Self, NetError> {
        let mut host = Self::new(room, simulation, cfg, match_seed, default, required)?;
        host.offline = true;
        host.state = PredictionState::Normal;
        Ok(host)
    }
    /// Replacing a connected room requires a fresh baseline and manifest, even for reused IDs.
    pub fn replace_room(&mut self, room: ClientRoom<D>) {
        self.room = room.into();
    }
    fn connection_changed(&self) -> bool {
        self.connected != self.room.is_connected()
            || !Arc::ptr_eq(&self.connection, &self.room.connection)
    }
    fn prefix_delivered(&self) -> Result<bool, NetError> {
        let committed = self
            .prediction
            .frontier()
            .committed()
            .map(crate::timeline::settled_to_nara_tick)
            .transpose()?;
        Ok(!self.settlement.has_pending()
            && committed.is_none_or(|t| t == self.settlement.delivered_through()))
    }
    fn sync_session(&mut self) -> Result<(), NetError> {
        if self.prediction_state() == PredictionState::Unrecoverable {
            return Err(invalid("unrecoverable prediction session"));
        }
        let current = self.room.is_connected();
        if self.connection_changed() {
            if self.connected {
                if !self.prefix_delivered()? {
                    return Err(invalid("settle committed prefix before reconnect"));
                }
                self.settlement.reset_session()?;
                self.admitted = false;
                self.state = PredictionState::NeedsBaseline;
                self.prediction.close(&mut self.simulation);
                self.prediction = AuthoritativeSession::new(
                    *self.prediction.config(),
                    self.default_input.clone(),
                )
                .map_err(|_| invalid("prediction reset"))?;
                self.queue = CutQueue::default();
                self.applied.clear();
                self.epochs = ScopeEpochTracker::new();
                self.quarantine = QuarantineTable::new();
            }
            self.connection = self.room.connection.clone();
            self.connected = current;
        }
        (current && self.room.stage() == PeerStage::InGame)
            .then_some(())
            .ok_or_else(|| invalid("not in game"))
    }
    pub fn prediction_state(&self) -> PredictionState {
        let broken = self.prediction.status() == SessionStatus::Poisoned
            || self.simulation.is_checkpoint_tainted();
        if broken
            && (self.state != PredictionState::NeedsBaseline
                || !matches!(self.prefix_delivered(), Ok(true)))
        {
            return PredictionState::Unrecoverable;
        }
        if (self.connection_changed() && self.connected) || self.queue.needs_resync() {
            return PredictionState::NeedsBaseline;
        }
        self.state
    }
    /// Replace the speculative branch after history loss or reconnect. Preserve the
    /// same match's irreversible frontier and require a fresh manifest handshake.
    pub fn install_baseline(&mut self, mut simulation: S) -> Result<(), NetError> {
        #[cfg(test)]
        let offline = self.offline;
        #[cfg(not(test))]
        let offline = false;
        if !offline {
            self.sync_session()?;
        }
        if self.prediction_state() != PredictionState::NeedsBaseline
            || simulation.is_checkpoint_tainted()
            || !self.prefix_delivered()?
            || simulation.tick()?.get() < self.settlement.delivered_through()
        {
            return Err(invalid("unexpected or unsafe baseline"));
        }
        let mut next =
            AuthoritativeSession::new(*self.prediction.config(), self.default_input.clone())
                .map_err(|_| invalid("baseline config"))?;
        if next.initialize(&mut simulation, self.match_seed).is_err() {
            next.close(&mut simulation);
            return Err(invalid("baseline initialization"));
        }
        next.set_required_scopes(
            &self.scopes.iter().copied().collect::<Vec<_>>(),
            &mut NoopTelemetrySink,
        );
        self.prediction.close(&mut self.simulation);
        self.settlement.invalidate_restore_generation();
        self.queue = CutQueue::default();
        self.applied.clear();
        self.epochs = ScopeEpochTracker::new();
        self.quarantine = QuarantineTable::new();
        self.admitted = false;
        self.simulation = simulation;
        self.prediction = next;
        self.submitted = None;
        self.state = if offline {
            PredictionState::Normal
        } else {
            PredictionState::Readmitting
        };
        Ok(())
    }
    fn require_admission(&mut self) -> Result<(), NetError> {
        #[cfg(test)]
        if self.offline && self.prediction_state() == PredictionState::Normal {
            return Ok(());
        }
        self.sync_session()?;
        if !self.admitted || self.prediction_state() != PredictionState::Normal {
            return Err(invalid("manifest or fresh baseline required"));
        }
        Ok(())
    }
    pub fn simulation(&self) -> Option<&S> {
        (self.prediction_state() == PredictionState::Normal
            && self.connected == self.room.is_connected())
        .then_some(&self.simulation)
    }
    pub fn prediction(&self) -> &Prediction<S> {
        &self.prediction
    }
    pub fn receive_cut(&mut self, c: AuthorityCutV1) -> Result<bool, NetError> {
        self.require_admission()?;
        if !self.scopes.contains(&c.scope) {
            return Err(invalid("unexpected scope"));
        }
        if self
            .prediction
            .frontier()
            .committed()
            .is_some_and(|t| c.tick <= t)
        {
            return Ok(false);
        }
        let current = self.prediction.current_frame().get();
        if c.tick.0 > current.saturating_add(MAX_CUTS as u64) {
            return Err(invalid("future cut, retry later"));
        }
        if current.saturating_sub(c.tick.0) > self.prediction.config().snapshot_capacity as u64 {
            self.state = PredictionState::NeedsBaseline;
            return Err(invalid("outside history, resync required"));
        }
        let inserted = self.queue.insert(c);
        if self.queue.needs_resync() {
            self.state = PredictionState::NeedsBaseline;
        }
        inserted
    }
    pub fn receive_remote(
        &mut self,
        player: usize,
        frame: BeforeFrame,
        input: S::Input,
    ) -> Result<(), NetError> {
        self.require_admission()?;
        self.prediction
            .receive_remote_input(player, frame, input)
            .map_err(|_| invalid("remote input window"))?;
        Ok(())
    }
    /// Process after InGameConfirmed. The application owns the retry of
    /// rejected ordered sends and hands replies to receive_control.
    pub fn send_manifest(
        &mut self,
        manifest: &crate::schema::HostManifest,
    ) -> Result<(), NetError> {
        self.sync_session()?;
        if !matches!(
            self.prediction_state(),
            PredictionState::Normal | PredictionState::Readmitting
        ) {
            return Err(invalid("fresh baseline required"));
        }
        self.check_manifest(manifest)?;
        self.room
            .inner
            .send_app_message(Lane::ReliableOrdered, &manifest.encode()?)
            .map_err(|e| NetError::Transport(e.to_string()))
    }
    fn check_manifest(&self, m: &crate::schema::HostManifest) -> Result<(), NetError> {
        S::verify_input(m)?;
        if m.mode != crate::schema::NetMode::Authoritative
            || m.schema_fingerprint != self.room.schemas().fingerprint()
            || m.seed != self.match_seed
        {
            return Err(NetError::ManifestMismatch("prediction config".into()));
        }
        Ok(())
    }
    pub fn receive_control(
        &mut self,
        local: &crate::schema::HostManifest,
        bytes: &[u8],
    ) -> Result<(), NetError> {
        self.sync_session()?;
        if !matches!(
            self.prediction_state(),
            PredictionState::Normal | PredictionState::Readmitting
        ) {
            return Err(invalid("fresh baseline required"));
        }
        if bytes.starts_with(b"NHM1") {
            self.check_manifest(local)?;
            local.verify_compatible(&crate::schema::HostManifest::decode(bytes)?)?;
            self.admitted = true;
            self.state = PredictionState::Normal;
        } else {
            if !self.admitted {
                return Err(invalid("manifest not confirmed"));
            }
            self.receive_cut(AuthorityCutV1::decode(bytes)?)?;
        }
        Ok(())
    }
    /// While waiting for a baseline, only the retained committed prefix may drain.
    pub fn settle(
        &mut self,
        generation: u64,
        world: impl FnOnce(&mut S) -> Result<&mut nara_ecs::World, NetError>,
        publish: impl FnMut(&[SettledHostEffect]) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        if self.prediction_state() == PredictionState::NeedsBaseline {
            if self.simulation.is_checkpoint_tainted()
                || self.prediction.status() == SessionStatus::Poisoned
                || self.prediction.frontier().committed().is_none()
                || self.prefix_delivered()?
            {
                return Err(invalid("no recoverable committed prefix"));
            }
        } else {
            self.require_admission()?;
        }
        let w = world(&mut self.simulation)?;
        self.settlement.reconcile_after_restore(w, generation)?;
        if let Some(t) = self.prediction.frontier().committed() {
            self.settlement.drive(
                w,
                Some(crate::participant::AuthorityDomain::AuthoritativeClientAllScopes),
                nara_app::SettlementBoundary {
                    completed_fixed_tick: crate::timeline::settled_to_nara_tick(t)?,
                    restore_generation: generation,
                },
                || self.prediction.drain_confirmed_effects(),
                publish,
            )?;
        }
        Ok(())
    }
    pub fn send_input(&mut self, tick: CompletedTick, bytes: &[u8]) -> Result<(), NetError> {
        self.require_admission()?;
        let mtu = self
            .room
            .payload_limits()
            .ok_or_else(|| invalid("disconnected"))?
            .max_unreliable_payload;
        crate::input::validate_input_mtu(bytes.len(), mtu.saturating_sub(12), true)?;
        self.room
            .inner
            .send_input(tick, bytes)
            .map_err(|e| NetError::Transport(e.to_string()))
    }
    fn rewind(
        &mut self,
        restore: BeforeFrame,
        enable: &mut impl FnMut(&mut S, EntityKey) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        let invalidated = self.prediction.drain_invalidated_authoritative_patches();
        for (scope, t) in invalidated {
            if !self.queue.groups.contains_key(&(t, scope)) {
                self.state = PredictionState::NeedsBaseline;
                return Err(invalid("missing patch, resync required"));
            }
        }
        for &(entity, _) in self.quarantine.stage_rollback_cancellations(restore) {
            if enable(&mut self.simulation, entity).is_err() {
                self.quarantine.discard_staged_cancellations();
                self.state = PredictionState::NeedsBaseline;
                return Err(invalid("replica reactivation failed, resync required"));
            }
        }
        self.quarantine.commit_staged_cancellations();
        // Reliable shards describe the authority timeline, independent of local replay.
        self.applied.retain(|(t, _)| t.0 < restore.get());
        Ok(())
    }
    /// Require contiguous full cuts per scope. Future or incomplete projections
    /// wait in the bounded queue until the world and structural epoch catch up.
    pub fn reconcile(&mut self, predictor: &impl InputPredictor<S::Input>) -> Result<(), NetError> {
        self.reconcile_with(predictor, |_, _| {
            Err(invalid("missing replica reactivation"))
        })
    }
    pub fn reconcile_with(
        &mut self,
        predictor: &impl InputPredictor<S::Input>,
        mut enable: impl FnMut(&mut S, EntityKey) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        self.require_admission()?;
        let mut sink = NoopTelemetrySink;
        if let ReconcileOutcome::Replayed { restore_frame, .. } = self
            .prediction
            .execute_reconcile(&mut self.simulation, predictor, &mut sink)
            .map_err(aborted)?
        {
            self.rewind(restore_frame, &mut enable)?
        }
        let start = self.prediction.frontier().committed().map_or(
            Ok(self.prediction.basis().origin_frame),
            completed_next_before,
        )?;
        let keys: Vec<_> = self.queue.groups.keys().copied().collect();
        for (tick, scope) in keys {
            let boundary = completed_next_before(tick)?;
            if boundary > self.prediction.current_frame() {
                break;
            }
            if tick.0 < start.get()
                || self.applied.contains(&(tick, scope))
                || tick.0 > start.get()
                    && !self.applied.contains(&(CompletedTick(tick.0 - 1), scope))
            {
                continue;
            }
            if self.prediction.current_frame().get().saturating_sub(tick.0)
                > self.prediction.config().snapshot_capacity as u64
            {
                self.state = PredictionState::NeedsBaseline;
                return Err(invalid("queued cut outside history, resync required"));
            }
            let Some(parts) = self.queue.materialize(tick, scope, &self.epochs) else {
                continue;
            };
            if self.simulation.needs_correction(boundary, parts)? {
                self.prediction
                    .execute_authoritative_reconcile(
                        &mut self.simulation,
                        scope,
                        tick,
                        |tick, sim| {
                            if sim.tick()? != completed_next_before(tick)? {
                                return Err(invalid("wrong patch boundary"));
                            }
                            sim.apply_projection(parts)
                        },
                        EffectReconcile::Custom(&mut |effects| S::correct_effects(parts, effects)),
                        predictor,
                        &mut sink,
                    )
                    .map_err(aborted)?;
                self.rewind(boundary, &mut enable)?
            } else if !self.prediction.record_authoritative_cut(scope, tick)
                || !self.prediction.confirm_authoritative_reconciled(
                    scope,
                    tick,
                    AuthoritativeDigest::Unchanged,
                    &mut sink,
                )
            {
                return Err(invalid("confirmation rejected"));
            }
            self.applied.insert((tick, scope));
        }
        if let Some(t) = self.prediction.frontier().committed() {
            self.applied.retain(|k| k.0 > t);
            self.queue.retire_through(t)
        }
        Ok(())
    }
    pub fn advance(
        &mut self,
        input: S::Input,
        predictor: &impl InputPredictor<S::Input>,
    ) -> Result<AdvanceOutcome, NetError> {
        self.advance_with(input, predictor, |_, _| {
            Err(invalid("missing replica reactivation"))
        })
    }
    /// Reconcile and advance, reactivating replicas whose quarantined exits were rewound.
    pub fn advance_with(
        &mut self,
        input: S::Input,
        predictor: &impl InputPredictor<S::Input>,
        enable: impl FnMut(&mut S, EntityKey) -> Result<(), NetError>,
    ) -> Result<AdvanceOutcome, NetError> {
        self.reconcile_with(predictor, enable)?;
        let s = &mut self.prediction;
        let target = s
            .current_frame()
            .checked_add(s.input_delay() as u64)
            .ok_or_else(|| invalid("frame overflow"))?;
        if self.submitted != Some(target) {
            let (frame, _) = s
                .submit_local_input(input)
                .map_err(|_| invalid("submit input"))?;
            self.submitted = Some(frame);
        }
        s.execute_advance(&mut self.simulation, predictor, &mut NoopTelemetrySink)
            .map_err(aborted)
    }
    /// The callback disables all local interaction (including physics) before
    /// publishing a logical exit. Final release is deferred to reclaim.
    pub fn quarantine_exit(
        &mut self,
        entity: EntityKey,
        tick: CompletedTick,
        disable: impl FnOnce(&mut S, EntityKey) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        self.require_admission()?;
        disable(&mut self.simulation, entity)?;
        self.quarantine.quarantine_on_exit(entity, tick);
        Ok(())
    }
    pub fn reenter(
        &mut self,
        entity: EntityKey,
        enable: impl FnOnce(&mut S, EntityKey) -> Result<(), NetError>,
    ) -> Result<bool, NetError> {
        self.require_admission()?;
        if !self.quarantine.is_quarantined(entity) {
            return Ok(false);
        }
        enable(&mut self.simulation, entity)?;
        Ok(self.quarantine.cancel_on_reentry(entity))
    }
    pub fn reclaim(
        &mut self,
        mut safe_release: impl FnMut(&mut S, EntityKey) -> Result<bool, NetError>,
    ) -> Result<(), NetError> {
        self.require_admission()?;
        if let Some(t) = self.prediction.frontier().committed() {
            for (e, exit) in self.quarantine.eligible_for_reclaim(t) {
                if safe_release(&mut self.simulation, e)? {
                    self.quarantine.confirm_reclaimed(e, exit);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Replica {
        tick: u64,
        tainted: bool,
        fail_restore: bool,
    }
    impl RollbackBackend for Replica {
        type Snapshot = u64;
        type Input = u32;
        type Effect = SettledHostEffect;
        type Error = NetError;
        fn tick(&self) -> Result<BeforeFrame, NetError> {
            Ok(BeforeFrame(self.tick))
        }
        fn capture(&mut self, slot: &mut Option<u64>) -> Result<(), NetError> {
            *slot = Some(self.tick);
            Ok(())
        }
        fn restore(&mut self, tick: &u64) -> Result<(), NetError> {
            if self.fail_restore {
                return Err(invalid("restore failed"));
            }
            self.tick = *tick;
            Ok(())
        }
        fn step(
            &mut self,
            _: BeforeFrame,
            _: &[u32],
            _: &mut StepContext<'_, Self::Effect>,
        ) -> Result<(), NetError> {
            self.tick += 1;
            Ok(())
        }
        fn state_digest(&self) -> Result<[u8; 32], NetError> {
            Ok([0; 32])
        }
    }
    impl AuthoritySimulation for Replica {
        fn is_checkpoint_tainted(&self) -> bool {
            self.tainted
        }
        fn needs_correction(&self, _: BeforeFrame, _: &[AuthorityCutV1]) -> Result<bool, NetError> {
            Ok(false)
        }
        fn apply_projection(&mut self, _: &[AuthorityCutV1]) -> Result<(), NetError> {
            unreachable!()
        }
    }

    type Host = AuthorityClientHost<Replica, InMemoryClientDriver>;
    fn client() -> (Host, ServerRoom) {
        let driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let table = wire::SchemaTable::new();
        let room = ClientRoom::new(
            driver.connect_local_client(vec![]),
            table.clone(),
            Default::default(),
        );
        let mut server = ServerRoom::new(table, Default::default());
        server.mount_driver(driver);
        let host = Host::new(
            room,
            Replica::default(),
            RollbackConfig::new(2, 0, 6, 0),
            5,
            0,
            &[ScopeId::DEFAULT],
        )
        .unwrap();
        (host, server)
    }
    #[test]
    fn advance_reactivates_quarantined_replicas_on_remote_correction() {
        let (mut host, _server) = client();
        host.offline = true;
        host.state = PredictionState::Normal;
        let predictor = RepeatLastInputPredictor;
        host.advance(0, &predictor).unwrap();
        let key = EntityKey::try_from_raw(9, 1).unwrap();
        host.quarantine_exit(key, CompletedTick(0), |_, _| Ok(()))
            .unwrap();
        host.receive_remote(1, BeforeFrame(0), 7).unwrap();
        let mut enabled = vec![];
        host.advance_with(0, &predictor, |_, e| {
            enabled.push(e);
            Ok(())
        })
        .unwrap();
        assert_eq!(enabled, [key]);
        assert!(!host.quarantine.is_quarantined(key));
        assert_eq!(host.simulation().unwrap().tick, 2);
    }
    #[test]
    fn taint_during_manifest_handshake_blocks_readmission() {
        let (mut host, mut server) = client();
        for i in 1..=10 {
            let now = Timestamp::from_millis(i * 16);
            let _ = server.poll(now, Default::default(), &mut vec![]);
            let mut events = vec![];
            let _ = host.room.poll(now, Default::default(), &mut events);
            for event in events {
                if matches!(event, ClientRoomEvent::Connected { .. }) {
                    host.room.signal_in_game().unwrap();
                }
            }
            if host.room.stage() == PeerStage::InGame {
                break;
            }
        }
        host.sync_session().unwrap();
        let mut manifest = crate::schema::manifest::fixture();
        manifest.mode = crate::schema::NetMode::Authoritative;
        manifest.schema_fingerprint = host.room.schemas().fingerprint();
        host.check_manifest(&manifest).unwrap();
        assert_eq!(host.prediction_state(), PredictionState::Readmitting);
        host.simulation.tainted = true;
        assert_eq!(host.prediction_state(), PredictionState::Unrecoverable);
        assert!(host.send_manifest(&manifest).is_err());
        assert!(
            host.receive_control(&manifest, &manifest.encode().unwrap())
                .is_err()
        );
        assert!(!host.admitted);
        assert_eq!(host.state, PredictionState::Readmitting);
    }
    #[test]
    fn broken_baseline_can_only_be_replaced_after_prefix_delivery() {
        let (mut host, _server) = client();
        host.offline = true;
        host.state = PredictionState::Normal;
        let predictor = RepeatLastInputPredictor;
        host.advance(0, &predictor).unwrap();
        host.receive_cut(AuthorityCutV1 {
            required_structural_epoch: 0,
            expected_parts: 1,
            ..super::super::tests::cut(0)
        })
        .unwrap();
        host.reconcile(&predictor).unwrap();
        assert!(!host.prefix_delivered().unwrap());
        host.advance(0, &predictor).unwrap();
        host.receive_remote(1, BeforeFrame(1), 7).unwrap();
        host.simulation.fail_restore = true;
        assert!(host.reconcile(&predictor).is_err());
        assert_eq!(host.prediction.status(), SessionStatus::Poisoned);
        for state in [
            PredictionState::Normal,
            PredictionState::Readmitting,
            PredictionState::NeedsBaseline,
        ] {
            host.state = state;
            assert_eq!(host.prediction_state(), PredictionState::Unrecoverable);
        }
        host.settlement.install_watermark(1);
        assert_eq!(host.prediction_state(), PredictionState::NeedsBaseline);
    }
}
