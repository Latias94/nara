//! Backend window handle ownership and target retirement.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use nara_ecs::Resource;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use thiserror::Error;

use crate::{WindowEvent, WindowId, WindowImeClient, WindowImeState, WindowResolution};

fn lock_operations(operations: &Mutex<()>) -> MutexGuard<'_, ()> {
    // This is an exclusion fence with no payload. Keep teardown serialized
    // after a panic. Admission checks the poison flag on the entry itself.
    operations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub use crate::lifecycle::{
    SurfaceBindingGen, WindowGeometryGen, WindowPresentationStamp, WindowSurfaceStamp,
    WindowSurfaceState,
};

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

struct PresentedGeometry {
    stamp: WindowPresentationStamp,
    unavailable: Weak<AtomicBool>,
}

trait WindowHandleSource: HasWindowHandle + HasDisplayHandle + Send + Sync {}

impl<T> WindowHandleSource for T where T: HasWindowHandle + HasDisplayHandle + Send + Sync {}

/// An owned source for native window and display handles.
///
/// The provider is consumed by [`BackendWindowHandles::insert`]. Backends obtain
/// a tracked, non-cloneable owner through [`BackendWindowHandles::acquire_surface`].
pub struct WindowHandleProvider {
    source: Arc<dyn WindowHandleSource>,
}

impl WindowHandleProvider {
    #[must_use]
    pub fn new<T>(source: Arc<T>) -> Self
    where
        T: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static,
    {
        Self { source }
    }
}

impl fmt::Debug for WindowHandleProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WindowHandleProvider")
            .finish_non_exhaustive()
    }
}

/// A non-cloneable native handle owner consumed by a backend surface.
///
/// Dropping this value acknowledges that the concrete backend no longer owns a
/// surface for the target. The registry keeps the platform provider separately
/// until the platform adapter completes controlled retirement.
pub struct WindowSurfaceHandleSource {
    source: Arc<dyn WindowHandleSource>,
    authority: BackendWindowHandles,
    window_id: WindowId,
    generation: SurfaceBindingGen,
}

impl fmt::Debug for WindowSurfaceHandleSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WindowSurfaceHandleSource")
            .field("window_id", &self.window_id)
            .finish_non_exhaustive()
    }
}

impl HasWindowHandle for WindowSurfaceHandleSource {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.source.window_handle()
    }
}

impl HasDisplayHandle for WindowSurfaceHandleSource {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.source.display_handle()
    }
}

impl Drop for WindowSurfaceHandleSource {
    fn drop(&mut self) {
        let _ = self
            .authority
            .acknowledge_surface_dropped(self.window_id, self.generation);
    }
}

/// A renderer-owned lease bound to the target authority that activated a surface.
///
/// The lease remains tied to that authority even if an ECS resource containing
/// another [`BackendWindowHandles`] value later replaces it.
#[derive(Debug)]
#[must_use = "the lease must be held until its backend surface is dropped"]
pub struct WindowSurfaceLease {
    authority: BackendWindowHandles,
    window_id: WindowId,
    generation: SurfaceBindingGen,
    operations: Arc<Mutex<()>>,
}

/// Non-cloneable evidence of a validated handoff. A raw stamp cannot publish a frame.
pub struct PresentationReceipt {
    stamp: WindowPresentationStamp,
    permit: crate::PresentationPermit,
}
impl PresentationReceipt {
    pub fn stamp(&self) -> WindowPresentationStamp {
        self.stamp
    }
}

impl WindowSurfaceLease {
    /// Returns the exact surface-owner generation captured by this lease.
    ///
    /// Backend integrations use this process-local fact to bind one presented frame to the
    /// surface authority that actually produced it. It must not be persisted or reconstructed
    /// from a later [`BackendWindowHandles`] snapshot.
    #[doc(hidden)]
    #[must_use]
    pub const fn surface_generation(&self) -> u64 {
        self.generation.get()
    }

    #[must_use]
    pub fn next_presentation_sequence(&self) -> u64 {
        self.authority
            .lock()
            .entries
            .get(&self.window_id)
            .and_then(|entry| entry.last_presented)
            .map_or(1, |stamp| stamp.presentation_sequence.saturating_add(1))
    }

    #[must_use]
    pub fn can_acquire_frame(&self) -> bool {
        self.ready().is_some()
    }

    pub fn ready(&self) -> Option<WindowSurfaceLifecycle> {
        let current = self.authority.surface_lifecycle(self.window_id)?;
        (current.state == WindowSurfaceState::Ready && current.stamp.binding == self.generation)
            .then_some(current)
    }

