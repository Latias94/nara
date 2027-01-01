use super::*;
#[cfg(feature = "winit")]
use bevy_platform::time::Instant;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
#[cfg(all(
    feature = "runtime",
    not(feature = "winit"),
    not(target_family = "wasm")
))]
use std::time::Instant;

/// Only Uncommitted permits replaying the envelope. Retry delivery with flush_effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum LifecycleDelivery {
    Uncommitted(LifecycleError),
    Pending {
        outcome: TransitionOutcome,
        error: LifecycleError,
    },
    Delivered(TransitionOutcome),
}

/// One owner per world. A weak input port lets adapters which cannot borrow the
/// world during dispatch submit to this same reducer without extending its life.
#[derive(Default)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct LifecycleStateMachine {
    state: Arc<Mutex<Reducer>>,
    pending: Effects,
    #[cfg(any(
        feature = "winit",
        all(feature = "runtime", not(target_family = "wasm"))
    ))]
    origin: std::sync::OnceLock<Instant>,
}

#[cfg(test)]
impl Clone for LifecycleStateMachine {
    fn clone(&self) -> Self {
        Self {
            state: Arc::new(Mutex::new(self.read(Clone::clone))),
            pending: self.pending.clone(),
            #[cfg(any(
                feature = "winit",
                all(feature = "runtime", not(target_family = "wasm"))
            ))]
            origin: self.origin.clone(),
        }
    }
}

#[derive(Default)]
pub struct LifecycleInputPort(Weak<Mutex<Reducer>>);

fn lock_reducer(state: &Mutex<Reducer>) -> Result<MutexGuard<'_, Reducer>, LifecycleError> {
    state.lock().map_err(|_| LifecycleError::Poisoned)
}

impl LifecycleInputPort {
    /// Reads fail closed for both an expired owner and a poisoned transition.
    /// Writes distinguish the latter so the host can report the fault.
    pub fn application(&self) -> ApplicationPhase {
        let Some(state) = self.0.upgrade() else {
            return ApplicationPhase::Closed;
        };
        lock_reducer(&state).map_or(ApplicationPhase::Closed, |state| state.application)
    }
    pub fn send(&self, event: LifecycleEvent) -> Result<TransitionOutcome, LifecycleError> {
        let Some(r) = self.0.upgrade() else {
            return Ok(TransitionOutcome::Rejected);
        };
        let mut state = lock_reducer(&r)?;
        if !matches!(
            event,
            LifecycleEvent::FocusChanged { .. } | LifecycleEvent::ViewportChanged { .. }
        ) {
            return Ok(TransitionOutcome::Rejected);
        }
        state.record(event, 0)
    }
}

// Production owners pull work from the committed ticket, deadline and window
// state. No commands are executed while the reducer is borrowed.
#[derive(Clone, Default)]
struct Effects(std::collections::VecDeque<LifecycleEffect>);
impl LifecycleEffectSink for Effects {
    fn emit(&mut self, effect: LifecycleEffect) -> Result<(), LifecycleError> {
        self.0.push_back(effect);
        Ok(())
    }
}

