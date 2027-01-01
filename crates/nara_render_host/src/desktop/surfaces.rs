//! Surface retirement, presentation invalidation and retry eligibility.

use super::*;

pub(super) fn release_surface(
    world: &World,
    id: WindowId,
    surface: DesktopSurface,
) -> Result<(), AppRunError> {
    let lifecycle = world.get_resource::<Lifecycle>();
    if let Some(machine) = lifecycle {
        surface_lost(machine, id)?;
    }
    surface.release().map_err(desktop_error)?;
    if let Some(machine) = lifecycle {
        surface_retired(machine, id)?;
    }
    Ok(())
}
pub(super) fn check_recovery(machine: &Lifecycle, primary: WindowId) -> Result<(), AppRunError> {
    if machine.gpu().phase == Phase::Exhausted {
        return Err(desktop_error("GPU device recovery exhausted"));
    }
    if machine
        .window(primary)
        .is_some_and(|w| !w.closing && w.recovery.phase == Phase::Exhausted)
    {
        return Err(desktop_error("primary window surface recovery exhausted"));
    }
    Ok(())
}
pub(super) fn surface_lost(machine: &Lifecycle, id: WindowId) -> Result<(), AppRunError> {
    if let Some(w) = machine.window(id)
        && let Some(binding) = w.surface_generation
        && w.recovery.phase == Phase::Available
    {
        machine
            .record(Event::SurfaceLost {
                stamp: WindowSurfaceStamp::offscreen(id, binding, w.geometry_revision),
            })
            .map_err(desktop_error)?;
    }
    Ok(())
}
pub(super) fn surface_retired(machine: &Lifecycle, id: WindowId) -> Result<(), AppRunError> {
    if let Some(w) = machine.window(id)
        && w.recovery.phase == Phase::WaitingForRetirement
        && let Some(ticket) = w.recovery.scheduled
    {
        machine
            .record(Event::RecoveryFinished {
                ticket,
                result: RecoveryResult::Retired,
            })
            .map_err(desktop_error)?;
    }
    Ok(())
}
impl DesktopPresentationDriver {
    pub(super) fn eligible_surfaces(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        instance: &wgpu::Instance,
        now: Instant,
        windows: impl Iterator<Item = (nara_render_core::RenderWindowPacket, bool)>,
    ) -> Result<BTreeMap<WindowId, WindowSurfaceStamp>, AppRunError> {
        let mut eligible = BTreeMap::new();
        for (target, redraw) in windows {
            let id = target.id;
            let slot = self.surfaces.entry(id).or_default();
            let Some(current) = handles.surface_lifecycle(id) else {
                slot.retry = None;
                continue;
            };
            slot.blocked =
                current.state != WindowSurfaceState::Ready && !handles.can_attach_surface(id);
            if slot.blocked {
                continue;
            }
            nara_window::sync_window_lifecycle(world, id).map_err(desktop_error)?;
            let machine = world.resource::<Lifecycle>();
            let Some(state) = machine.window(id) else {
                continue;
            };
            if state.closing
                || state.zero_extent
                || state.occluded
                || !matches!(
                    state.recovery.phase,
                    Phase::Invalidated | Phase::Available | Phase::Requesting
                )
            {
                continue;
            }
            let ticket = state.recovery.in_flight;
            let fresh = ticket.is_some() || redraw;
            if !slot.take_attempt(
                current.stamp,
                current.resolution == target.resolution,
                fresh,
                now,
            ) {
                continue;
            }
            if slot.surface.is_none() && handles.can_attach_surface(id) {
                match DesktopSurface::new(instance, handles, id) {
                    Ok(surface) => {
                        let stamp = handles
                            .surface_lifecycle(id)
                            .ok_or_else(|| desktop_error("missing surface"))?
                            .stamp;
                        let event = match ticket {
                            Some(ticket) => Event::RecoveryFinished {
                                ticket,
                                result: RecoveryResult::Recovered(
                                    std::num::NonZeroU64::new(surface.generation())
                                        .ok_or_else(|| desktop_error("invalid binding"))?,
                                ),
                            },
                            None => Event::SurfaceBound { stamp },
                        };
                        if matches!(
                            machine.record(event).map_err(desktop_error)?,
                            TransitionOutcome::Applied | TransitionOutcome::Recovered
                        ) {
                            slot.surface = Some(surface)
                        } else {
                            surface.release().map_err(desktop_error)?;
                            surface_retired(machine, id)?;
                        }
                    }
                    Err(error) => {
                        if let Some(ticket) = ticket {
                            machine
                                .record(Event::RecoveryFinished {
                                    ticket,
                                    result: RecoveryResult::Failed,
                                })
                                .map_err(desktop_error)?;
                        } else if state.recovery.phase == Phase::Available {
                            surface_lost(machine, id)?;
                            surface_retired(machine, id)?;
                        } else {
                            machine
                                .record(Event::SurfaceCreationFailed { window: id })
                                .map_err(desktop_error)?;
                        }
                        record_surface_error(world, &error);
                    }
                }
            }
            if slot.surface.is_some()
                && let Some(current) = handles.surface_lifecycle(id)
                && current.state == WindowSurfaceState::Ready
                && current.resolution == target.resolution
            {
                eligible.insert(id, current.stamp);
            }
        }
        Ok(eligible)
    }