    /// Serializes platform lifecycle transitions with surface operations. The registry lock
    /// remains free. Surface callbacks must signal the owner asynchronously.
    pub fn lock_operations(&self) -> MutexGuard<'_, ()> {
        lock_operations(&self.operations)
    }

    pub fn invalidate_presentation(&self) {
        if let Some(entry) = self.authority.lock().entries.get_mut(&self.window_id)
            && entry.binding == self.generation
        {
            entry.owner.invalidate();
            entry.presented = None;
        }
    }

    /// Issue only after acquiring a drawable under the operation lock.
    pub fn acquire_permit(
        &self,
        surface: WindowSurfaceStamp,
        epoch: std::num::NonZeroU64,
    ) -> Option<crate::PresentationPermit> {
        self.acquire_for_revision(surface, epoch, None)
    }

    /// Captures the producer's immutable external texture revision at acquisition.
    pub fn acquire_for_revision(
        &self,
        surface: WindowSurfaceStamp,
        epoch: std::num::NonZeroU64,
        revision: Option<u64>,
    ) -> Option<crate::PresentationPermit> {
        let mut registry = self.authority.lock();
        if registry.suspensions != 0 {
            return None;
        }
        let entry = registry.entries.get_mut(&self.window_id)?;
        let current = entry.lifecycle(self.window_id);
        if current.state != WindowSurfaceState::Ready
            || surface != current.stamp
            || surface.binding != self.generation
        {
            return None;
        }
        let permit = entry
            .owner
            .acquire(entry.incarnation, surface, epoch)
            .ok()?;
        entry.acquired_revision = revision;
        Some(permit)
    }

    pub fn discard_permit(&self, permit: crate::PresentationPermit) -> bool {
        self.authority
            .lock()
            .entries
            .get_mut(&self.window_id)
            .is_some_and(|entry| {
                self.generation == permit.surface().binding && entry.owner.discard(permit)
            })
    }

    /// Must be called under lock_operations, immediately before the physical handoff.
    pub fn consume_permit(
        &self,
        permit: crate::PresentationPermit,
        epoch: std::num::NonZeroU64,
        stamp: WindowPresentationStamp,
    ) -> Option<PresentationReceipt> {
        let mut registry = self.authority.lock();
        if registry.suspensions != 0 {
            return None;
        }
        let entry = registry.entries.get_mut(&self.window_id)?;
        if stamp.external_texture_revision != entry.acquired_revision
            || stamp.surface.window != self.window_id
            || self.generation != stamp.surface.binding
            || !entry.admits_presentation(stamp)
        {
            return None;
        }
        let current = entry.lifecycle(self.window_id);
        entry
            .owner
            .consume(permit, entry.incarnation, current.stamp, epoch, stamp)
            .ok()?;
        Some(PresentationReceipt { stamp, permit })
    }

    pub fn confirm_presented(
        &self,
        receipt: PresentationReceipt,
        unavailable: &Arc<AtomicBool>,
    ) -> bool {
        let stamp = receipt.stamp;
        if stamp.surface.window != self.window_id || stamp.surface.binding != self.generation {
            return false;
        }
        self.authority.publish_presented(receipt, unavailable)
    }

    #[cfg(test)]
    pub(crate) fn publish_presented(
        &self,
        stamp: WindowPresentationStamp,
        unavailable: &Arc<AtomicBool>,
    ) -> bool {
        let _operation = self.lock_operations();
        let Some(p) = self.acquire_for_revision(
            stamp.surface,
            stamp.gpu_epoch,
            stamp.external_texture_revision,
        ) else {
            return false;
        };
        let Some(receipt) = self.consume_permit(p, stamp.gpu_epoch, stamp) else {
            self.discard_permit(p);
            return false;
        };
        self.confirm_presented(receipt, unavailable)
    }

    pub fn admits_presentation(&self, stamp: WindowPresentationStamp) -> bool {
        stamp.surface.window == self.window_id
            && stamp.surface.binding == self.generation
            && self
                .authority
                .lock()
                .entries
                .get(&self.window_id)
                .is_some_and(|entry| entry.admits_presentation(stamp))
    }

    pub fn retirement_requested(&self) -> Result<bool, WindowTargetError> {
        self.authority
            .surface_retirement_requested(self.window_id, self.generation)
    }

    pub fn request_retirement(&self) -> Result<WindowTargetTransition, WindowTargetError> {
        self.authority
            .request_surface_retirement(self.window_id, self.generation)
    }

    pub fn confirm_owner_dropped(self) -> Result<(), WindowTargetError> {
        self.authority
            .confirm_surface_owner_dropped(self.window_id, self.generation)
    }
}

/// The two capabilities produced by one atomic surface acquisition.
#[derive(Debug)]
#[must_use = "the handle source and lease must be handed to the backend surface owner"]
pub struct WindowSurfaceBinding {
    handle_source: WindowSurfaceHandleSource,
    lease: WindowSurfaceLease,
}

impl WindowSurfaceBinding {
    pub fn into_parts(self) -> (WindowSurfaceHandleSource, WindowSurfaceLease) {
        (self.handle_source, self.lease)
    }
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

struct BackendWindowEntry {
    incarnation: crate::WindowGeneration,
    owner: crate::PresentationOwner,
    acquired_revision: Option<u64>,
    operations: Arc<Mutex<()>>,
    provider: Option<WindowHandleProvider>,
    phase: WindowTargetPhase,
    fault: Option<WindowTargetFault>,
    binding: SurfaceBindingGen,
    last_owner: Option<SurfaceBindingGen>,
    surface_owned: bool,
    native_available: bool,
    // A replacement provider can be ready while the revoked owner is still dropping.
    binding_reserved: bool,
    last_presented: Option<WindowPresentationStamp>,
    resume_floor: Option<WindowPresentationStamp>,
    occluded: bool,
    geometry: WindowGeometryGen,
    viewport: Option<crate::WindowViewportMetrics>,
    resolution: WindowResolution,
    presented: Option<PresentedGeometry>,
}

impl BackendWindowEntry {
    fn new(
        provider: WindowHandleProvider,
        resolution: WindowResolution,
        incarnation: crate::WindowGeneration,
    ) -> Self {
        Self {
            incarnation,
            owner: Default::default(),
            acquired_revision: None,
            operations: Arc::default(),
            provider: Some(provider),
            phase: WindowTargetPhase::Active,
            fault: None,
            binding: SurfaceBindingGen::default(),
            last_owner: None,
            surface_owned: false,
            native_available: true,
            binding_reserved: false,
            last_presented: None,
            resume_floor: None,
            occluded: false,
            geometry: WindowGeometryGen::default(),
            viewport: crate::WindowViewportMetrics::from_resolution(resolution, 0).ok(),
            resolution,
            presented: None,
        }
    }