struct Pull;
impl LifecycleEffectSink for Pull {
    fn emit(&mut self, _: LifecycleEffect) -> Result<(), LifecycleError> {
        Ok(())
    }
}
impl Reducer {
    fn record(
        &mut self,
        event: LifecycleEvent,
        observed_ms: u64,
    ) -> Result<TransitionOutcome, LifecycleError> {
        let sequence = self
            .last_sequence
            .unwrap_or_default()
            .checked_add(1)
            .ok_or(LifecycleError::SerialExhausted)?;
        let window_generation = match event {
            LifecycleEvent::WindowCreated { generation, .. } => Some(generation),
            LifecycleEvent::PresentationConfirmed { permit, .. } => {
                Some(permit.window_generation())
            }
            _ => self
                .context(event)
                .1
                .and_then(|id| self.window(id))
                .map(|w| w.generation),
        };
        self.apply(
            LifecycleEnvelope {
                sequence,
                observed_ms,
                window_generation,
                event,
            },
            &mut Pull,
        )
    }
}
impl LifecycleStateMachine {
    fn lock(&self) -> Result<MutexGuard<'_, Reducer>, LifecycleError> {
        lock_reducer(&self.state)
    }
    // A poisoned authority is permanently closed. Never inspect a partial
    // transition, expose old permits or run recovery against a torn epoch.
    fn read<T>(&self, query: impl FnOnce(&Reducer) -> T) -> T {
        static CLOSED: std::sync::LazyLock<Reducer> = std::sync::LazyLock::new(|| Reducer {
            application: ApplicationPhase::Closed,
            ..Reducer::default()
        });
        match self.lock() {
            Ok(state) => query(&state),
            Err(_) => query(&CLOSED),
        }
    }
    pub fn input_port(&self) -> LifecycleInputPort {
        LifecycleInputPort(Arc::downgrade(&self.state))
    }
    pub fn application(&self) -> ApplicationPhase {
        self.read(|state| state.application)
    }
    /// Returns the latest serial, steady pressure and highest trim since a reader's cursor.
    /// Readers advance independently, including when several renderers share a host.
    pub fn cache_trims_since(
        &self,
        cursor: u64,
    ) -> (u64, Option<MemoryPressureLevel>, MemoryPressureLevel) {
        self.read(|state| {
            let cursor = if cursor > state.trim_serial {
                0
            } else {
                cursor
            };
            let peak = if state.last_critical > cursor {
                MemoryPressureLevel::Critical
            } else if state.last_warning > cursor {
                MemoryPressureLevel::Warning
            } else {
                MemoryPressureLevel::Normal
            };
            (state.trim_serial, state.trim_level, peak)
        })
    }
    pub fn viewport(&self, id: WindowId) -> Option<WindowViewportMetrics> {
        self.read(|state| state.metrics.get(&id).copied())
    }
    pub fn window(&self, id: WindowId) -> Option<WindowLifecycleState> {
        self.read(|state| state.window(id).copied())
    }
    pub fn gpu(&self) -> RecoveryState {
        self.read(|state| state.gpu)
    }
    pub fn audio(&self) -> RecoveryState {
        self.read(|state| state.audio)
    }
    pub fn history(&self) -> Arc<LifecycleTransitionRing> {
        self.read(|state| state.transitions.clone())
    }
    pub fn snapshot(&self, id: Option<WindowId>) -> LifecycleGenerations {
        self.read(|state| state.snapshot(id))
    }
    pub fn next_retry(&self) -> Option<(u64, RecoveryTicket)> {
        self.read(|state| state.next_retry())
    }
    pub fn next_wake(&self) -> Option<u64> {
        self.read(|state| state.next_wake())
    }
    pub fn can_acquire(&self, id: WindowId) -> bool {
        self.read(|state| state.can_acquire(id))
    }
    pub fn acquire(&self, id: WindowId) -> Result<PresentationPermit, PresentationRejection> {
        self.lock()
            .map_err(|_| PresentationRejection::Closing)?
            .acquire(id)
    }
    pub fn discard(&self, p: PresentationPermit) -> bool {
        self.lock().is_ok_and(|mut state| state.discard(p))
    }
    pub fn withdraw_presentation(&self, stamp: WindowPresentationStamp) {
        let Ok(mut state) = self.lock() else { return };
        if let Some(window) = state.windows.get_mut(&stamp.surface.window)
            && window.last_presented == Some(stamp)
        {
            window.last_presented = None;
        }
    }
    pub fn present(
        &mut self,
        p: PresentationPermit,
        stamp: WindowPresentationStamp,
    ) -> Result<(), PresentationRejection> {
        self.lock()
            .map_err(|_| PresentationRejection::Closing)?
            .present(p, stamp)
    }
    pub fn set_frame_position(&mut self, frame: u64, tick: u64) {
        if let Ok(mut state) = self.lock() {
            state.set_frame_position(frame, tick)
        }
    }
    pub fn apply(
        &mut self,
        envelope: LifecycleEnvelope,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<TransitionOutcome, LifecycleError> {
        match self.apply_staged(envelope, sink) {
            LifecycleDelivery::Uncommitted(error) | LifecycleDelivery::Pending { error, .. } => {
                Err(error)
            }
            LifecycleDelivery::Delivered(outcome) => Ok(outcome),
        }
    }
    pub fn apply_staged(
        &mut self,
        envelope: LifecycleEnvelope,
        sink: &mut impl LifecycleEffectSink,
    ) -> LifecycleDelivery {
        if let Err(error) = self.flush_effects(sink) {
            return LifecycleDelivery::Uncommitted(error);
        }
        let mut effects = Effects::default();
        let outcome = match self
            .lock()
            .and_then(|mut state| state.apply(envelope, &mut effects))
        {
            Ok(outcome) => outcome,
            Err(error) => return LifecycleDelivery::Uncommitted(error),
        };
        self.pending = effects;
        match self.flush_effects(sink) {
            Ok(()) => LifecycleDelivery::Delivered(outcome),
            Err(error) => LifecycleDelivery::Pending { outcome, error },
        }
    }
    /// Retry delivery after a sink failure. The transition is already committed and visible
    /// to input ports. Only effects acknowledged by the sink leave the queue.
    pub fn flush_effects(
        &mut self,
        sink: &mut impl LifecycleEffectSink,
    ) -> Result<(), LifecycleError> {
        if self.state.is_poisoned() {
            return Err(LifecycleError::Poisoned);
        }
        if !self.pending.0.is_empty() {
            sink.reserve(self.pending.0.len())?;
        }
        while let Some(&effect) = self.pending.0.front() {
            sink.emit(effect)?;
            self.pending.0.pop_front();
        }
        Ok(())
    }
    pub fn sequence(&self) -> u64 {
        self.read(|state| state.last_sequence.unwrap_or_default())
    }
    pub fn record_at(
        &self,
        event: LifecycleEvent,
        ms: u64,
    ) -> Result<TransitionOutcome, LifecycleError> {
        self.lock()?.record(event, ms)
    }
    pub fn record(&self, event: LifecycleEvent) -> Result<TransitionOutcome, LifecycleError> {
        self.record_at(event, 0)
    }
    #[cfg(any(
        feature = "winit",
        all(feature = "runtime", not(target_family = "wasm"))
    ))]
    pub fn clock_origin(&self) -> Option<Instant> {
        self.origin.get().copied()
    }
    #[cfg(any(
        feature = "winit",
        all(feature = "runtime", not(target_family = "wasm"))
    ))]
    pub fn advance_clock(&self, now: Instant) {
        let origin = *self.origin.get_or_init(|| now);
        let ms =
            u64::try_from(now.saturating_duration_since(origin).as_millis()).unwrap_or(u64::MAX);
        let Ok(mut state) = self.lock() else { return };
        state.now = state.now.max(ms);
    }
    // OS withdrawal is not a failed recovery attempt. Preserve the high-water
    // binding and pending device tickets, but refuse even model acquisitions
    // until a newer SurfaceBound arrives. First may not run until after resume.
    #[cfg(feature = "runtime")]
    pub(crate) fn invalidate_native_surface(&self, id: WindowId, generation: WindowGeneration) {
        let Ok(mut state) = self.lock() else { return };
        if let Some(window) = state.windows.get_mut(&id)
            && window.generation == generation
        {
            if window.recovery.phase == RecoveryPhase::Available {
                window.recovery.settle(RecoveryPhase::Invalidated);
                window.refresh();
            }
            window.last_presented = None;
            if let Some(owner) = state.presentations.get_mut(&id) {
                owner.invalidate();
            }
        }
    }

    /// Admit only the permit consumed under the physical presentation lock.
    #[cfg(feature = "runtime")]
    pub(crate) fn confirm_native(
        &self,
        permit: PresentationPermit,
        stamp: WindowPresentationStamp,
    ) -> Result<bool, LifecycleError> {
        let mut state = self.lock()?;
        let id = stamp.surface.window;
        if !state.can_acquire(id)
            || state
                .window(id)
                .is_none_or(|w| w.generation != permit.window_generation())
        {
            return Ok(false);
        }
        let owner = state.presentations.entry(id).or_default();
        if !owner.admit_native(permit) {
            return Ok(false);
        }
        let result = state.record(LifecycleEvent::PresentationConfirmed { permit, stamp }, 0);
        state.discard(permit);
        result.map(|outcome| outcome == TransitionOutcome::Applied)
    }
    /// A graphics worker drains only its own leases. A concurrent audio
    /// retirement must still wait for the audio backend's receipt.
    pub fn graphics_retired(
        &self,
        windows: impl IntoIterator<Item = WindowId>,
    ) -> Result<(), LifecycleError> {
        // Pull the caller's iterator outside the lock. It may query the
        // lifecycle itself while enumerating windows to retire.
        for owner in std::iter::once(recovery::Owner::Gpu)
            .chain(windows.into_iter().map(recovery::Owner::Surface))
        {
            let mut state = self.lock()?;
            if let recovery::Owner::Surface(id) = owner
                && state.window(id).is_none()
            {
                continue;
            }
            let recovery = state.recovery(owner);
            if recovery.phase == RecoveryPhase::WaitingForRetirement
                && let Some(ticket) = recovery.scheduled
            {
                state.record(
                    LifecycleEvent::RecoveryFinished {
                        ticket,
                        result: RecoveryResult::Retired,
                    },
                    0,
                )?;
            }
        }
        Ok(())
    }
    /// Dispatch a due request once. A surface ticket may be rebound to a new
    /// device epoch by RetryDue, so return the committed in-flight identity.
    pub fn dispatch_due(
        &self,
        scheduled: Option<RecoveryTicket>,
    ) -> Result<Option<RecoveryTicket>, LifecycleError> {
        let Some(ticket) = scheduled else {
            return Ok(None);
        };
        let mut state = self.lock()?;
        let Some(owner) = state.owner(ticket) else {
            return Ok(None);
        };
        let recovery = state.recovery(owner);
        if recovery.scheduled != Some(ticket)
            || !state.eligible(owner)
            || recovery.next_retry_ms.is_none_or(|due| due > state.now)
        {
            return Ok(None);
        }
        state.record(LifecycleEvent::RetryDue { ticket }, 0)?;
        Ok(state.recovery(owner).in_flight)
    }
    #[cfg(feature = "runtime")]
    pub(crate) fn observe_elapsed(&self, elapsed: std::time::Duration) {
        // A native host already advances the common recovery clock from Instant.
        #[cfg(any(feature = "winit", not(target_family = "wasm")))]
        if self.clock_origin().is_some() {
            return;
        }
        let Ok(mut state) = self.lock() else { return };
        state.now = state
            .now
            .max(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    }
    pub fn observed_ms(&self) -> u64 {
        self.read(|state| state.now)
    }
}

