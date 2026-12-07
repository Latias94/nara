use nara_asset::Handle;
use nara_render_core::runtime_integration::PresentedDepthPanels;
use nara_render_core::{RenderImage2d, ViewLoadOp};

use super::*;
use crate::UiPresentation;

impl FretOverlay {
    fn publish(&mut self, frame: &RenderFramePacket) {
        let target = frame.target().logical_id();
        let stamp = frame.presentation_stamp();
        let window = target.window_id(None);
        let world_overlay = matches!(self.kind, OverlayKind::World);
        let mut surfaces = self.surfaces.borrow_mut();
        for surface in surfaces
            .values_mut()
            .filter(|surface| self.kind.owns(surface.mode))
        {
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

        // A later clear overwrites every earlier viewport on this attachment.
        let views = frame.views();
        let first_visible = views
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let visible_views = &views[first_visible..];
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
                && record.world.is_none_or(|view| {
                    record.world_input_revision == surface.world_input_revision
                        && view.layout_revision == surface.document.layout_revision()
                        && visible_views.contains(&view.view)
                })
            {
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
    fn on_window_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        self.retire_unused_pass_states(Some(frame.target().logical_id()));
        let RenderFrameTarget::Window(window) = frame.target() else {
            return;
        };
        let stamp = frame.presentation_stamp();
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
    }

    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let RenderFrameTarget::Window(window) = frame.target() else {
            return Ok(());
        };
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

    fn on_image_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        self.retire_unused_pass_states(Some(frame.target().logical_id()));
        if matches!(self.kind, OverlayKind::World) {
            self.publish(frame);
        }
    }

    fn on_image_invalidated(
        &mut self,
        _world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        self.retire_target_pass_states(RenderTarget::Image(image));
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
        self.retire_target_pass_states(RenderTarget::Window(window));
        self.pending.retain(|(target, _), _| *target != window);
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
        self.pending.clear();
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
            self.recorded.clear();
            for surface in self.surfaces.borrow_mut().values_mut() {
                surface.world_images.clear();
            }
        }
    }
}
