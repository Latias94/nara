use nara_app::RuntimeInstance;
use nara_ecs::Resource;
use nara_render_core::{
    RenderFrame, RenderFrameTarget, RenderPresentationStamp, WorldInputMapping2d,
    gpu::{GpuWorkStatus, RenderFrameOutput, Renderer, WgpuRenderError},
    world_pointer::{clear_presented_window_frame, publish_presented_world_frame},
};
use nara_window::{
    PrimaryWindow, Window,
    backend::{WindowPresentationStamp, WindowSurfaceStamp},
};

use super::OffscreenRunnerError;

/// The most recent completed frame of a logical window backed by an offscreen image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct OffscreenWindowPresentation {
    pub window: WindowPresentationStamp,
    pub render: RenderPresentationStamp,
}

#[derive(Default)]
pub(super) struct WindowBacking {
    pub(super) window: Option<Window>,
    geometry: u64,
}

impl WindowBacking {
    pub(super) fn refresh(
        &mut self,
        runtime: &mut RuntimeInstance,
        renderer: &mut Renderer,
    ) -> Result<(), OffscreenRunnerError> {
        let window = runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world
                        .query_filtered::<&Window, nara_ecs::With<PrimaryWindow>>()
                        .single(world)
                        .ok()
                        .cloned()
                })
            })?
            .output;

        let geometry = |window: &Window| (window.id, window.resolution);
        if self.window.as_ref().map(geometry) != window.as_ref().map(geometry) {
            self.geometry = self
                .geometry
                .checked_add(1)
                .ok_or(WgpuRenderError::Capacity("offscreen window geometry"))?;
            if let Some(old) = &self.window {
                runtime.with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        renderer.passes_mut().on_surface_invalidated(world, old.id);
                        clear_presented_window_frame(world, old.id);
                        world.remove_resource::<OffscreenWindowPresentation>();
                    })
                })?;
            }
        }
        self.window = window;
        Ok(())
    }

    pub(super) fn commit(
        &mut self,
        runtime: &mut RuntimeInstance,
        renderer: &mut Renderer,
        frame: &RenderFrame,
        output: &RenderFrameOutput,
        valid: bool,
    ) -> Result<bool, OffscreenRunnerError> {
        self.refresh(runtime, renderer)?;
        let Some(packet) = frame
            .packets()
            .iter()
            .find(|packet| packet.presentation_window().is_some())
        else {
            return Ok(false);
        };
        let window = packet
            .presentation_window()
            .expect("window packet has geometry");
        let current = self.window.as_ref().is_some_and(|live| {
            live.id == window.id
                && !live.resolution.is_zero_sized()
                && live.resolution == window.resolution
        });
        let Some(presented) = output.report.presented_packet(packet.target()) else {
            return Ok(false);
        };
        if !current || !valid || output.report.ticket.status() != GpuWorkStatus::Complete {
            renderer
                .passes_mut()
                .discard_window_submission(window.id, presented.presentation_stamp());
            return Ok(false);
        }
        let RenderFrameTarget::Image(_) = presented.target() else {
            unreachable!("offscreen packet has an image backing")
        };
        let generation = runtime.generation().get();
        let render = presented.presentation_stamp();
        let stamp = WindowPresentationStamp {
            surface: WindowSurfaceStamp::offscreen(window.id, generation, self.geometry),
            gpu_epoch: output.report.ticket.ticket().epoch.nonzero(),
            frame_index: render.frame_index,
            presentation_sequence: render.frame_index,
            external_texture_revision: None,
        };
        let outcome = runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                renderer.passes_mut().on_presented(world, presented)?;
                publish_presented_world_frame(
                    world,
                    presented,
                    Some(WorldInputMapping2d::identity()),
                );
                world.insert_resource(OffscreenWindowPresentation {
                    window: stamp,
                    render,
                });
                Ok::<(), WgpuRenderError>(())
            })
        })?;
        outcome.output?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(true)
    }
}