    pub(super) fn clear_display(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        window: WindowId,
    ) {
        self.clear_receipt(world, handles, window);
        if let Some(renderer) = &mut self.renderer {
            renderer.on_surface_invalidated(world, window);
        }
    }
    pub(super) fn clear_receipt(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        window: WindowId,
    ) {
        self.publication
            .submitted
            .remove(&RenderTarget::Window(window));
        #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
        if let Some(stats) = &mut self.stats
            && stats
                .pacing
                .last
                .is_some_and(|(key, _)| key.window == window)
        {
            stats.pacing = PresentPacing::default();
        }
        handles.clear_presentation(window);
        clear_presented_window_frame(world, window);
        let entity = world
            .query::<(nara_ecs::Entity, &Window, &PresentedWindowIme)>()
            .iter(world)
            .find_map(|(entity, w, _)| (w.id == window).then_some(entity));
        if let Some(entity) = entity {
            world.entity_mut(entity).remove::<PresentedWindowIme>();
        }
        let mut observation = world.get_resource_or_init::<DesktopPresentation>();
        observation.windows.remove(&window);
        if observation
            .latest
            .is_some_and(|frame| frame.window == window)
        {
            observation.latest = observation
                .windows
                .values()
                .max_by_key(|frame| frame.frame_index)
                .copied();
        }
        #[cfg(feature = "render-diagnostics")]
        if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
            diagnostics.revoke_target(RenderTarget::Window(window));
        }
        self.sync_health(world, true);
    }

    pub(super) fn detach_display(&mut self, world: &mut World, handles: &BackendWindowHandles) {
        self.publication.revoke();
        #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
        if let Some(stats) = &mut self.stats {
            stats.pacing = PresentPacing::default();
        }
        self.image_retries.clear();
        for slot in self.surfaces.values_mut() {
            slot.retry = None;
        }
        let mut observation = world.get_resource_or_init::<DesktopPresentation>();
        for &window in observation.windows.keys() {
            handles.clear_presentation(window);
        }
        observation.windows.clear();
        observation.latest = None;
        world.insert_resource(GpuTelemetry::default());
        world.insert_resource(RenderShaderErrors::default());
        clear_presented_world_frame(world);
        #[cfg(feature = "render-diagnostics")]
        if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
            diagnostics.clear();
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.on_surface_detached(world);
        }
        self.sync_health(world, false);
    }

    // Native backends may retain a Closing entry after destroying its provider.
    // A suspended window still owns its slot even while its surface is absent.
    pub(super) fn prune_closed_surfaces(&mut self, world: &World, handles: &BackendWindowHandles) {
        let mut live_windows = None;
        self.surfaces.retain(|&id, slot| {
            slot.surface.is_some()
                || handles
                    .surface_lifecycle(id)
                    .is_some_and(|s| s.state != WindowSurfaceState::Closing)
                || live_windows
                    .get_or_insert_with(|| {
                        world
                            .try_query::<&Window>()
                            .map_or_else(HashSet::new, |mut query| {
                                query.iter(world).map(|window| window.id).collect()
                            })
                    })
                    .contains(&id)
        });
    }

    pub(super) fn sync_surfaces(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
    ) -> Result<HashSet<RenderTarget>, AppRunError> {
        let mut redraw = HashSet::new();
        let stale: Vec<_> = world
            .get_resource::<DesktopPresentation>()
            .into_iter()
            .flat_map(|observation| &observation.windows)
            .filter(|(id, frame)| handles.current_presentation(**id) != Some(frame.presentation))
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            self.clear_display(world, handles, id);
            // Viewport-only invalidation needs a fresh presentation even when
            // the host is paused on the same extraction.
            if handles
                .surface_lifecycle(id)
                .is_some_and(|c| c.state == WindowSurfaceState::Ready)
            {
                redraw.insert(RenderTarget::Window(id));
            }
        }
        for (&id, slot) in &mut self.surfaces {
            let current = handles.surface_lifecycle(id);
            if let Some(machine) = world.get_resource::<Lifecycle>()
                && machine
                    .window(id)
                    .is_some_and(|w| w.recovery.phase == Phase::WaitingForRetirement)
                && machine.gpu().phase != Phase::WaitingForRetirement
            {
                slot.retry = None;
                if let Some(surface) = slot.surface.take() {
                    surface.release().map_err(desktop_error)?;
                }
                surface_retired(machine, id)?;
                handles.clear_presentation(id);
            }
            let blocked = current.is_none_or(|c| {
                c.state != WindowSurfaceState::Ready && !handles.can_attach_surface(id)
            });
            if slot.blocked && !blocked {
                redraw.insert(RenderTarget::Window(id));
            }
            slot.blocked = blocked;
            if let Some(current) = current {
                slot.expire_retry(current.stamp);
                // Suspend and resume can both occur between two maintenance calls.
                if slot
                    .surface
                    .as_ref()
                    .is_some_and(|s| s.generation() != current.stamp.binding.get())
                    && let Some(surface) = slot.surface.take()
                {
                    release_surface(world, id, surface)?;
                }
                if current.state == WindowSurfaceState::Ready
                    && slot.surface.is_none()
                    && handles.can_attach_surface(id)
                    && slot.resumed != Some(current.stamp)
                {
                    slot.resumed = Some(current.stamp);
                    redraw.insert(RenderTarget::Window(id));
                }
            }
            match current.map(|current| current.state) {
                Some(WindowSurfaceState::Ready) => {}
                Some(WindowSurfaceState::ZeroExtent | WindowSurfaceState::Occluded) => {
                    slot.retry = None;
                }
                Some(WindowSurfaceState::SurfaceDetached) if handles.can_attach_surface(id) => {}
                _ => {
                    slot.retry = None;
                    if let Some(surface) = slot.surface.take() {
                        release_surface(world, id, surface)?;
                    }
                }
            }
        }
        self.prune_closed_surfaces(world, handles);
        Ok(redraw)
    }
}

impl SurfaceSlot {
    pub(super) fn expire_retry(&mut self, stamp: WindowSurfaceStamp) {
        if self.retry.is_some_and(|retry| retry.stamp != stamp) {
            self.retry = None;
        }
    }

    pub(super) fn take_attempt(
        &mut self,
        stamp: WindowSurfaceStamp,
        geometry_matches: bool,
        fresh: bool,
        now: Instant,
    ) -> bool {
        self.expire_retry(stamp);
        if !geometry_matches {
            self.retry = None;
            return false;
        }
        let due = self.retry.map_or(fresh, |retry| now >= retry.at);
        if due {
            self.retry = None;
        }
        due
    }
}