#[test]
fn graphics_receipt_does_not_acknowledge_other_backends() {
    use LifecycleEvent::*;
    let machine = LifecycleStateMachine::default();
    let epoch = NonZeroU64::MIN;
    for event in [
        ApplicationResumed,
        AudioAvailable { epoch },
        DeviceAvailable { epoch },
        AudioClosed { epoch },
        DeviceLost { epoch },
    ] {
        machine.record(event).unwrap();
    }
    let audio = machine.audio();
    assert_eq!(audio.phase, RecoveryPhase::WaitingForRetirement);
    machine.graphics_retired([]).unwrap();
    assert_eq!(machine.audio(), audio);
    assert_eq!(machine.gpu().phase, RecoveryPhase::Backoff);
    assert_eq!(machine.next_wake(), Some(100));
}

#[test]
fn input_port_rejects_geometry_from_a_closed_generation() {
    use LifecycleEvent::*;
    let m = LifecycleStateMachine::default();
    let window = WindowId::PRIMARY;
    let generation = WindowGeneration::allocate().unwrap();
    let port = m.input_port();
    m.record(WindowCreated { window, generation }).unwrap();
    m.record(WindowCloseCommitted { window, generation })
        .unwrap();
    m.record(WindowCreated {
        window,
        generation: WindowGeneration::allocate().unwrap(),
    })
    .unwrap();
    let metrics = WindowViewportMetrics::from_resolution(Default::default(), 1).unwrap();
    assert_eq!(
        port.send(ViewportChanged {
            window,
            generation,
            metrics
        })
        .unwrap(),
        TransitionOutcome::Rejected
    );
    assert!(m.viewport(window).is_none());
}

