//! Portable lifecycle identities and bounded recovery history. Backend resources stay with owners.
mod authority;
pub use authority::*;
mod presentation;
mod recovery;
pub use presentation::{PresentationOwner, PresentationRejection};
mod reducer;
use crate::{InputRevocation, MemoryPressureLevel, WindowId, WindowViewportMetrics};
use std::{collections::BTreeMap, num::NonZeroU64};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SurfaceBindingGen(pub(crate) u64);

impl SurfaceBindingGen {
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowGeometryGen(pub(crate) u64);

impl WindowGeometryGen {
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSurfaceState {
    SurfaceDetached,
    ZeroExtent,
    Occluded,
    Ready,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSurfaceStamp {
    pub window: WindowId,
    pub binding: SurfaceBindingGen,
    pub geometry: WindowGeometryGen,
}

impl WindowSurfaceStamp {
    /// Identifies a logical window backed by an offscreen image owned by a runtime.
    pub const fn offscreen(window: WindowId, runtime: u64, geometry: u64) -> Self {
        Self {
            window,
            binding: SurfaceBindingGen(runtime),
            geometry: WindowGeometryGen(geometry),
        }
    }
}

/// Identity of the presented geometry used by picking and the platform IME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPresentationStamp {
    pub surface: WindowSurfaceStamp,
    pub gpu_epoch: NonZeroU64,
    pub frame_index: u64,
    pub presentation_sequence: u64,
    pub external_texture_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeneration(NonZeroU64);

impl WindowGeneration {
    pub const fn new(value: NonZeroU64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    pub const fn non_zero(self) -> NonZeroU64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LifecycleGenerations {
    pub window_generation: Option<NonZeroU64>,
    pub surface_generation: Option<u64>,
    pub geometry_revision: Option<u64>,
    pub gpu_epoch: Option<NonZeroU64>,
    pub audio_epoch: Option<NonZeroU64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationPhase {
    Starting,
    Active,
    Background,
    Suspended,
    Closing,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryPhase {
    Available,
    Invalidated,
    WaitingForRetirement,
    Backoff,
    Requesting,
    AwaitingGesture,
    Exhausted,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDomain {
    Surface,
    Gpu,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryTicket {
    pub domain: RecoveryDomain,
    pub request_serial: NonZeroU64,
    pub window_generation: Option<NonZeroU64>,
    pub source_epoch: Option<NonZeroU64>,
    pub source_binding: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryState {
    /// A timer or retirement token. Only Requesting owns an in-flight request.
    pub scheduled: Option<RecoveryTicket>,
    pub phase: RecoveryPhase,
    pub attempts: u8,
    pub next_retry_ms: Option<u64>,
    pub in_flight: Option<RecoveryTicket>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowLifecycleState {
    pub zero_extent: bool,
    pub generation: WindowGeneration,
    pub surface: WindowSurfaceState,
    pub geometry_revision: u64,
    pub surface_generation: Option<u64>,
    pub focused: bool,
    pub occluded: bool,
    pub closing: bool,
    pub recovery: RecoveryState,
    pub last_presented: Option<WindowPresentationStamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryResult {
    Recovered(NonZeroU64),
    Failed,
    AwaitingGesture,
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEffect {
    RevokeInput(Option<WindowId>, InputRevocation),
    InvalidatePresentation(WindowId),
    SuspendSimulation,
    ResumeSimulation,
    RequestSurfaceRetirement(WindowId),
    RequestSurfaceBinding(RecoveryTicket),
    RequestDeviceRetirement,
    RequestAudioRetirement,
    RetireResult(RecoveryTicket, NonZeroU64),
    InstallRecovery(RecoveryTicket, NonZeroU64),
    AudioFocus(bool),
    RequestLayout(WindowId),
    RequestDevice(RecoveryTicket),
    RequestAudioRecovery(RecoveryTicket),
    ScheduleWake(u64),
    CancelPendingRecovery(RecoveryDomain),
    TrimCaches(MemoryPressureLevel),
    BeginShutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleTransitionKind {
    Application,
    Window,
    Viewport,
    Focus,
    Occlusion,
    Surface,
    Device,
    Audio,
    MemoryPressure,
    Retry,
    Recovery,
    Close,
    Retirement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleTransitionOutcome {
    Applied,
    Ignored,
    Rejected,
    Deferred,
    Recovered,
    Exhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleReason {
    None,
    Duplicate,
    StaleGeneration,
    StaleEpoch,
    StaleTicket,
    StaleGeometry,
    Closing,
    ZeroExtent,
    Backoff,
    AwaitingGesture,
    RetryLimit,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LifecycleEvent {
    ApplicationResumed,
    ApplicationSuspended,
    EnteringBackground,
    EnteringForeground,

    WindowCreated {
        window: WindowId,
        generation: WindowGeneration,
    },

    ViewportChanged {
        window: WindowId,
        generation: WindowGeneration,
        metrics: WindowViewportMetrics,
    },

    /// The backend invalidated the previous geometry even though the bounds did
    /// not change (for example, an occlusion cycle or a provider replacement).
    GeometryInvalidated {
        window: WindowId,
        generation: WindowGeneration,
        revision: u64,
    },
    FocusChanged {
        window: WindowId,
        focused: bool,
    },

    OcclusionChanged {
        window: WindowId,
        occluded: bool,
    },

    SurfaceCreationFailed {
        window: WindowId,
    },
    DeviceRequestFailed,
    SurfaceBound {
        stamp: WindowSurfaceStamp,
    },
    DeviceAvailable {
        epoch: NonZeroU64,
    },
    AudioAvailable {
        epoch: NonZeroU64,
    },
    AudioClosed {
        epoch: NonZeroU64,
    },
    AudioHealthy {
        epoch: NonZeroU64,
    },
    PresentationConfirmed {
        permit: PresentationPermit,
        stamp: WindowPresentationStamp,
    },
    SurfaceLost {
        stamp: WindowSurfaceStamp,
    },

    DeviceLost {
        epoch: NonZeroU64,
    },

    AudioInterrupted {
        epoch: NonZeroU64,
    },

    AudioResumed {
        epoch: NonZeroU64,
    },

    MemoryPressure {
        level: MemoryPressureLevel,
    },

    RetryDue {
        ticket: RecoveryTicket,
    },

    RecoveryFinished {
        ticket: RecoveryTicket,
        result: RecoveryResult,
    },

    WindowCloseCommitted {
        window: WindowId,
        generation: WindowGeneration,
    },

    Close,
    RetirementFinished,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LifecycleEnvelope {
    pub sequence: u64,
    pub observed_ms: u64,
    pub window_generation: Option<WindowGeneration>,
    pub event: LifecycleEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleError {
    Poisoned,
    Capacity,
    SerialExhausted,
    InvalidPresentation,
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Poisoned => "lifecycle authority poisoned",
            Self::Capacity => "lifecycle effect capacity exhausted",
            Self::SerialExhausted => "lifecycle serial exhausted",
            Self::InvalidPresentation => "invalid presentation identity",
        })
    }
}

impl std::error::Error for LifecycleError {}
pub type TransitionOutcome = LifecycleTransitionOutcome;

pub trait LifecycleEffectSink {
    /// Bounded sinks can reject the entire delivery before its first effect.
    fn reserve(&mut self, _count: usize) -> Result<(), LifecycleError> {
        Ok(())
    }
    fn emit(&mut self, effect: LifecycleEffect) -> Result<(), LifecycleError>;
}

pub const LIFECYCLE_HISTORY_CAPACITY: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleTransition {
    pub sequence: u64,
    pub frame_index: u64,
    pub fixed_tick: u64,
    pub window: Option<WindowId>,
    pub kind: LifecycleTransitionKind,
    pub outcome: LifecycleTransitionOutcome,
    pub reason: LifecycleReason,
    pub generations: LifecycleGenerations,
    pub attempt: u8,
    pub retry_after_ms: Option<u32>,
}

#[derive(Clone)]
pub struct LifecycleTransitionRing {
    entries: [Option<LifecycleTransition>; LIFECYCLE_HISTORY_CAPACITY],
    next: usize,
    len: usize,
    overwritten: u64,
}

impl Default for LifecycleTransitionRing {
    fn default() -> Self {
        Self {
            entries: [None; LIFECYCLE_HISTORY_CAPACITY],
            next: 0,
            len: 0,
            overwritten: 0,
        }
    }
}

impl LifecycleTransitionRing {
    pub fn push(&mut self, transition: LifecycleTransition) {
        if self.len == self.entries.len() {
            self.overwritten = self.overwritten.saturating_add(1)
        } else {
            self.len += 1
        }
        self.entries[self.next] = Some(transition);
        self.next = (self.next + 1) % self.entries.len();
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &LifecycleTransition> {
        let (old, new) = self.entries.split_at(self.next);
        new.iter().chain(old).flatten()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn overwritten(&self) -> u64 {
        self.overwritten
    }
}

/// Immutable acquisition identity. The presenting owner consumes its serial under its operation lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationPermit {
    window_generation: WindowGeneration,
    surface: WindowSurfaceStamp,
    gpu_epoch: NonZeroU64,
    acquisition_serial: NonZeroU64,
}

impl PresentationPermit {
    fn new(
        window_generation: WindowGeneration,
        surface: WindowSurfaceStamp,
        gpu_epoch: NonZeroU64,
        acquisition_serial: NonZeroU64,
    ) -> Result<Self, LifecycleError> {
        if surface.binding.get() == 0 {
            return Err(LifecycleError::InvalidPresentation);
        }
        Ok(Self {
            window_generation,
            surface,
            gpu_epoch,
            acquisition_serial,
        })
    }

    pub fn window_generation(&self) -> WindowGeneration {
        self.window_generation
    }

    pub fn surface(&self) -> WindowSurfaceStamp {
        self.surface
    }

    pub fn gpu_epoch(&self) -> NonZeroU64 {
        self.gpu_epoch
    }

    pub fn acquisition_serial(&self) -> NonZeroU64 {
        self.acquisition_serial
    }
}

#[cfg_attr(test, derive(Clone))]
struct Reducer {
    presentations: BTreeMap<WindowId, PresentationOwner>,
    application: ApplicationPhase,
    trim_level: Option<MemoryPressureLevel>,
    trim_serial: u64,
    last_warning: u64,
    last_critical: u64,
    windows: BTreeMap<WindowId, WindowLifecycleState>,
    gpu: RecoveryState,
    audio: RecoveryState,
    gpu_epoch: Option<NonZeroU64>,
    audio_epoch: Option<NonZeroU64>,

    metrics: BTreeMap<WindowId, WindowViewportMetrics>,
    next_serial: u64,
    frame_index: u64,
    fixed_tick: u64,
    last_sequence: Option<u64>,
    now: u64,
    transitions: std::sync::Arc<LifecycleTransitionRing>,
}

impl Default for Reducer {
    fn default() -> Self {
        let idle = RecoveryState {
            scheduled: None,
            phase: RecoveryPhase::Invalidated,
            attempts: 0,
            next_retry_ms: None,
            in_flight: None,
        };
        Self {
            presentations: BTreeMap::new(),
            application: ApplicationPhase::Starting,
            trim_level: None,
            trim_serial: 0,
            last_warning: 0,
            last_critical: 0,
            windows: BTreeMap::new(),
            gpu: idle,
            audio: idle,
            gpu_epoch: None,
            audio_epoch: None,
            metrics: BTreeMap::new(),
            next_serial: 0,
            frame_index: 0,
            fixed_tick: 0,
            last_sequence: None,
            now: 0,
            transitions: Default::default(),
        }
    }
}

impl Reducer {
    pub fn window(&self, id: WindowId) -> Option<&WindowLifecycleState> {
        self.windows.get(&id)
    }

    pub fn snapshot(&self, id: Option<WindowId>) -> LifecycleGenerations {
        let window = id.and_then(|id| self.window(id));
        LifecycleGenerations {
            window_generation: window.map(|w| w.generation.non_zero()),
            surface_generation: window.and_then(|w| w.surface_generation),
            geometry_revision: window.map(|w| w.geometry_revision),
            gpu_epoch: self.gpu_epoch,
            audio_epoch: self.audio_epoch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permits_capture_original_identity() {
        let generation = WindowGeneration::new(NonZeroU64::MIN);
        let stamp = WindowSurfaceStamp::offscreen(WindowId::new(1), 1, 0);
        let issue =
            |stamp| PresentationPermit::new(generation, stamp, NonZeroU64::MIN, NonZeroU64::MIN);
        assert_eq!(issue(stamp).unwrap().surface(), stamp);
        assert_eq!(
            issue(WindowSurfaceStamp::offscreen(stamp.window, 0, 1)),
            Err(LifecycleError::InvalidPresentation)
        );
    }

    #[test]
    fn transition_history_is_bounded_in_order() {
        let mut ring = LifecycleTransitionRing::default();
        for sequence in 1..=135 {
            ring.push(LifecycleTransition {
                sequence,
                frame_index: 0,
                fixed_tick: 0,
                window: None,
                kind: LifecycleTransitionKind::Application,
                outcome: LifecycleTransitionOutcome::Applied,
                reason: LifecycleReason::None,
                generations: Default::default(),
                attempt: 0,
                retry_after_ms: None,
            });
        }
        assert_eq!(ring.overwritten(), 7);
        assert_eq!(ring.len(), 128);
        assert!(ring.iter().map(|t| t.sequence).eq(8..=135));
    }
}
