use super::*;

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
    pub(super) stamp: WindowPresentationStamp,
    pub(super) permit: crate::PresentationPermit,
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
            .map_or(1, |entry| entry.owner.next_sequence())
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
            || !entry.ready_for(stamp.surface)
        {
            return None;
        }
        entry
            .owner
            .consume(permit, entry.incarnation, stamp.surface, epoch, stamp)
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
        let registry = self.authority.lock();
        registry.suspensions == 0
            && stamp.surface.window == self.window_id
            && stamp.surface.binding == self.generation
            && registry
                .entries
                .get(&self.window_id)
                .is_some_and(|entry| entry.ready_for(stamp.surface) && entry.owner.is_newer(stamp))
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

impl BackendWindowHandles {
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
}
