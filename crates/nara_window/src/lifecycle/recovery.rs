use super::*;
use LifecycleEffect as Effect;
use LifecycleReason as Reason;
use RecoveryPhase as Phase;
use TransitionOutcome as Outcome;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Owner {
    Surface(WindowId),
    Gpu,
    Audio,
}
use Owner::*;
impl Owner {
    pub(super) fn domain(self) -> RecoveryDomain {
        match self {
            Surface(_) => RecoveryDomain::Surface,
            Gpu => RecoveryDomain::Gpu,
            Audio => RecoveryDomain::Audio,
        }
    }
    fn delays(self) -> &'static [u64] {
        self.domain().delays_ms()
    }
}
impl RecoveryDomain {
    pub const fn delays_ms(self) -> &'static [u64] {
        match self {
            Self::Surface => &[16, 32, 64, 128, 256, 512],
            Self::Gpu => &[100, 250, 500, 1000],
            Self::Audio => &[100, 250, 500],
        }
    }
}
impl RecoveryState {
    pub(super) fn idle(phase: Phase) -> Self {
        Self {
            phase,
            attempts: 0,
            next_retry_ms: None,
            in_flight: None,
            scheduled: None,
        }
    }
    pub(super) fn settle(&mut self, phase: Phase) {
        *self = Self {
            attempts: self.attempts,
            ..Self::idle(phase)
        };
    }
    fn matches(&self, t: RecoveryTicket) -> bool {
        self.scheduled == Some(t) || self.in_flight == Some(t)
    }
}
impl Reducer {
    pub(super) fn owner(&self, t: RecoveryTicket) -> Option<Owner> {
        match t.domain {
            RecoveryDomain::Gpu => Some(Gpu),
            RecoveryDomain::Audio => Some(Audio),
            RecoveryDomain::Surface => self
                .windows
                .iter()
                .find_map(|(&id, w)| w.recovery.matches(t).then_some(Surface(id))),
        }
    }
    pub(super) fn recovery(&self, owner: Owner) -> &RecoveryState {
        match owner {
            Gpu => &self.gpu,
            Audio => &self.audio,
            Surface(id) => &self.windows[&id].recovery,
        }
    }
    fn recovery_mut(&mut self, owner: Owner) -> &mut RecoveryState {
        match owner {
            Gpu => &mut self.gpu,
            Audio => &mut self.audio,
            Surface(id) => {
                &mut self
                    .windows
                    .get_mut(&id)
                    .expect("registered window")
                    .recovery
            }
        }
    }
    pub(super) fn eligible(&self, owner: Owner) -> bool {
        if self.application != ApplicationPhase::Active {
            return false;
        }
        let drawable = |w: &WindowLifecycleState| !w.closing && !w.occluded && !w.zero_extent;
        match owner {
            Surface(id) => {
                drawable(&self.windows[&id])
                    && matches!(self.gpu.phase, Phase::Available | Phase::Invalidated)
            }
            Gpu | Audio => self.windows.is_empty() || self.windows.values().any(drawable),
        }
    }
    /// The host arms one timer and feeds the returned ticket back through RetryDue.
    pub fn next_retry(&self) -> Option<(u64, RecoveryTicket)> {
        [Gpu, Audio]
            .into_iter()
            .chain(self.windows.keys().copied().map(Surface))
            .filter_map(|owner| {
                let state = self.recovery(owner);
                if !self.eligible(owner) || state.phase != Phase::Backoff {
                    return None;
                }
                Some((state.next_retry_ms?, state.scheduled?))
            })
            .min_by_key(|(ms, t)| (*ms, t.request_serial))
    }
    pub fn next_wake(&self) -> Option<u64> {
        self.next_retry().map(|(ms, _)| ms)
    }
    fn serial(&mut self) -> Result<NonZeroU64, LifecycleError> {
        self.next_serial = self
            .next_serial
            .checked_add(1)
            .ok_or(LifecycleError::SerialExhausted)?;
        NonZeroU64::new(self.next_serial).ok_or(LifecycleError::SerialExhausted)
    }
    pub(super) fn retire(
        &mut self,
        owner: Owner,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(), LifecycleError> {
        let (generation, source_binding, source_epoch, command) = match owner {
            Surface(id) => {
                let w = &self.windows[&id];
                (
                    Some(w.generation.non_zero()),
                    w.surface_generation,
                    self.gpu_epoch,
                    Effect::RequestSurfaceRetirement(id),
                )
            }
            Gpu => (None, None, self.gpu_epoch, Effect::RequestDeviceRetirement),
            Audio => (None, None, self.audio_epoch, Effect::RequestAudioRetirement),
        };
        let t = RecoveryTicket {
            domain: owner.domain(),
            request_serial: self.serial()?,
            window_generation: generation,
            source_epoch,
            source_binding,
        };
        let state = self.recovery_mut(owner);
        state.settle(Phase::WaitingForRetirement);
        state.scheduled = Some(t);
        sink.emit(command)
    }
    // Bootstrap failures have no live binding or epoch to retire.
    pub(super) fn initial_failure(
        &mut self,
        owner: Owner,
    ) -> Result<(Outcome, Reason), LifecycleError> {
        if self.recovery(owner).phase != Phase::Invalidated {
            return Ok((Outcome::Rejected, Reason::StaleTicket));
        }
        let window_generation = match owner {
            Surface(id) => Some(self.windows[&id].generation.non_zero()),
            _ => None,
        };
        self.backoff(
            owner,
            RecoveryTicket {
                domain: owner.domain(),
                request_serial: NonZeroU64::MIN,
                window_generation,
                source_epoch: self.gpu_epoch,
                source_binding: None,
            },
        )
    }
    fn backoff(
        &mut self,
        owner: Owner,
        mut ticket: RecoveryTicket,
    ) -> Result<(Outcome, Reason), LifecycleError> {
        let index = usize::from(self.recovery(owner).attempts);
        let Some(&delay) = owner.delays().get(index) else {
            self.recovery_mut(owner).settle(Phase::Exhausted);
            return Ok((Outcome::Exhausted, Reason::RetryLimit));
        };
        let deadline = self
            .now
            .checked_add(delay)
            .ok_or(LifecycleError::SerialExhausted)?;
        ticket.request_serial = self.serial()?;
        let state = self.recovery_mut(owner);
        state.settle(Phase::Backoff);
        state.scheduled = Some(ticket);
        state.next_retry_ms = Some(deadline);
        Ok((Outcome::Deferred, Reason::Backoff))
    }
    /// Aggregate barrier for hosts that drain all outstanding retirement cohorts together.
    pub(super) fn retirement_barrier(&mut self) -> Result<bool, LifecycleError> {
        let mut changed = false;
        for owner in [Gpu, Audio] {
            changed |= self.finish_retirement(owner)?;
        }
        for id in self.windows.keys().copied().collect::<Vec<_>>() {
            changed |= self.finish_retirement(Surface(id))?;
        }
        Ok(changed)
    }
    fn finish_retirement(&mut self, owner: Owner) -> Result<bool, LifecycleError> {
        let state = self.recovery(owner);
        if state.phase != Phase::WaitingForRetirement {
            return Ok(false);
        }
        if let Some(t) = state.scheduled {
            self.backoff(owner, t)?;
        }
        Ok(true)
    }
    pub(super) fn retry(
        &mut self,
        t: RecoveryTicket,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(Outcome, Reason), LifecycleError> {
        let Some(owner) = self.owner(t) else {
            return Ok((Outcome::Rejected, Reason::StaleTicket));
        };
        let state = self.recovery(owner);
        if state.scheduled != Some(t) || state.phase != Phase::Backoff {
            return Ok((Outcome::Rejected, Reason::StaleTicket));
        }
        if !self.eligible(owner) || state.next_retry_ms.is_none_or(|ms| ms > self.now) {
            return Ok((Outcome::Deferred, Reason::Backoff));
        }
        // A surface timer can outlive device retirement. Bind the request to
        // the GPU live at dispatch, never the one that was lost.
        let t = if matches!(owner, Surface(_)) {
            RecoveryTicket {
                source_epoch: self.gpu_epoch,
                ..t
            }
        } else {
            t
        };
        let state = self.recovery_mut(owner);
        state.settle(Phase::Requesting);
        state.in_flight = Some(t);
        state.attempts += 1;
        sink.emit(match owner {
            Surface(_) => Effect::RequestSurfaceBinding(t),
            Gpu => Effect::RequestDevice(t),
            Audio => Effect::RequestAudioRecovery(t),
        })?;
        Ok((Outcome::Applied, Reason::None))
    }
    pub(super) fn complete(
        &mut self,
        t: RecoveryTicket,
        result: RecoveryResult,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(Outcome, Reason), LifecycleError> {
        let stale = |sink: &mut dyn LifecycleEffectSink| {
            if let RecoveryResult::Recovered(epoch) = result {
                sink.emit(Effect::RetireResult(t, epoch))?;
            }
            Ok((Outcome::Rejected, Reason::StaleTicket))
        };
        let Some(owner) = self.owner(t) else {
            return stale(sink);
        };
        let state = self.recovery(owner);
        if result == RecoveryResult::Retired
            && state.scheduled == Some(t)
            && state.phase == Phase::WaitingForRetirement
        {
            return self.backoff(owner, t);
        }
        if state.in_flight != Some(t) {
            return stale(sink);
        }
        match result {
            RecoveryResult::Recovered(epoch) => {
                let fresh = match owner {
                    Surface(_) => {
                        t.source_binding.is_none_or(|b| epoch.get() > b)
                            && t.source_epoch == self.gpu_epoch
                    }
                    // The audio owner may resume an existing sink in place.
                    Audio => Some(epoch) >= t.source_epoch,
                    Gpu => Some(epoch) > t.source_epoch,
                };
                if !fresh || !self.eligible(owner) {
                    sink.emit(Effect::RetireResult(t, epoch))?;
                    // A discarded replacement still owns native resources until the
                    // retirement receipt arrives. Never overlap it with a second attempt.
                    self.recovery_mut(owner).settle(Phase::WaitingForRetirement);
                    self.recovery_mut(owner).scheduled = Some(t);
                    return Ok((Outcome::Deferred, Reason::Unavailable));
                }
                sink.emit(Effect::InstallRecovery(t, epoch))?;
                self.recovery_mut(owner).settle(Phase::Available);
                match owner {
                    Surface(id) => {
                        let w = self.windows.get_mut(&id).unwrap();
                        w.surface_generation = Some(epoch.get());
                        w.refresh();
                    }
                    Gpu => self.gpu_epoch = Some(epoch),
                    Audio => self.audio_epoch = Some(epoch),
                }
                Ok((Outcome::Recovered, Reason::None))
            }
            RecoveryResult::AwaitingGesture if owner == Audio => {
                self.audio.settle(Phase::AwaitingGesture);
                self.audio.scheduled = Some(t);
                Ok((Outcome::Deferred, Reason::AwaitingGesture))
            }
            _ => self.backoff(owner, t),
        }
    }
    pub(super) fn audio_gesture(&mut self) -> Result<(Outcome, Reason), LifecycleError> {
        if let Some(t) = self.audio.scheduled {
            self.backoff(Audio, t)
        } else {
            Ok((Outcome::Ignored, Reason::Duplicate))
        }
    }
}
