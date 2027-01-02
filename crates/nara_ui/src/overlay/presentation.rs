use nara_asset::Handle;
use nara_render_core::RenderImage2d;
use nara_render_core::runtime_integration::PresentedDepthPanels;

use super::*;
use crate::{ProjectedWorldHud, UiPresentation};

impl FretOverlay {
    #[cfg(test)]
    pub(crate) fn record_pending_screen(
        &mut self,
        id: UiId,
        window: WindowId,
        stamp: RenderPresentationStamp,
        layout_revision: u64,
    ) {
        self.pending
            .entry((window, stamp))
            .or_default()
            .push(RecordedSurface {
                binding_generation: 0,
                layout_revision,
                id,
                target: RenderTarget::Window(window),
                stamp,
                work: Default::default(),
                world: None,
                world_input_revision: 0,
            });
    }

    fn publish(&mut self, frame: &RenderFramePacket) {
        let target = frame.presentation_target();
        let stamp = frame.presentation_stamp();
        let window = target.window_id(None);
        let world_overlay = matches!(self.kind, OverlayKind::World);
        let mut surfaces = self.surfaces.borrow_mut();
        for surface in surfaces
            .values_mut()
            .filter(|surface| self.kind.owns(surface.mode))
        {
            #[cfg(feature = "ui-inspect")]
            surface.retire_inspection(target, None);
            if let Some(window) = window {
                if surface
                    .presented
                    .is_some_and(|previous| previous.window == window)
                {
                    surface
                        .document
                        .inner
                        .observation
                        .presentation
                        .geometry_valid = false;
                    surface.presented = None;
                    surface.screen_receipt = None;
                }
                if !world_overlay && surface.screen_owner == Some(window) {
                    surface.screen_owner = None;
                }
            }
            if world_overlay {
                surface.clear_world_target_views(target);
            }
        }

        let visible_views = frame.composited_views();
        let records = if let Some(window) = window {
            self.pending.remove(&(window, stamp)).unwrap_or_default()
        } else {
            self.recorded
                .extract_if(.., |record| {
                    record.target == target && record.stamp == stamp
                })
                .collect()
        };
        for record in records {
            if let Some(surface) = surfaces.get_mut(&record.id)
                && self.kind.owns(surface.mode)
                && record.world_input_revision == surface.world_input_revision
                && record.world.is_none_or(|view| {
                    view.layout_revision == surface.document.settled_layout_revision()
                        && visible_views.contains(&view.view)
                })
            {
                #[cfg(feature = "ui-inspect")]
                {
                    surface.inspected_frame = Some(crate::surface::InspectedFrame {
                        target,
                        stamp,
                        layout_revision: record.layout_revision,
                        registration: frame.image_registration().cloned(),
                    });
                }
                if let Some(window) = window {
                    surface.document.inner.observation.presentation =
                        crate::UiPresentationSnapshot {
                            geometry_valid: record.binding_generation == surface.binding_generation
                                && record.layout_revision
                                    == surface.document.settled_layout_revision(),
                            layout_revision: record.layout_revision,
                            frame_index: stamp.frame_index,
                            presentation_sequence: stamp
                                .submission_id
                                .map_or(stamp.frame_index, |id| id.get()),
                            ..Default::default()
                        };
                    if !world_overlay {
                        surface.screen_owner = Some(window);
                        if !surface
                            .document
                            .inner
                            .observation
                            .presentation
                            .geometry_valid
                        {
                            continue;
                        }
                        surface.screen_receipt = Some(crate::surface::ScreenReceipt {
                            stamp,
                            binding: record.binding_generation,
                            layout: record.layout_revision,
                            native: None,
                        });
                    }
                    // publish cleared this window's previous receipt before matching records.
                    if let Some(receipt) = &mut surface.presented
                        && receipt.window == window
                    {
                        receipt.work.accumulate(record.work);
                    } else {
                        surface.presented = Some(UiPresentation {
                            window,
                            frame_index: stamp.frame_index,
                            work: record.work,
                        });
                    }
                }
                if let Some(view) = record.world.filter(|_| surface.world.interactive) {
                    surface.publish_world_view(target, stamp, view, frame.image_registration());
                }
            }
        }
        if world_overlay {
            for surface in surfaces.values_mut() {
                surface.retire_empty_world_target(target);
            }
        }
    }
}

