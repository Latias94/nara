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

mod lease;
mod retirement;
mod surface;
#[cfg(test)]
mod tests;
mod types;

pub use lease::{
    PresentationReceipt, WindowHandleProvider, WindowSurfaceBinding, WindowSurfaceHandleSource,
    WindowSurfaceLease,
};
pub use surface::NativeSurfaceAuthority;
pub use types::{
    PresentedWindowIme, WindowPresentationRequirement, WindowSurfaceLifecycle, WindowTargetError,
    WindowTargetFault, WindowTargetPhase, WindowTargetSnapshot, WindowTargetTransition,
};

struct PresentedGeometry {
    permit: crate::PresentationPermit,
    stamp: WindowPresentationStamp,
    unavailable: Weak<AtomicBool>,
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
    occluded: bool,
    geometry: WindowGeometryGen,
    viewport: crate::WindowViewportMetrics,
    presented: Option<PresentedGeometry>,
}

impl BackendWindowEntry {
    fn new(
        provider: WindowHandleProvider,
        viewport: crate::WindowViewportMetrics,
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
            occluded: false,
            geometry: WindowGeometryGen::default(),
            viewport,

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
        } else if self.viewport.resolution.is_zero_sized() {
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
            resolution: self.viewport.resolution,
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

    fn ready_for(&self, stamp: WindowSurfaceStamp) -> bool {
        let current = self.lifecycle(stamp.window);
        current.state == WindowSurfaceState::Ready && current.stamp == stamp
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
    snapshot_len: usize,
}

impl BackendWindowRegistry {
    fn current_presentation(
        &self,
        window_id: WindowId,
    ) -> Option<(&BackendWindowEntry, &PresentedGeometry)> {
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
        .then_some((entry, presented))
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

impl fmt::Debug for BackendWindowHandles {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let targets = self.lock().entries.len();
        formatter
            .debug_struct("BackendWindowHandles")
            .field("targets", &targets)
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
            registry.snapshot_len = 0;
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
        let viewport = validated_viewport(window_id, resolution)?;
        let mut registry = self.lock();
        match registry.entries.entry(window_id) {
            Entry::Vacant(entry) => {
                let generation = crate::WindowGeneration::allocate()
                    .map_err(|_| WindowTargetError::SurfaceGenerationExhausted { window_id })?;
                entry.insert(BackendWindowEntry::new(provider, viewport, generation));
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
                    && !entry.viewport.resolution.is_zero_sized()
            })
    }

    pub fn window_generation(&self, id: WindowId) -> Option<crate::WindowGeneration> {
        self.lock().entries.get(&id).map(|entry| entry.incarnation)
    }

    pub(crate) fn native_state(&self, id: WindowId) -> Option<(crate::WindowGeneration, bool)> {
        let registry = self.lock();
        let entry = registry.entries.get(&id)?;
        Some((entry.incarnation, entry.occluded))
    }

    pub fn viewport_metrics(&self, id: WindowId) -> Option<crate::WindowViewportMetrics> {
        let registry = self.lock();
        let entry = registry.entries.get(&id)?;
        Some(crate::WindowViewportMetrics {
            geometry_revision: entry.geometry.get(),
            ..entry.viewport
        })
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
        if current.stamp != stamp || current.permit != permit || !entry.owner.was_consumed(permit) {
            return Ok(false);
        }
        machine.confirm_native(permit, stamp)
    }

    pub fn current_presentation(&self, window_id: WindowId) -> Option<WindowPresentationStamp> {
        self.lock()
            .current_presentation(window_id)
            .map(|(_, presented)| presented.stamp)
    }

    fn publish_presented(
        &self,
        receipt: PresentationReceipt,
        unavailable: &Arc<AtomicBool>,
    ) -> bool {
        let stamp = receipt.stamp;
        let mut registry = self.lock();
        if registry.suspensions != 0 {
            return false;
        }
        let Some(entry) = registry.entries.get_mut(&stamp.surface.window) else {
            return false;
        };
        if entry.incarnation != receipt.permit.window_generation()
            || !entry.owner.was_consumed(receipt.permit)
            || !entry.ready_for(stamp.surface)
            || unavailable.load(Ordering::Acquire)
        {
            return false;
        }
        entry.presented = Some(PresentedGeometry {
            permit: receipt.permit,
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
}

fn validated_viewport(
    window_id: WindowId,
    resolution: WindowResolution,
) -> Result<crate::WindowViewportMetrics, WindowTargetError> {
    if !resolution.scale_factor.is_finite() || resolution.scale_factor <= 0.0 {
        return Err(WindowTargetError::InvalidScaleFactor { window_id });
    }
    if !resolution.safe_area_insets.is_valid() {
        return Err(WindowTargetError::InvalidSafeAreaInsets { window_id });
    }
    crate::WindowViewportMetrics::from_resolution(resolution, 0)
        .map_err(|error| WindowTargetError::InvalidViewport { window_id, error })
}