#[test]
fn bounded_delivery_can_retry_and_query_the_committed_transition() {
    struct Sink(LifecycleInputPort, usize);
    impl LifecycleEffectSink for Sink {
        fn reserve(&mut self, count: usize) -> Result<(), LifecycleError> {
            assert_eq!(self.0.application(), ApplicationPhase::Active);
            if self.1 < count {
                Err(LifecycleError::Capacity)
            } else {
                Ok(())
            }
        }
        fn emit(&mut self, _: LifecycleEffect) -> Result<(), LifecycleError> {
            assert_eq!(self.0.application(), ApplicationPhase::Active);
            self.1 -= 1;
            Ok(())
        }
    }
    let mut machine = LifecycleStateMachine::default();
    let mut sink = Sink(machine.input_port(), 0);
    assert_eq!(
        machine.apply(
            LifecycleEnvelope {
                sequence: 1,
                observed_ms: 0,
                window_generation: None,
                event: LifecycleEvent::ApplicationResumed
            },
            &mut sink
        ),
        Err(LifecycleError::Capacity)
    );
    assert_eq!(machine.sequence(), 1);
    sink.1 = 1;
    machine.flush_effects(&mut sink).unwrap();
    assert_eq!(sink.1, 0);
    machine.flush_effects(&mut sink).unwrap();
}

