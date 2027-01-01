use super::*;

impl BackendWindowHandles {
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

    pub(super) fn request_surface_retirement(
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

    pub(super) fn surface_retirement_requested(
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

    pub(super) fn acknowledge_surface_dropped(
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

    pub(super) fn confirm_surface_owner_dropped(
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