    fn native_destroyed(&self) -> bool {
        self.phase == WindowTargetPhase::NativeDestroyed
            || self.fault == Some(WindowTargetFault::ExternallyDestroyed)
    }

    fn snapshot(&self) -> WindowTargetSnapshot {
        WindowTargetSnapshot {
            phase: self.phase,
            fault: self.fault,
            surface_active: self.surface_owned,
            surface_generation: self
                .last_owner
                .filter(|_| self.surface_owned)
                .map(SurfaceBindingGen::get),
            provider_present: self.provider.is_some(),
            native_destroyed: self.native_destroyed(),
        }
    }

    fn lifecycle(&self, window: WindowId) -> WindowSurfaceLifecycle {
        let state = if self.phase != WindowTargetPhase::Active || self.operations.is_poisoned() {
            WindowSurfaceState::Closing
        } else if !self.native_available
            || (!self.binding_reserved
                && (!self.surface_owned || self.last_owner != Some(self.binding)))
        {
            WindowSurfaceState::SurfaceDetached
        } else if self.resolution.is_zero_sized() {
            WindowSurfaceState::ZeroExtent
        } else if self.occluded {
            WindowSurfaceState::Occluded
        } else {
            WindowSurfaceState::Ready
        };
        WindowSurfaceLifecycle {
            state,
            stamp: WindowSurfaceStamp {
                window,
                binding: self.binding,
                geometry: self.geometry,
            },
            resolution: self.resolution,
        }
    }

    fn detach_binding(&mut self) {
        if self.surface_owned && self.last_owner == Some(self.binding) {
            self.owner.invalidate();
            self.binding.0 += 1;
            self.presented = None;
        }
    }

    fn set_occluded(&mut self, occluded: bool) {
        if self.occluded != occluded {
            self.owner.invalidate();
            self.occluded = occluded;
            self.presented = None;
            self.geometry.0 = self.geometry.0.saturating_add(1);
        }
    }

    fn admits_presentation(&self, stamp: WindowPresentationStamp) -> bool {
        let current = self.lifecycle(stamp.surface.window);
        let ordered = self
            .presented
            .as_ref()
            .map(|p| p.stamp)
            .or(self.resume_floor)
            .is_none_or(|previous| {
                (
                    stamp.gpu_epoch,
                    stamp.frame_index,
                    stamp.presentation_sequence,
                ) > (
                    previous.gpu_epoch,
                    previous.frame_index,
                    previous.presentation_sequence,
                )
            });
        current.state == WindowSurfaceState::Ready && current.stamp == stamp.surface && ordered
    }

    fn request_retirement(&mut self) -> WindowTargetTransition {
        if self.phase != WindowTargetPhase::Active {
            return WindowTargetTransition::Unchanged;
        }
        self.owner.invalidate();
        self.presented = None;
        self.phase = if self.surface_owned {
            WindowTargetPhase::RetireRequested
        } else {
            WindowTargetPhase::SurfaceRetired
        };
        WindowTargetTransition::Applied
    }
}

#[derive(Default)]
struct BackendWindowRegistry {
    suspensions: usize,
    entries: BTreeMap<WindowId, BackendWindowEntry>,
    events: Vec<WindowEvent>,
}

impl BackendWindowRegistry {
    fn current_presentation(
        &self,
        window_id: WindowId,
    ) -> Option<(&BackendWindowEntry, WindowPresentationStamp)> {
        if self.suspensions != 0 {
            return None;
        }
        let entry = self.entries.get(&window_id)?;
        let presented = entry.presented.as_ref()?;
        let current = entry.lifecycle(window_id);
        (current.state == WindowSurfaceState::Ready
            && current.stamp == presented.stamp.surface
            && presented
                .unavailable
                .upgrade()
                .is_some_and(|signal| !signal.load(Ordering::Acquire)))
        .then_some((entry, presented.stamp))
    }
}

/// Shared authority for provider ownership and renderer-acknowledged retirement.
///
/// The cloned authority may outlive ordinary `App` mutation so the platform
/// runner can record native destruction after plugin cleanup has completed.
/// Surface exclusivity is scoped to one authority and `WindowId`; platform
/// hosts must register each native target once in the authority shared with its
/// renderer rather than constructing independent registries for the same target.
#[derive(Clone, Default, Resource)]
pub struct BackendWindowHandles {
    registry: Arc<Mutex<BackendWindowRegistry>>,
}

/// Move-only admission control for a native runner. Default constructs a fresh registry.
/// Share only [Self::handles] with the World and presentation driver. Dropping the
/// runner while suspended leaves admission closed.
#[derive(Default)]
pub struct NativeSurfaceAuthority {
    handles: BackendWindowHandles,
    owns_suspension: bool,
}

impl NativeSurfaceAuthority {
    #[cfg(all(feature = "winit", not(target_arch = "wasm32")))]
    pub(crate) fn for_runner(handles: BackendWindowHandles) -> Self {
        Self {
            handles,
            owns_suspension: false,
        }
    }