#[test]
fn partial_delivery_blocks_only_uncommitted_envelopes() {
    struct Limited(Vec<LifecycleEffect>, usize);
    impl LifecycleEffectSink for Limited {
        fn emit(&mut self, e: LifecycleEffect) -> Result<(), LifecycleError> {
            if self.0.len() == self.1 {
                return Err(LifecycleError::Capacity);
            }
            self.0.push(e);
            Ok(())
        }
    }
    let mut machine = LifecycleStateMachine::default();
    machine.record(LifecycleEvent::ApplicationResumed).unwrap();
    let mut sink = Limited(Vec::new(), 1);
    let envelope = |sequence, event| LifecycleEnvelope {
        sequence,
        event,
        window_generation: None,
        observed_ms: 0,
    };
    assert_eq!(
        machine.apply_staged(envelope(2, LifecycleEvent::ApplicationSuspended), &mut sink),
        LifecycleDelivery::Pending {
            outcome: TransitionOutcome::Applied,
            error: LifecycleError::Capacity
        }
    );
    let next = envelope(3, LifecycleEvent::ApplicationResumed);
    assert_eq!(
        machine.apply_staged(next, &mut sink),
        LifecycleDelivery::Uncommitted(LifecycleError::Capacity)
    );
    assert_eq!(machine.sequence(), 2);
    sink.1 = 3;
    machine.flush_effects(&mut sink).unwrap();
    assert_eq!(
        machine.apply_staged(next, &mut sink),
        LifecycleDelivery::Delivered(TransitionOutcome::Applied)
    );
    machine.flush_effects(&mut sink).unwrap();
    assert!(matches!(
        sink.0.as_slice(),
        [
            LifecycleEffect::RevokeInput(..),
            LifecycleEffect::SuspendSimulation,
            LifecycleEffect::ResumeSimulation
        ]
    ));
}

#[test]
fn poisoned_authority_quarantines_permits_and_pending_effects() {
    let mut machine = LifecycleStateMachine::default();
    let port = machine.input_port();
    machine.record(LifecycleEvent::ApplicationResumed).unwrap();
    machine
        .pending
        .0
        .push_back(LifecycleEffect::ResumeSimulation);
    assert!(
        std::panic::catch_unwind(|| {
            let _state = machine.state.lock().unwrap();
            panic!("injected transition failure");
        })
        .is_err()
    );
    assert_eq!(machine.application(), ApplicationPhase::Closed);
    assert_eq!(port.application(), ApplicationPhase::Closed);
    assert_eq!(
        machine.acquire(WindowId::PRIMARY),
        Err(PresentationRejection::Closing)
    );
    assert_eq!(
        machine.record(LifecycleEvent::ApplicationResumed),
        Err(LifecycleError::Poisoned)
    );
    assert_eq!(
        port.send(LifecycleEvent::ApplicationResumed),
        Err(LifecycleError::Poisoned)
    );
    let mut sink = Effects::default();
    assert_eq!(
        machine.flush_effects(&mut sink),
        Err(LifecycleError::Poisoned)
    );
    assert!(sink.0.is_empty());
    drop(machine);
    assert_eq!(port.application(), ApplicationPhase::Closed);
    assert_eq!(
        port.send(LifecycleEvent::ApplicationResumed),
        Ok(TransitionOutcome::Rejected)
    );
}
