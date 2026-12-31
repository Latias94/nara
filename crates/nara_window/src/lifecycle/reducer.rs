use super::recovery::Owner;
use super::*;
use crate::InputRevocationReason as Revoke;
use ApplicationPhase as App;
use LifecycleEffect as Effect;
use LifecycleEvent::*;
use LifecycleReason as Reason;
use LifecycleTransitionKind as Kind;
use RecoveryPhase as Phase;
use TransitionOutcome as Outcome;
use WindowSurfaceState as Surface;

const DUPLICATE: (Outcome, Reason) = (Outcome::Ignored, Reason::Duplicate);
const APPLIED: (Outcome, Reason) = (Outcome::Applied, Reason::None);
const STALE: (Outcome, Reason) = (Outcome::Rejected, Reason::StaleEpoch);

impl WindowLifecycleState {
    pub(super) fn refresh(&mut self) {
        self.surface = if self.closing {
            Surface::Closing
        } else if self.zero_extent {
            Surface::ZeroExtent
        } else if self.occluded {
            Surface::Occluded
        } else if self.recovery.phase == Phase::Available && self.surface_generation.is_some() {
            Surface::Ready
        } else {
            Surface::SurfaceDetached
        };
    }
}
impl Reducer {
    pub fn set_frame_position(&mut self, frame: u64, tick: u64) {
        self.frame_index = frame;
        self.fixed_tick = tick;
    }
    pub fn can_acquire(&self, id: WindowId) -> bool {
        self.application == App::Active
            && self.gpu.phase == Phase::Available
            && self
                .windows
                .get(&id)
                .is_some_and(|w| w.surface == Surface::Ready)
    }
    pub(super) fn context(&self, event: LifecycleEvent) -> (Kind, Option<WindowId>, Option<Owner>) {
        let (kind, id) = match event {
            ApplicationResumed | ApplicationSuspended | EnteringBackground | EnteringForeground => {
                (Kind::Application, None)
            }
            WindowCreated { window, .. } => (Kind::Window, Some(window)),
            WindowCloseCommitted { window, .. } => (Kind::Close, Some(window)),
            ViewportChanged { window, .. } | GeometryInvalidated { window, .. } => {
                (Kind::Viewport, Some(window))
            }
            FocusChanged { window, .. } => (Kind::Focus, Some(window)),
            OcclusionChanged { window, .. } => (Kind::Occlusion, Some(window)),
            SurfaceCreationFailed { window } => (Kind::Surface, Some(window)),
            SurfaceLost { stamp } | SurfaceBound { stamp } => (Kind::Surface, Some(stamp.window)),
            PresentationConfirmed { stamp, .. } => (Kind::Recovery, Some(stamp.surface.window)),
            DeviceRequestFailed | DeviceLost { .. } | DeviceAvailable { .. } => {
                return (Kind::Device, None, Some(Owner::Gpu));
            }
            AudioInterrupted { .. }
            | AudioResumed { .. }
            | AudioAvailable { .. }
            | AudioHealthy { .. }
            | AudioClosed { .. } => return (Kind::Audio, None, Some(Owner::Audio)),
            MemoryPressure { .. } => (Kind::MemoryPressure, None),
            RetryDue { ticket } | RecoveryFinished { ticket, .. } => {
                let owner = self.owner(ticket);
                let id = if let Some(Owner::Surface(id)) = owner {
                    Some(id)
                } else {
                    None
                };
                return (
                    if matches!(event, RetryDue { .. }) {
                        Kind::Retry
                    } else {
                        Kind::Recovery
                    },
                    id,
                    owner,
                );
            }
            Close => (Kind::Close, None),
            RetirementFinished => (Kind::Retirement, None),
        };
        (kind, id, id.map(Owner::Surface))
    }
    /// Synchronously record commands. The sink dispatches them after this borrow ends.
    pub fn apply(
        &mut self,
        envelope: LifecycleEnvelope,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<TransitionOutcome, LifecycleError> {
        let LifecycleEnvelope {
            sequence,
            observed_ms,
            window_generation,
            event,
        } = envelope;
        let (kind, id, owner) = self.context(event);
        let closing = matches!(self.application, App::Closing | App::Closed);
        let old_retry = self.next_retry();
        let previous = self.last_sequence;
        self.last_sequence = Some(sequence.max(previous.unwrap_or_default()));
        if previous.is_none_or(|s| sequence > s) {
            self.now = self.now.max(observed_ms);
        }
        let invalid = match event {
            WindowCreated { window, generation } => {
                self.window(window)
                    .is_some_and(|w| !w.closing || w.generation.get() >= generation.get())
                    || window_generation.is_some_and(|g| g != generation)
            }
            _ => id.is_some_and(|id| {
                self.window(id).is_none_or(|w| {
                    w.closing
                        || window_generation.is_some_and(|g| g != w.generation)
                        || match event {
                            ViewportChanged { generation, .. }
                            | GeometryInvalidated { generation, .. }
                            | WindowCloseCommitted { generation, .. } => generation != w.generation,
                            RetryDue { .. } | RecoveryFinished { .. } => false,
                            _ => window_generation.is_none(),
                        }
                })
            }),
        };
        let noise = match event {
            PresentationConfirmed { .. } => {
                self.gpu.attempts == 0
                    && id
                        .and_then(|id| self.window(id))
                        .is_some_and(|w| w.recovery.attempts == 0)
            }
            AudioHealthy { .. } => self.audio.attempts == 0,
            _ => false,
        };
        let (outcome, reason) = if closing && !matches!(event, RetirementFinished)
            || invalid
            || previous.is_some_and(|s| s >= sequence)
        {
            if let RecoveryFinished {
                ticket,
                result: RecoveryResult::Recovered(epoch),
            } = event
            {
                sink.emit(Effect::RetireResult(ticket, epoch))?;
            }
            (
                Outcome::Rejected,
                if closing {
                    Reason::Closing
                } else {
                    Reason::StaleGeneration
                },
            )
        } else {
            self.reduce(event, sink)?
        };
        if outcome == Outcome::Applied {
            match event {
                WindowCreated { window, .. } => {
                    self.presentations.remove(&window);
                }
                ApplicationSuspended | EnteringBackground | DeviceLost { .. } | Close => {
                    for owner in self.presentations.values_mut() {
                        owner.invalidate();
                    }
                }
                ViewportChanged { .. }
                | GeometryInvalidated { .. }
                | OcclusionChanged { occluded: true, .. }
                | SurfaceBound { .. }
                | SurfaceLost { .. }
                | WindowCloseCommitted { .. } => {
                    if let Some(owner) = id.and_then(|id| self.presentations.get_mut(&id)) {
                        owner.invalidate();
                    }
                }
                _ => {}
            }
        }
        if let Some((deadline, ticket)) = self.next_retry()
            && Some((deadline, ticket)) != old_retry
        {
            sink.emit(Effect::ScheduleWake(deadline))?;
        }
        if !noise && outcome != Outcome::Ignored {
            let state = owner.and_then(|owner| match owner {
                Owner::Surface(id) => self.window(id).map(|w| &w.recovery),
                _ => Some(self.recovery(owner)),
            });
            let entry = LifecycleTransition {
                sequence,
                frame_index: self.frame_index,
                fixed_tick: self.fixed_tick,
                window: id,
                kind,
                outcome,
                reason,
                generations: self.snapshot(id),
                attempt: state.map_or(0, |s| s.attempts),
                retry_after_ms: state
                    .and_then(|s| s.next_retry_ms)
                    .map(|ms| ms.saturating_sub(self.now).min(u64::from(u32::MAX)) as u32),
            };
            std::sync::Arc::make_mut(&mut self.transitions).push(entry);
        }
        Ok(outcome)
    }
    // Keep the peak until every renderer has advanced its own cursor. A lifecycle
    // transition can arrive and clear again before the next frame is serviced.
    fn record_pressure(&mut self, level: MemoryPressureLevel) -> Result<(), LifecycleError> {
        self.trim_serial = self
            .trim_serial
            .checked_add(1)
            .ok_or(LifecycleError::SerialExhausted)?;
        match level {
            MemoryPressureLevel::Warning => self.last_warning = self.trim_serial,
            MemoryPressureLevel::Critical => self.last_critical = self.trim_serial,
            MemoryPressureLevel::Normal => {}
        }
        self.trim_level = Some(level);
        Ok(())
    }

    fn reduce(
        &mut self,
        event: LifecycleEvent,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(Outcome, Reason), LifecycleError> {
        match event {
            ApplicationResumed | EnteringForeground => {
                if self.application == App::Active {
                    return Ok(DUPLICATE);
                }
                if matches!(self.application, App::Suspended | App::Background) {
                    self.record_pressure(MemoryPressureLevel::Normal)?;
                }
                self.application = App::Active;
                sink.emit(Effect::ResumeSimulation)?;
            }
            ApplicationSuspended | EnteringBackground => {
                if self.application == App::Suspended {
                    return Ok(DUPLICATE);
                }
                let already = self.application == App::Background;
                if !already {
                    self.record_pressure(MemoryPressureLevel::Critical)?;
                }
                self.application = if event == ApplicationSuspended {
                    App::Suspended
                } else {
                    App::Background
                };
                if already {
                    return Ok(if event == ApplicationSuspended {
                        APPLIED
                    } else {
                        DUPLICATE
                    });
                }
                sink.emit(Effect::RevokeInput(
                    None,
                    InputRevocation::new(Revoke::ApplicationSuspend, false),
                ))?;
                for (&id, w) in &mut self.windows {
                    if !w.closing {
                        w.last_presented = None;
                        sink.emit(Effect::InvalidatePresentation(id))?;
                    }
                }
                sink.emit(Effect::SuspendSimulation)?;
            }
            WindowCreated { window, generation } => {
                self.metrics.remove(&window);
                self.windows.insert(
                    window,
                    WindowLifecycleState {
                        generation,
                        surface: Surface::SurfaceDetached,
                        geometry_revision: 0,
                        surface_generation: None,
                        focused: false,
                        occluded: false,
                        closing: false,
                        zero_extent: true,
                        recovery: RecoveryState::idle(Phase::Invalidated),
                        last_presented: None,
                    },
                );
            }
            GeometryInvalidated {
                window, revision, ..
            } => {
                let Some(metrics) = self.metrics.get_mut(&window) else {
                    return Ok((Outcome::Rejected, Reason::StaleGeometry));
                };
                if revision <= metrics.geometry_revision {
                    return Ok((Outcome::Rejected, Reason::StaleGeometry));
                }
                metrics.geometry_revision = revision;
                let w = self.windows.get_mut(&window).unwrap();
                w.geometry_revision = revision;
                w.last_presented = None;
                sink.emit(Effect::InvalidatePresentation(window))?;
            }
            ViewportChanged {
                window, metrics, ..
            } => {
                let w = self.windows.get_mut(&window).unwrap();
                if metrics.validate().is_err() {
                    return Ok((Outcome::Rejected, Reason::StaleGeometry));
                }
                if let Some(old) = self.metrics.get(&window) {
                    if *old
                        == (WindowViewportMetrics {
                            geometry_revision: old.geometry_revision,
                            ..metrics
                        })
                    {
                        return Ok(DUPLICATE);
                    }
                    if metrics.geometry_revision <= w.geometry_revision {
                        return Ok((Outcome::Rejected, Reason::StaleGeometry));
                    }
                }
                self.metrics.insert(window, metrics);
                w.geometry_revision = metrics.geometry_revision;
                w.zero_extent = metrics.resolution.is_zero_sized();
                w.refresh();
                w.last_presented = None;
                let reason = if w.zero_extent {
                    Revoke::ZeroExtent
                } else {
                    Revoke::GeometryChanged
                };
                sink.emit(Effect::RevokeInput(
                    Some(window),
                    InputRevocation::new(reason, true),
                ))?;
                sink.emit(Effect::InvalidatePresentation(window))?;
                sink.emit(Effect::RequestLayout(window))?;
            }
            FocusChanged { window, focused } => {
                let w = self.windows.get_mut(&window).unwrap();
                if w.focused == focused {
                    return Ok(DUPLICATE);
                }
                w.focused = focused;
                if !focused {
                    sink.emit(Effect::RevokeInput(
                        Some(window),
                        InputRevocation::new(Revoke::WindowBlur, false),
                    ))?;
                }
            }
            OcclusionChanged { window, occluded } => {
                let w = self.windows.get_mut(&window).unwrap();
                if w.occluded == occluded {
                    return Ok(DUPLICATE);
                }
                w.occluded = occluded;
                w.refresh();
                if occluded {
                    w.last_presented = None;
                    sink.emit(Effect::InvalidatePresentation(window))?;
                }
            }
            SurfaceBound { stamp } => {
                let w = self.windows.get_mut(&stamp.window).unwrap();
                if stamp.geometry.get() != w.geometry_revision
                    || stamp.binding.get() == 0
                    || !matches!(w.recovery.phase, Phase::Invalidated | Phase::Available)
                    || w.surface_generation
                        .is_some_and(|g| g >= stamp.binding.get())
                {
                    return Ok(STALE);
                }
                if w.surface_generation.is_some() {
                    sink.emit(Effect::RevokeInput(
                        Some(stamp.window),
                        InputRevocation::new(Revoke::SurfaceDetached, true),
                    ))?;
                    sink.emit(Effect::InvalidatePresentation(stamp.window))?;
                }
                w.last_presented = None;
                w.surface_generation = Some(stamp.binding.get());
                w.recovery.settle(Phase::Available);
                w.refresh();
            }
            SurfaceLost { stamp } => {
                let w = &self.windows[&stamp.window];
                if w.surface_generation != Some(stamp.binding.get()) {
                    return Ok(STALE);
                }
                if w.recovery.phase != Phase::Available {
                    return Ok(DUPLICATE);
                }
                self.lose_surface(stamp.window, sink)?;
            }
            SurfaceCreationFailed { window } => {
                return self.initial_failure(Owner::Surface(window));
            }
            DeviceRequestFailed => return self.initial_failure(Owner::Gpu),
            DeviceAvailable { epoch } => {
                if self.gpu_epoch.is_some() || self.gpu.phase != Phase::Invalidated {
                    return Ok(STALE);
                }
                self.gpu_epoch = Some(epoch);
                self.gpu.settle(Phase::Available);
            }
            DeviceLost { epoch } => {
                if self.gpu_epoch != Some(epoch) {
                    return Ok(STALE);
                }
                if self.gpu.phase != Phase::Available {
                    return Ok(DUPLICATE);
                }
                self.retire(Owner::Gpu, sink)?;
                for id in self.windows.keys().copied().collect::<Vec<_>>() {
                    let w = &self.windows[&id];
                    if w.closing {
                        continue;
                    }
                    if w.recovery.phase == Phase::Available {
                        self.lose_surface(id, sink)?;
                    } else {
                        sink.emit(Effect::InvalidatePresentation(id))?;
                    }
                }
            }
            AudioAvailable { epoch } => {
                if self.audio_epoch.is_some() {
                    return Ok(STALE);
                }
                self.audio_epoch = Some(epoch);
                self.audio.settle(Phase::Available);
            }
            AudioInterrupted { epoch }
            | AudioResumed { epoch }
            | AudioHealthy { epoch }
            | AudioClosed { epoch } => {
                if self.audio_epoch != Some(epoch) {
                    return Ok(STALE);
                }
                match (event, self.audio.phase) {
                    (AudioInterrupted { .. }, Phase::Available) => {
                        self.audio.settle(Phase::Invalidated);
                        sink.emit(Effect::AudioFocus(false))?;
                    }
                    (AudioResumed { .. }, Phase::Invalidated) => {
                        self.audio.settle(Phase::Available);
                        sink.emit(Effect::AudioFocus(true))?;
                    }
                    (AudioResumed { .. }, Phase::AwaitingGesture) => return self.audio_gesture(),
                    (AudioHealthy { .. }, Phase::Available) => self.audio.attempts = 0,
                    (AudioClosed { .. }, Phase::Available | Phase::Invalidated) => {
                        self.retire(Owner::Audio, sink)?
                    }
                    _ => return Ok(DUPLICATE),
                }
            }
            PresentationConfirmed { permit, stamp } => {
                if self.present(permit, stamp).is_err() {
                    return Ok(STALE);
                }
            }
            MemoryPressure { level } => {
                self.record_pressure(level)?;
                sink.emit(Effect::TrimCaches(level))?;
            }
            RetryDue { ticket } => return self.retry(ticket, sink),
            RecoveryFinished { ticket, result } => return self.complete(ticket, result, sink),
            WindowCloseCommitted { window, .. } => self.close_window(window, sink)?,
            Close => {
                self.application = App::Closing;
                for id in self.windows.keys().copied().collect::<Vec<_>>() {
                    self.close_window(id, sink)?;
                }
                for (domain, state) in [
                    (RecoveryDomain::Gpu, &mut self.gpu),
                    (RecoveryDomain::Audio, &mut self.audio),
                ] {
                    if state.in_flight.is_some() || state.scheduled.is_some() {
                        sink.emit(Effect::CancelPendingRecovery(domain))?;
                    }
                    state.settle(Phase::Closed);
                }
                sink.emit(Effect::BeginShutdown)?;
            }
            RetirementFinished => match self.application {
                App::Closing => self.application = App::Closed,
                App::Closed => return Ok(DUPLICATE),
                _ => {
                    if !self.retirement_barrier()? {
                        return Ok(DUPLICATE);
                    }
                }
            },
        }
        Ok(APPLIED)
    }
    fn lose_surface(
        &mut self,
        id: WindowId,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(), LifecycleError> {
        self.retire(Owner::Surface(id), sink)?;
        let w = self.windows.get_mut(&id).unwrap();
        w.last_presented = None;
        w.refresh();
        sink.emit(Effect::RevokeInput(
            Some(id),
            InputRevocation::new(Revoke::SurfaceDetached, false),
        ))?;
        sink.emit(Effect::InvalidatePresentation(id))
    }
    fn close_window(
        &mut self,
        id: WindowId,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(), LifecycleError> {
        let w = self.windows.get_mut(&id).unwrap();
        if w.closing {
            return Ok(());
        }
        w.closing = true;
        w.refresh();
        w.last_presented = None;
        sink.emit(Effect::RevokeInput(
            Some(id),
            InputRevocation::new(Revoke::WindowClosing, false),
        ))?;
        sink.emit(Effect::InvalidatePresentation(id))?;
        if w.recovery.phase == Phase::Available {
            sink.emit(Effect::RequestSurfaceRetirement(id))?;
        }
        if w.recovery.in_flight.is_some() || w.recovery.phase == Phase::Backoff {
            sink.emit(Effect::CancelPendingRecovery(RecoveryDomain::Surface))?;
        }
        w.recovery.settle(Phase::Closed);
        Ok(())
    }
}
