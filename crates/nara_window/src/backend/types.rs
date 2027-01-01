use super::*;

#[derive(Debug, Clone, Copy, nara_ecs::Component)]
pub struct PresentedWindowIme {
    pub stamp: WindowPresentationStamp,
    pub intent: WindowImeState,
    pub client: WindowImeClient,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSurfaceLifecycle {
    pub state: WindowSurfaceState,
    pub stamp: WindowSurfaceStamp,
    pub resolution: WindowResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowTargetPhase {
    Active,
    RetireRequested,
    SurfaceRetired,
    ProviderReleased,
    NativeDestroyed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowTargetFault {
    RegistryPoisoned,
    ExternallyDestroyed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowTargetTransition {
    Applied,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowTargetSnapshot {
    pub phase: WindowTargetPhase,
    pub fault: Option<WindowTargetFault>,
    pub surface_active: bool,
    pub surface_generation: Option<u64>,
    pub provider_present: bool,
    pub native_destroyed: bool,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum WindowTargetError {
    #[error(transparent)]
    Lifecycle(#[from] crate::LifecycleError),
    #[error("invalid viewport for {window_id:?}: {error}")]
    InvalidViewport {
        window_id: WindowId,
        error: crate::ViewportMetricsError,
    },
    #[error("window target {window_id:?} has invalid keyboard occlusion")]
    InvalidKeyboardInset { window_id: WindowId },
    #[error("window target {window_id:?} keyboard inset event queue is full")]
    KeyboardInsetQueueFull { window_id: WindowId },
    #[error("window target {window_id:?} has an invalid scale factor")]
    InvalidScaleFactor { window_id: WindowId },
    #[error("window target {window_id:?} lifecycle event queue is full")]
    LifecycleQueueFull { window_id: WindowId },
    #[error("window target {window_id:?} has invalid safe area insets")]
    InvalidSafeAreaInsets { window_id: WindowId },
    #[error("window target {window_id:?} is not registered")]
    UnknownWindow { window_id: WindowId },
    #[error("window target {window_id:?} is already registered")]
    DuplicateWindow { window_id: WindowId },
    #[error("window target {window_id:?} cannot activate a surface after retirement started")]
    SurfaceActivationAfterRetirement { window_id: WindowId },
    #[error("window target {window_id:?} already has an active surface lease")]
    SurfaceAlreadyActive { window_id: WindowId },
    #[error("surface retirement requires suspended admission")]
    AdmissionOpen,
    #[error("another native runner owns surface suspension")]
    SuspendedByAnotherRunner,
    #[error("window target {window_id:?} still has an active native surface owner")]
    SurfaceOwnerStillActive { window_id: WindowId },
    #[error("window target {window_id:?} surface binding is stale")]
    StaleSurfaceBinding { window_id: WindowId },
    #[error("window target {window_id:?} exhausted its surface binding generations")]
    SurfaceGenerationExhausted { window_id: WindowId },
    #[error("window target {window_id:?} has no attachable native surface")]
    SurfaceUnavailable { window_id: WindowId },
    #[error("window target {window_id:?} exhausted its geometry generations")]
    GeometryGenerationExhausted { window_id: WindowId },
    #[error("window target {window_id:?} cannot release its provider before surface retirement")]
    ProviderReleaseBeforeSurfaceRetirement { window_id: WindowId },
}

/// Declares that this product requires a concrete native presentation owner.
///
/// Platform-only runners reject this requirement. It grants no backend access or retirement
/// operation; only the original native session can establish physical completion.
#[derive(Debug, Clone, Copy, Resource)]
pub struct WindowPresentationRequirement {
    backend: &'static str,
}

impl WindowPresentationRequirement {
    #[must_use]
    pub const fn new(backend: &'static str) -> Self {
        Self { backend }
    }

    #[must_use]
    pub const fn backend(self) -> &'static str {
        self.backend
    }
}
