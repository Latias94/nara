use super::*;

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

impl BackendWindowHandles {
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
        Self::apply_metrics(entry, window_id, resolution, viewport)
    }

    fn apply_metrics(
        entry: &mut BackendWindowEntry,
        window_id: WindowId,
        resolution: WindowResolution,
        viewport: Option<crate::WindowViewportMetrics>,
    ) -> Result<bool, WindowTargetError> {
        let mut metrics = viewport.unwrap_or_else(|| entry.viewport.with_resolution(resolution));
        metrics.geometry_revision = 0;
        metrics
            .validate()
            .map_err(|error| WindowTargetError::InvalidViewport { window_id, error })?;
        if entry.viewport == metrics {
            return Ok(false);
        }
        entry.geometry.0 = entry
            .geometry
            .0
            .checked_add(1)
            .ok_or(WindowTargetError::GeometryGenerationExhausted { window_id })?;
        entry.owner.invalidate();
        entry.viewport = metrics;
        entry.presented = None;
        Ok(true)
    }

    // Publish geometry and enqueue its notification under the same registry
    // lock as detach/reattach. Direct events bypass the queue.
    pub(crate) fn apply_event(
        &self,
        event: &WindowEvent,
        snapshot: Option<&mut crate::WindowEvents>,
    ) -> Result<(), crate::runtime::WindowDriverEventError> {
        let id = event.window_id();
        let operations = match event {
            WindowEvent::Resized { .. }
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Occluded { .. } => self.operations(id),
            _ => None,
        };
        let _guard = operations.as_deref().map(lock_operations);
        let mut registry = self.lock();
        if snapshot.is_some() && registry.events.len() >= crate::runtime::MAX_PENDING_WINDOW_EVENTS
        {
            return Err(crate::runtime::WindowDriverEventError::CapacityExceeded);
        }
        if let Some(entry) = registry.entries.get_mut(&id) {
            match *event {
                WindowEvent::Resized { resolution, .. } => {
                    Self::apply_metrics(entry, id, resolution, None)?;
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    let resolution = entry.viewport.resolution.with_scale_factor(scale_factor);
                    Self::apply_metrics(entry, id, resolution, None)?;
                }
                WindowEvent::Occluded { occluded, .. } => entry.set_occluded(occluded),
                _ => {}
            }
        }
        if let Some(snapshot) = snapshot {
            registry.events.push(event.clone());
            registry.publish_snapshot(snapshot);
        }
        Ok(())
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
        let viewport = validated_viewport(window_id, resolution)?;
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
        entry.viewport = viewport;
        entry.occluded = false;
        entry.native_available = true;
        events.push(WindowEvent::Resized {
            window_id,
            resolution,
        });
        events.push(WindowEvent::SurfaceReattached { window_id });
        Ok(WindowTargetTransition::Applied)
    }

    pub(crate) fn take_pending_events(
        &self,
        snapshot: &mut crate::WindowEvents,
        pending: &mut Vec<WindowEvent>,
    ) {
        let mut registry = self.lock();
        registry.publish_snapshot(snapshot);
        // Recycle the previous frame's buffer without holding the lock during ECS writes.
        std::mem::swap(&mut registry.events, pending);
        registry.snapshot_len = 0;
    }

    /// Hosts without WindowPlugin can drain these notifications themselves.
    pub fn take_surface_events(&self) -> Vec<WindowEvent> {
        let mut registry = self.lock();
        registry.snapshot_len = 0;
        std::mem::take(&mut registry.events)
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
}

impl BackendWindowRegistry {
    // Driver snapshots are visible immediately. First only appends the suffix
    // of surface notifications produced since the last driver callback.
    fn publish_snapshot(&mut self, snapshot: &mut crate::WindowEvents) {
        snapshot
            .events
            .extend_from_slice(&self.events[self.snapshot_len..]);
        self.snapshot_len = self.events.len();
    }
}