    pub fn handles(&self) -> &BackendWindowHandles {
        &self.handles
    }

    /// Fence every target in this authority, including detached owners and windows
    /// registered during suspension. Never hold the registry while waiting for a present.
    pub fn suspend_surfaces(&mut self, lifecycle: Option<&crate::LifecycleStateMachine>) {
        let operations = {
            let mut registry = self.handles.lock();
            if self.owns_suspension {
                return;
            }
            // Independent runners cannot clear each other's fences, even if a
            // caller installs another runner's registry in a new World.
            registry.suspensions += 1;
            self.owns_suspension = true;
            registry
                .entries
                .values()
                .map(|entry| entry.operations.clone())
                .collect::<Vec<_>>()
        };
        let _guards: Vec<_> = operations.iter().map(|op| lock_operations(op)).collect();
        for (&id, entry) in &mut self.handles.lock().entries {
            if let Some(machine) = lifecycle {
                machine.invalidate_native_surface(id, entry.incarnation);
            }
            entry.detach_binding();
            entry.owner.invalidate();
            entry.presented = None;
        }
    }

    /// Preserve independent detach, occlusion and retirement decisions across a pause.
    pub fn resume_surfaces(&mut self) -> Result<(), WindowTargetError> {
        let mut registry = self.handles.lock();
        if self.owns_suspension {
            BackendWindowHandles::audit_suspension(&registry)?;
            self.owns_suspension = false;
            registry.suspensions -= 1;
        }
        if registry.suspensions != 0 {
            return Err(WindowTargetError::SuspendedByAnotherRunner);
        }
        Ok(())
    }
}

impl fmt::Debug for BackendWindowHandles {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackendWindowHandles")
            .field("targets", &self.lock().entries.len())
            .finish()
    }
}