impl RenderPresentationHook for FretOverlay {
    fn on_window_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        let Some(window) = frame.presentation_window() else {
            return;
        };
        self.retire_unused_pass_states(Some(RenderTarget::Window(window.id)));
        let stamp = frame.presentation_stamp();
        // Recording and submission borrow the same immutable World. The host may
        // run another extraction before it actually displays this window.
        if matches!(self.kind, OverlayKind::Screen)
            && let Some(hud) = world.get_resource::<ProjectedWorldHud>()
        {
            self.pending_hud
                .insert((window.id, stamp), hud.capture(frame));
        }
        let records: Vec<_> = self
            .recorded
            .extract_if(.., |record| {
                record.target == RenderTarget::Window(window.id) && record.stamp == stamp
            })
            .collect();
        if !records.is_empty() {
            self.pending.insert((window.id, stamp), records);
        }
    }

    fn on_window_discarded(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        self.pending.remove(&(window, stamp));
        self.pending_hud.remove(&(window, stamp));
    }

    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let Some(window) = frame.presentation_window() else {
            return Ok(());
        };
        if let Some(snapshot) = self
            .pending_hud
            .remove(&(window.id, frame.presentation_stamp()))
            && let Some(hud) = world.get_resource::<ProjectedWorldHud>()
        {
            hud.present(RenderTarget::Window(window.id), snapshot);
        }
        self.windows.insert(window.id);
        self.publish(frame);
        let stamp = frame.presentation_stamp();
        let mut surfaces = self.surfaces.borrow_mut();
        if matches!(self.kind, OverlayKind::World) {
            let views = surfaces
                .values()
                .filter_map(|surface| surface.world_presented.get(&window.id))
                .filter(|presented| presented.stamp == stamp)
                .flat_map(|presented| &presented.views)
                .filter_map(|presented| {
                    matches!(
                        presented.mode,
                        UiSurfaceMode::WorldSpace3d {
                            depth_test: true,
                            ..
                        }
                    )
                    .then_some(presented.view.id)
                });
            PresentedDepthPanels::publish(world, window.id, stamp, views);
        }
        let lifecycle = world.get_resource::<nara_window::LifecycleStateMachine>();
        let metrics = world
            .get_resource::<nara_window::WindowViewportRegistry>()
            .and_then(|r| r.get(window.id));
        for surface in surfaces.values_mut().filter(|s| {
            s.presented
                .is_some_and(|p| p.window == window.id && p.frame_index == stamp.frame_index)
        }) {
            let p = &mut surface.document.inner.observation.presentation;
            if let Some(lifecycle) = lifecycle {
                let g = lifecycle.snapshot(Some(window.id));
                p.surface_generation = g.surface_generation;
                p.gpu_epoch = g.gpu_epoch.map(|v| v.get());
                p.geometry_revision = g.geometry_revision.unwrap_or_default();
                if let Some(last) = lifecycle
                    .window(window.id)
                    .and_then(|w| w.last_presented)
                    .filter(|last| last.frame_index == stamp.frame_index)
                {
                    p.presentation_sequence = last.presentation_sequence;
                    if let Some(receipt) = &mut surface.screen_receipt {
                        receipt.native = Some(last);
                    }
                }
            }
            if let Some(metrics) = metrics {
                p.geometry_revision = metrics.geometry_revision;
            }
        }
        let current = world
            .query::<(&Window, &WindowImeClient)>()
            .iter(world)
            .find(|(w, _)| w.id == window.id)
            .map(|(_, c)| *c)
            .unwrap_or_default();
        let ime = if window_is_focused(world, window.id) {
            let menus = world.get_resource::<crate::navigation::MenuScopes>();
            let single = world
                .get_resource::<crate::UiInputSeat>()
                .map_or(nara_input::InputSeatId::PRIMARY, |seat| seat.0);
            let multiple = world.get_resource::<crate::UiInputSeats>();
            window_ime(
                &mut surfaces,
                window.id,
                Some(stamp),
                window.resolution.scale_factor as f32,
                current,
                menus,
                (single, multiple),
            )
        } else {
            for surface in surfaces
                .values_mut()
                .filter(|s| s.ime_client.is_some_and(|(_, _, id)| id == current))
            {
                surface.ime_client = None;
                surface.document.inner.observation.ime = Default::default();
            }
            None
        };
        set_ime(world, window.id, ime.unwrap_or_default());
        // The screen hook runs first. The world hook settles the cursor once its views are published.
        let has_pointer_surface = surfaces.values().any(|surface| match surface.mode {
            UiSurfaceMode::ScreenOverlay { .. } => surface
                .presented
                .is_some_and(|present| present.window == window.id),
            UiSurfaceMode::WorldSpace3d { .. } => {
                matches!(self.kind, OverlayKind::Screen)
                    || surface.world_presented.contains_key(&window.id)
            }
            UiSurfaceMode::Offscreen(_) => false,
        });
        if !has_pointer_surface {
            clear_cursor(world, window.id);
        }
        Ok(())
    }

    fn on_image_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.retire_unused_pass_states(Some(frame.target().logical_id()));
        if matches!(self.kind, OverlayKind::World) || cfg!(feature = "ui-inspect") {
            self.publish(frame);
        }
        if matches!(self.kind, OverlayKind::Screen)
            && let Some(hud) = world.get_resource::<ProjectedWorldHud>()
        {
            hud.present(frame.target().logical_id(), hud.capture(frame));
        }
    }

    fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let target = RenderTarget::Image(image);
        self.retire_target_pass_states(target);
        self.recorded.retain(|record| {
            record.target != target || stamp.is_some_and(|stamp| record.stamp != stamp)
        });
        #[cfg(feature = "ui-inspect")]
        for surface in self.surfaces.borrow_mut().values_mut() {
            surface.retire_inspection(target, stamp);
        }
        if matches!(self.kind, OverlayKind::Screen)
            && let Some(hud) = world.get_resource::<ProjectedWorldHud>()
        {
            hud.retire(target, stamp);
        }
        if matches!(self.kind, OverlayKind::World) {
            for surface in self.surfaces.borrow_mut().values_mut() {
                if stamp.is_none_or(|stamp| {
                    surface
                        .world_images
                        .get(&image)
                        .is_some_and(|entry| entry.stamp == stamp)
                }) {
                    surface.world_images.remove(&image);
                }
            }
        }
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        let target = RenderTarget::Window(window);
        self.retire_target_pass_states(target);
        self.recorded.retain(|record| record.target != target);
        self.pending.retain(|(target, _), _| *target != window);
        self.pending_hud.retain(|(target, _), _| *target != window);
        #[cfg(feature = "ui-inspect")]
        for surface in self.surfaces.borrow_mut().values_mut() {
            surface.retire_inspection(target, None);
        }
        if matches!(self.kind, OverlayKind::Screen)
            && let Some(hud) = world.get_resource::<ProjectedWorldHud>()
        {
            hud.retire(target, None);
        }
        for surface in self
            .surfaces
            .borrow_mut()
            .values_mut()
            .filter(|surface| self.kind.owns(surface.mode))
        {
            let editor = surface
                .ime_client
                .map(|(_, _, client)| client)
                .filter(|&c| surface.owns_world_ime(window, c));
            if let Some(client) = editor
                && let Some((_, mut ime, _)) = world
                    .query::<(&Window, &mut WindowImeState, &WindowImeClient)>()
                    .iter_mut(world)
                    .find(|(w, ime, c)| w.id == window && ime.enabled && **c == client && w.focused)
            {
                surface.clear_world_target_views(target);
                ime.candidate_rect = None;
                surface.document.inner.observation.ime.candidate_valid = false;
            } else {
                surface.retire_world_window(window);
            }
            if surface
                .presented
                .is_some_and(|previous| previous.window == window)
            {
                surface
                    .document
                    .inner
                    .observation
                    .presentation
                    .geometry_valid = false;
                surface.presented = None;
                surface.screen_receipt = None;
            }
        }
        match self.kind {
            OverlayKind::World => PresentedDepthPanels::clear(world, window),
            OverlayKind::Screen => clear_cursor(world, window),
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        self.recorded.clear();
        #[cfg(feature = "ui-inspect")]
        for surface in self
            .surfaces
            .borrow_mut()
            .values_mut()
            .filter(|s| self.kind.owns(s.mode))
        {
            surface.inspected_frame = None;
        }
        self.pending.clear();
        self.pending_hud.clear();
        if matches!(self.kind, OverlayKind::Screen)
            && let Some(hud) = world.get_resource::<ProjectedWorldHud>()
        {
            hud.clear_presentations();
        }
        for window in std::mem::take(&mut self.windows) {
            let current = world
                .query::<(&Window, &WindowImeClient)>()
                .iter(world)
                .find(|(w, _)| w.id == window)
                .map(|(_, c)| *c)
                .unwrap_or_default();
            let mut cleared_window_ime = false;
            {
                let mut surfaces = self.surfaces.borrow_mut();
                for surface in surfaces.values_mut().filter(|s| self.kind.owns(s.mode)) {
                    let owns_current = current != WindowImeClient::default()
                        && surface.ime_client.is_some_and(|(_, _, c)| c == current);
                    let associated = owns_current
                        || surface.screen_owner == Some(window)
                        || surface
                            .route_owner
                            .is_some_and(|(owner, _)| owner == window)
                        || surface.presented.is_some_and(|p| p.window == window)
                        || surface.world_presented.contains_key(&window)
                        || surface
                            .world_focus
                            .is_some_and(|(owner, _)| owner == window);
                    if associated {
                        cleared_window_ime |= owns_current;
                        surface.ime_client = None;
                        surface.document.inner.observation.ime = Default::default();
                    }
                    if matches!(self.kind, OverlayKind::World) {
                        surface.retire_world_window(window);
                    }
                }
            }
            self.on_surface_invalidated(world, window);
            if matches!(self.kind, OverlayKind::Screen) {
                for surface in self.surfaces.borrow_mut().values_mut() {
                    if surface.screen_owner == Some(window) {
                        surface.screen_owner = None;
                    }
                }
                set_ime(world, window, Default::default());
            } else if cleared_window_ime {
                set_ime(world, window, Default::default());
            }
        }
        if matches!(self.kind, OverlayKind::World) {
            for surface in self.surfaces.borrow_mut().values_mut() {
                surface.world_images.clear();
            }
        }
    }
}
