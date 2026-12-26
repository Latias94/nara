use nara_asset::Handle;
use nara_render_core::RenderImage2d;
use nara_render_core::runtime_integration::PresentedDepthPanels;

use super::*;
use crate::{ProjectedWorldHud, UiPresentation};

impl FretOverlay {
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
                    surface.presented = None;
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
                    surface.presented = Some(UiPresentation {
                        window,
                        frame_index: stamp.frame_index,
                        work: record.work,
                    });
                    if !world_overlay {
                        surface.screen_owner = Some(window);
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
        let ime = window_ime(
            &mut surfaces,
            window.id,
            Some(stamp),
            window.resolution.scale_factor as f32,
        );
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
            surface.retire_world_window(window);
            if surface
                .presented
                .is_some_and(|previous| previous.window == window)
            {
                surface.presented = None;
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
            self.on_surface_invalidated(world, window);
            if matches!(self.kind, OverlayKind::Screen) {
                for surface in self.surfaces.borrow_mut().values_mut() {
                    if surface.screen_owner == Some(window) {
                        surface.screen_owner = None;
                    }
                }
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