impl BackendWindowHandles {
    fn operations(&self, window_id: WindowId) -> Option<Arc<Mutex<()>>> {
        Some(self.lock().entries.get(&window_id)?.operations.clone())
    }
    fn lock(&self) -> MutexGuard<'_, BackendWindowRegistry> {
        self.registry.lock().unwrap_or_else(|error| {
            // Preserve lease and provider ownership for ordered teardown.
            // No previously registered target may accept another frame.
            let mut registry = error.into_inner();
            for entry in registry.entries.values_mut() {
                entry
                    .fault
                    .get_or_insert(WindowTargetFault::RegistryPoisoned);
                entry.request_retirement();
            }
            registry.events.clear();
            self.registry.clear_poison();
            registry
        })
    }

    /// Returns whether two handles share the same provider/surface ownership registry.
    #[must_use]
    pub fn shares_authority_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.registry, &other.registry)
    }

    pub fn insert(
        &self,
        window_id: WindowId,
        provider: WindowHandleProvider,
    ) -> Result<(), WindowTargetError> {
        self.insert_with_resolution(window_id, provider, WindowResolution::default())
    }

    pub fn insert_with_resolution(
        &self,
        window_id: WindowId,
        provider: WindowHandleProvider,
        resolution: WindowResolution,
    ) -> Result<(), WindowTargetError> {
        if !resolution.safe_area_insets.is_valid() {
            return Err(WindowTargetError::InvalidSafeAreaInsets { window_id });
        }
        let mut registry = self.lock();
        match registry.entries.entry(window_id) {
            Entry::Vacant(entry) => {
                let generation = crate::WindowGeneration::allocate()
                    .map_err(|_| WindowTargetError::SurfaceGenerationExhausted { window_id })?;
                entry.insert(BackendWindowEntry::new(provider, resolution, generation));
                Ok(())
            }
            Entry::Occupied(_) => Err(WindowTargetError::DuplicateWindow { window_id }),
        }
    }

    #[must_use]
    pub fn is_registered(&self, window_id: WindowId) -> bool {
        self.lock().entries.contains_key(&window_id)
    }

    #[must_use]
    pub fn is_surface_target_active(&self, window_id: WindowId) -> bool {
        let registry = self.lock();
        registry.suspensions == 0
            && registry.entries.get(&window_id).is_some_and(|entry| {
                entry.phase == WindowTargetPhase::Active
                    && !entry.operations.is_poisoned()
                    && entry.fault.is_none()
                    && entry.provider.is_some()
                    && entry.native_available
            })
    }

    pub fn surface_lifecycle(&self, window_id: WindowId) -> Option<WindowSurfaceLifecycle> {
        let registry = self.lock();
        let mut current = registry.entries.get(&window_id)?.lifecycle(window_id);
        if registry.suspensions != 0 && current.state != WindowSurfaceState::Closing {
            current.state = WindowSurfaceState::SurfaceDetached;
        }
        Some(current)
    }

    pub fn can_attach_surface(&self, window_id: WindowId) -> bool {
        let registry = self.lock();
        registry.suspensions == 0
            && registry.entries.get(&window_id).is_some_and(|entry| {
                entry.phase == WindowTargetPhase::Active
                    && !entry.operations.is_poisoned()
                    && entry.native_available
                    && !entry.surface_owned
                    && !entry.occluded
                    && !entry.resolution.is_zero_sized()
            })
    }

    pub fn window_generation(&self, id: WindowId) -> Option<crate::WindowGeneration> {
        self.lock().entries.get(&id).map(|entry| entry.incarnation)
    }

    pub fn viewport_metrics(&self, id: WindowId) -> Option<crate::WindowViewportMetrics> {
        let registry = self.lock();
        let entry = registry.entries.get(&id)?;
        Some(crate::WindowViewportMetrics {
            geometry_revision: entry.geometry.get(),
            ..entry.viewport?
        })
    }

    /// A change of interaction geometry never reserves another surface binding.
    pub fn update_viewport(
        &self,
        window_id: WindowId,
        metrics: crate::WindowViewportMetrics,
    ) -> Result<bool, WindowTargetError> {
        self.update_metrics(window_id, metrics.resolution, Some(metrics))
    }
    pub fn update_geometry(
        &self,
        window_id: WindowId,
        resolution: WindowResolution,
    ) -> Result<bool, WindowTargetError> {
        self.update_metrics(window_id, resolution, None)
    }
    fn update_metrics(
        &self,
        window_id: WindowId,
        resolution: WindowResolution,
        viewport: Option<crate::WindowViewportMetrics>,
    ) -> Result<bool, WindowTargetError> {
        if !resolution.safe_area_insets.is_valid() {
            return Err(WindowTargetError::InvalidSafeAreaInsets { window_id });
        }
        let operations = self
            .operations(window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let _operation = lock_operations(&operations);
        let mut registry = self.lock();
        let entry = registry
            .entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let mut metrics =
            match viewport.or_else(|| entry.viewport.map(|m| m.with_resolution(resolution))) {
                Some(m) => m,
                None => crate::WindowViewportMetrics::from_resolution(resolution, 0)
                    .map_err(|error| WindowTargetError::InvalidViewport { window_id, error })?,
            };
        metrics.geometry_revision = 0;
        metrics
            .validate()
            .map_err(|error| WindowTargetError::InvalidViewport { window_id, error })?;
        if entry.viewport == Some(metrics) {
            return Ok(false);
        }
        entry.geometry.0 = entry
            .geometry
            .0
            .checked_add(1)
            .ok_or(WindowTargetError::GeometryGenerationExhausted { window_id })?;
        entry.owner.invalidate();
        entry.resolution = resolution;
        entry.viewport = Some(metrics);
        entry.presented = None;
        Ok(true)
    }

    pub fn set_occluded(&self, window_id: WindowId, occluded: bool) {
        let Some(operations) = self.operations(window_id) else {
            return;
        };
        let _operation = lock_operations(&operations);
        if let Some(entry) = self.lock().entries.get_mut(&window_id) {
            entry.set_occluded(occluded);
        }
    }

    /// Suspends presentation without retiring the logical window. The old surface
    /// retains its own provider reference until the renderer drops it.
    pub fn detach_surface(
        &self,
        window_id: WindowId,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        let operations = self
            .operations(window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let operation = lock_operations(&operations);
        let mut registry = self.lock();
        let BackendWindowRegistry {
            entries, events, ..
        } = &mut *registry;
        let entry = entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        if entry.phase != WindowTargetPhase::Active {
            return Err(WindowTargetError::SurfaceActivationAfterRetirement { window_id });
        }
        if entry.provider.is_none() {
            return Ok(WindowTargetTransition::Unchanged);
        }
        if events.len() >= crate::runtime::MAX_PENDING_WINDOW_EVENTS {
            return Err(WindowTargetError::LifecycleQueueFull { window_id });
        }
        entry.detach_binding();
        entry.native_available = false;
        entry.binding_reserved = false;
        entry.presented = None;
        entry.resume_floor = entry.last_presented;
        let provider = entry.provider.take();
        events.push(WindowEvent::SurfaceDetached { window_id });
        drop(registry);
        drop(operation);
        drop(provider);
        Ok(WindowTargetTransition::Applied)
    }

    /// Installs a fresh provider and reserves its generation. The scale factor in
    /// `resolution` is authoritative. Only one native owner may exist at a time.
    pub fn reattach_surface(
        &self,
        window_id: WindowId,
        provider: WindowHandleProvider,
        resolution: WindowResolution,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        if !resolution.scale_factor.is_finite() || resolution.scale_factor <= 0.0 {
            return Err(WindowTargetError::InvalidScaleFactor { window_id });
        }
        if !resolution.safe_area_insets.is_valid() {
            return Err(WindowTargetError::InvalidSafeAreaInsets { window_id });
        }
        let operations = self
            .operations(window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let _operation = lock_operations(&operations);
        let mut registry = self.lock();
        let BackendWindowRegistry {
            entries, events, ..
        } = &mut *registry;
        let entry = entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        if entry.phase != WindowTargetPhase::Active {
            return Err(WindowTargetError::SurfaceActivationAfterRetirement { window_id });
        }
        if entry.operations.is_poisoned() {
            return Err(WindowTargetError::SurfaceUnavailable { window_id });
        }
        if entry.provider.is_some() {
            return Err(WindowTargetError::SurfaceAlreadyActive { window_id });
        }
        if events.len() + 2 > crate::runtime::MAX_PENDING_WINDOW_EVENTS {
            return Err(WindowTargetError::LifecycleQueueFull { window_id });
        }
        if entry.binding.0 >= u64::MAX - 1 {
            return Err(WindowTargetError::SurfaceGenerationExhausted { window_id });
        }
        entry.geometry.0 = entry
            .geometry
            .0
            .checked_add(1)
            .ok_or(WindowTargetError::GeometryGenerationExhausted { window_id })?;
        entry.binding.0 += 1;
        entry.binding_reserved = true;
        entry.provider = Some(provider);
        entry.resolution = resolution;
        entry.viewport = crate::WindowViewportMetrics::from_resolution(resolution, 0).ok();
        entry.occluded = false;
        entry.native_available = true;
        events.push(WindowEvent::Resized {
            window_id,
            resolution,
        });
        events.push(WindowEvent::SurfaceReattached { window_id });
        Ok(WindowTargetTransition::Applied)
    }

    /// Hosts without WindowPlugin can drain these notifications themselves.
    pub fn take_surface_events(&self) -> Vec<WindowEvent> {
        std::mem::take(&mut self.lock().events)
    }

    /// Verify physical release, not just logical detachment. A suspended registry
    /// cannot admit another owner between this check and the end of the callback.
    pub fn verify_suspended(&self) -> Result<(), WindowTargetError> {
        Self::audit_suspension(&self.lock())
    }

    fn audit_suspension(registry: &BackendWindowRegistry) -> Result<(), WindowTargetError> {
        if registry.suspensions == 0 {
            return Err(WindowTargetError::AdmissionOpen);
        }
        for (&window_id, entry) in &registry.entries {
            if entry.surface_owned {
                return Err(WindowTargetError::SurfaceOwnerStillActive { window_id });
            }
        }
        Ok(())
    }

    /// Revokes admission before the backend drops its surface. Availability can be restored
    /// before the old owner drops, but a replacement may only attach after that drop.
    pub fn set_surface_available(&self, window_id: WindowId, available: bool) {
        let Some(operations) = self.operations(window_id) else {
            return;
        };
        let _operation = lock_operations(&operations);
        if let Some(entry) = self.lock().entries.get_mut(&window_id) {
            entry.native_available = available && entry.provider.is_some();
            if !available {
                entry.detach_binding();
            }
        }
    }

    pub fn clear_presentation(&self, window_id: WindowId) {
        if let Some(entry) = self.lock().entries.get_mut(&window_id) {
            entry.owner.invalidate();
            entry.presented = None;
        }
    }

    /// Import the exact physical acquisition after Queue::present and before UI publication.
    pub fn confirm_lifecycle(
        &self,
        machine: &crate::LifecycleStateMachine,
        permit: crate::PresentationPermit,
        stamp: WindowPresentationStamp,
    ) -> Result<bool, crate::LifecycleError> {
        let registry = self.lock();
        let Some((entry, current)) = registry.current_presentation(stamp.surface.window) else {
            return Ok(false);
        };
        if current != stamp || !entry.owner.was_consumed(permit) {
            return Ok(false);
        }
        machine.confirm_native(permit, stamp)
    }

    pub fn current_presentation(&self, window_id: WindowId) -> Option<WindowPresentationStamp> {
        self.lock()
            .current_presentation(window_id)
            .map(|(_, stamp)| stamp)
    }

    fn publish_presented(
        &self,
        receipt: PresentationReceipt,
        unavailable: &Arc<AtomicBool>,
    ) -> bool {
        let stamp = receipt.stamp;
        let mut registry = self.lock();
        let Some(entry) = registry.entries.get_mut(&stamp.surface.window) else {
            return false;
        };
        if entry.incarnation != receipt.permit.window_generation()
            || !entry.owner.was_consumed(receipt.permit)
            || !entry.admits_presentation(stamp)
            || unavailable.load(Ordering::Acquire)
        {
            return false;
        }
        entry.last_presented = Some(stamp);
        entry.presented = Some(PresentedGeometry {
            stamp,
            unavailable: Arc::downgrade(unavailable),
        });
        true
    }

    pub fn snapshot(&self, window_id: WindowId) -> Result<WindowTargetSnapshot, WindowTargetError> {
        self.lock()
            .entries
            .get(&window_id)
            .map(BackendWindowEntry::snapshot)
            .ok_or(WindowTargetError::UnknownWindow { window_id })
    }

    pub fn acquire_surface(
        &self,
        window_id: WindowId,
    ) -> Result<WindowSurfaceBinding, WindowTargetError> {
        let mut registry = self.lock();
        if registry.suspensions != 0 {
            return Err(WindowTargetError::SurfaceUnavailable { window_id });
        }
        let entry = registry
            .entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        if entry.phase != WindowTargetPhase::Active || entry.fault.is_some() {
            return Err(WindowTargetError::SurfaceActivationAfterRetirement { window_id });
        }
        if !entry.native_available || entry.operations.is_poisoned() {
            return Err(WindowTargetError::SurfaceUnavailable { window_id });
        }
        if entry.surface_owned {
            return Err(WindowTargetError::SurfaceAlreadyActive { window_id });
        }
        if !entry.binding_reserved && entry.binding.0 >= u64::MAX - 1 {
            return Err(WindowTargetError::SurfaceGenerationExhausted { window_id });
        }
        let generation = SurfaceBindingGen(entry.binding.0 + u64::from(!entry.binding_reserved));
        let source = Arc::clone(
            &entry
                .provider
                .as_ref()
                .ok_or(WindowTargetError::SurfaceActivationAfterRetirement { window_id })?
                .source,
        );
        entry.owner.invalidate();
        entry.binding_reserved = false;
        entry.binding = generation;
        entry.last_owner = Some(generation);
        entry.surface_owned = true;
        Ok(WindowSurfaceBinding {
            handle_source: WindowSurfaceHandleSource {
                source,
                authority: self.clone(),
                window_id,
                generation,
            },
            lease: WindowSurfaceLease {
                authority: self.clone(),
                window_id,
                generation,
                operations: entry.operations.clone(),
            },
        })
    }

    pub fn request_retirement(
        &self,
        window_id: WindowId,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        let operations = self
            .operations(window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let _operation = lock_operations(&operations);
        let mut registry = self.lock();
        let entry = registry
            .entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        Ok(entry.request_retirement())
    }

    fn request_surface_retirement(
        &self,
        window_id: WindowId,
        generation: SurfaceBindingGen,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        let operations = self
            .operations(window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let _operation = lock_operations(&operations);
        let mut registry = self.lock();
        let entry = registry
            .entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        if entry.binding != generation {
            return Err(WindowTargetError::StaleSurfaceBinding { window_id });
        }
        Self::validate_surface_generation(entry, window_id, generation)?;
        Ok(entry.request_retirement())
    }

    fn surface_retirement_requested(
        &self,
        window_id: WindowId,
        generation: SurfaceBindingGen,
    ) -> Result<bool, WindowTargetError> {
        let registry = self.lock();
        let entry = registry
            .entries
            .get(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        Self::validate_surface_generation(entry, window_id, generation)?;
        Ok(entry.phase == WindowTargetPhase::RetireRequested && entry.surface_owned)
    }

    pub fn request_retirements(&self, window_ids: &[WindowId]) -> Result<(), WindowTargetError> {
        let operations = window_ids
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|window_id| {
                self.operations(window_id)
                    .ok_or(WindowTargetError::UnknownWindow { window_id })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let _operations: Vec<_> = operations
            .iter()
            .map(|operations| lock_operations(operations))
            .collect();
        let mut registry = self.lock();
        if let Some(window_id) = window_ids
            .iter()
            .find(|window_id| !registry.entries.contains_key(window_id))
        {
            return Err(WindowTargetError::UnknownWindow {
                window_id: *window_id,
            });
        }
        for window_id in window_ids {
            registry
                .entries
                .get_mut(window_id)
                .ok_or(WindowTargetError::UnknownWindow {
                    window_id: *window_id,
                })?
                .request_retirement();
        }
        Ok(())
    }

    fn acknowledge_surface_dropped(
        &self,
        window_id: WindowId,
        generation: SurfaceBindingGen,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        let mut registry = self.lock();
        let entry = registry
            .entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        Self::validate_surface_generation(entry, window_id, generation)?;
        if !entry.surface_owned {
            return Ok(WindowTargetTransition::Unchanged);
        }
        entry.detach_binding();
        entry.surface_owned = false;
        if entry.phase == WindowTargetPhase::RetireRequested {
            entry.phase = WindowTargetPhase::SurfaceRetired;
        }
        Ok(WindowTargetTransition::Applied)
    }

    fn confirm_surface_owner_dropped(
        &self,
        window_id: WindowId,
        generation: SurfaceBindingGen,
    ) -> Result<(), WindowTargetError> {
        let registry = self.lock();
        let entry = registry
            .entries
            .get(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        Self::validate_surface_generation(entry, window_id, generation)?;
        if entry.surface_owned {
            Err(WindowTargetError::SurfaceOwnerStillActive { window_id })
        } else {
            Ok(())
        }
    }

    fn validate_surface_generation(
        entry: &BackendWindowEntry,
        window_id: WindowId,
        generation: SurfaceBindingGen,
    ) -> Result<(), WindowTargetError> {
        if entry.last_owner == Some(generation) {
            Ok(())
        } else {
            Err(WindowTargetError::StaleSurfaceBinding { window_id })
        }
    }

    pub fn release_provider(
        &self,
        window_id: WindowId,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        let provider = {
            let mut registry = self.lock();
            let entry = registry
                .entries
                .get_mut(&window_id)
                .ok_or(WindowTargetError::UnknownWindow { window_id })?;
            match entry.phase {
                WindowTargetPhase::SurfaceRetired => {
                    let provider = entry.provider.take();
                    entry.phase = if entry.native_destroyed() {
                        WindowTargetPhase::NativeDestroyed
                    } else {
                        WindowTargetPhase::ProviderReleased
                    };
                    provider
                }
                WindowTargetPhase::ProviderReleased | WindowTargetPhase::NativeDestroyed => {
                    return Ok(WindowTargetTransition::Unchanged);
                }
                WindowTargetPhase::Active | WindowTargetPhase::RetireRequested => {
                    return Err(WindowTargetError::ProviderReleaseBeforeSurfaceRetirement {
                        window_id,
                    });
                }
            }
        };
        drop(provider);
        Ok(WindowTargetTransition::Applied)
    }

    pub fn release_retired_providers(
        &self,
        window_ids: impl IntoIterator<Item = WindowId>,
    ) -> Result<(), WindowTargetError> {
        let mut first_error = None;
        for window_id in window_ids {
            if let Err(error) = self.release_provider(window_id) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn all_native_destroyed(
        &self,
        window_ids: impl IntoIterator<Item = WindowId>,
    ) -> Result<bool, WindowTargetError> {
        // Caller iteration (including Drop) may re-enter this registry.
        let window_ids: Vec<_> = window_ids.into_iter().collect();
        let registry = self.lock();
        for window_id in window_ids {
            let entry = registry
                .entries
                .get(&window_id)
                .ok_or(WindowTargetError::UnknownWindow { window_id })?;
            if !entry.native_destroyed() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn mark_native_destroyed(
        &self,
        window_id: WindowId,
    ) -> Result<WindowTargetTransition, WindowTargetError> {
        let operations = self
            .operations(window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        let _operation = lock_operations(&operations);
        let mut registry = self.lock();
        let entry = registry
            .entries
            .get_mut(&window_id)
            .ok_or(WindowTargetError::UnknownWindow { window_id })?;
        if entry.native_destroyed() {
            return Ok(WindowTargetTransition::Unchanged);
        }

        if entry.phase == WindowTargetPhase::ProviderReleased {
            entry.phase = WindowTargetPhase::NativeDestroyed;
        } else {
            entry.fault = Some(WindowTargetFault::ExternallyDestroyed);
            if entry.phase == WindowTargetPhase::Active {
                entry.request_retirement();
            }
        }
        Ok(WindowTargetTransition::Applied)
    }
}

#[test]
fn poisoned_native_locks_close_admission_but_preserve_lease_teardown() {
    for registry in [true, false] {
        let id = WindowId::PRIMARY;
        let handles = BackendWindowHandles::default();
        handles
            .insert(id, crate::runtime::tests::provider())
            .unwrap();
        let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
        assert!(lease.can_acquire_frame());
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if registry {
                    let _guard = handles.lock();
                    panic!("registry failure");
                }
                let _guard = lease.lock_operations();
                panic!("native operation failure");
            }))
            .is_err()
        );
        assert!(!lease.can_acquire_frame());
        assert!(!handles.is_surface_target_active(id));
        if registry {
            assert_eq!(
                handles.snapshot(id).unwrap().fault,
                Some(WindowTargetFault::RegistryPoisoned)
            );
        }
        drop(source);
        drop(lease);
        assert!(!handles.snapshot(id).unwrap().surface_active);
        assert!(handles.acquire_surface(id).is_err());
    }
}

#[cfg(test)]
fn poison_operations(lease: &WindowSurfaceLease) {
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _operation = lease.lock_operations();
            panic!("native operation failure");
        }))
        .is_err()
    );
}

#[test]
fn operations_poison_after_physical_handoff_blocks_lifecycle_confirmation() {
    use crate::{LifecycleEvent, LifecycleStateMachine, WindowPlugin, sync_window_lifecycle};
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(handles.clone());
    sync_window_lifecycle(world, id).unwrap();
    let machine = world.resource::<LifecycleStateMachine>();
    let surface = lease.ready().unwrap().stamp;
    let epoch = std::num::NonZeroU64::MIN;
    machine
        .record(LifecycleEvent::DeviceAvailable { epoch })
        .unwrap();
    machine
        .record(LifecycleEvent::SurfaceBound { stamp: surface })
        .unwrap();
    let signal = Arc::new(AtomicBool::new(false));
    let operation = lease.lock_operations();
    let permit = lease.acquire_permit(surface, epoch).unwrap();
    let stamp = WindowPresentationStamp {
        surface,
        gpu_epoch: epoch,
        frame_index: 1,
        presentation_sequence: permit.acquisition_serial().get(),
        external_texture_revision: None,
    };
    let receipt = lease.consume_permit(permit, epoch, stamp).unwrap();
    assert!(lease.confirm_presented(receipt, &signal));
    drop(operation);
    assert_eq!(handles.current_presentation(id), Some(stamp));
    poison_operations(&lease);
    assert_eq!(handles.current_presentation(id), None);
    assert!(!handles.confirm_lifecycle(machine, permit, stamp).unwrap());
    assert_eq!(machine.window(id).unwrap().last_presented, None);
}

#[test]
fn poisoned_operations_reject_reattachment_without_side_effects() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    poison_operations(&lease);
    handles.detach_surface(id).unwrap();
    drop((source, lease));
    handles.take_surface_events();
    let before = handles.surface_lifecycle(id).unwrap();
    assert_eq!(
        handles.reattach_surface(
            id,
            crate::runtime::tests::provider(),
            WindowResolution::new(640, 480)
        ),
        Err(WindowTargetError::SurfaceUnavailable { window_id: id })
    );
    assert_eq!(handles.surface_lifecycle(id).unwrap(), before);
    assert!(!handles.snapshot(id).unwrap().provider_present);
    assert!(handles.take_surface_events().is_empty());
}

#[test]
fn destruction_snapshot_allows_iterator_to_release_surface() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (source, _lease) = handles.acquire_surface(id).unwrap().into_parts();
    let mut source = Some(source);
    let ids = std::iter::once_with(|| {
        assert!(handles.registry.try_lock().is_ok());
        drop(source.take());
        id
    });
    assert!(!handles.all_native_destroyed(ids).unwrap());
    assert!(!handles.snapshot(id).unwrap().surface_active);
}

#[test]
fn destruction_iterator_panic_leaves_registry_available() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handles.all_native_destroyed(std::iter::once_with(|| panic!("iterator failure")))
        }))
        .is_err()
    );
    assert!(handles.can_attach_surface(id));
    assert_eq!(handles.snapshot(id).unwrap().fault, None);
}
