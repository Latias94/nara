use nara_app::RuntimeInstance;
use nara_ecs::Resource;
use nara_render_core::{
    RenderFrameTarget, RenderPresentationStamp, WorldInputMapping2d,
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
    revision: Option<u64>,
    entity: Option<nara_ecs::Entity>,
    generation: Option<nara_window::WindowGeneration>,
    active: bool,
    resume: u64,
    owner: nara_window::PresentationOwner,
}

impl WindowBacking {
    pub(super) fn refresh(
        &mut self,
        runtime: &mut RuntimeInstance,
        renderer: &mut Renderer,
    ) -> Result<(), OffscreenRunnerError> {
        if let Some(id) = self.observe(runtime)? {
            runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    renderer.passes_mut().on_surface_invalidated(world, id);
                    clear_presented_window_frame(world, id);
                    world.remove_resource::<OffscreenWindowPresentation>();
                })
            })?;
        }
        Ok(())
    }
    // Revisions survive intervening viewport updates even if extent A returns
    // before the GPU completes the original submission.
    fn observe(
        &mut self,
        runtime: &RuntimeInstance,
    ) -> Result<Option<nara_window::WindowId>, OffscreenRunnerError> {
        let mut invalidated = None;
        let mut windows = runtime
            .world()
            .iter_entities()
            .filter(|e| e.contains::<PrimaryWindow>() && e.contains::<Window>());
        let current = windows.next().filter(|_| windows.next().is_none());
        let entity = current.as_ref().map(|e| e.id());
        let window = current.and_then(|e| e.get::<Window>().cloned());
        let revision = window
            .as_ref()
            .and_then(|w| {
                runtime
                    .world()
                    .get_resource::<nara_window::WindowViewportRegistry>()?
                    .get(w.id)
            })
            .map(|m| m.geometry_revision);
        let active = !matches!(
            runtime.simulation_availability(),
            nara_app::SimulationAvailability::Suspended | nara_app::SimulationAvailability::Closing
        );
        let resume = runtime.resume_simulation_report().resume_serial;
        let replaced = self.entity != entity
            || self.window.as_ref().map(|w| w.id) != window.as_ref().map(|w| w.id);
        if replaced {
            self.generation = Some(
                nara_window::WindowGeneration::allocate()
                    .map_err(|_| WgpuRenderError::Capacity("logical window generation"))?,
            );
            self.entity = entity;
        }
        if replaced
            || self.revision != revision
            || self.resume != resume
            || self.active != active
            || self.window.as_ref().map(|w| w.resolution) != window.as_ref().map(|w| w.resolution)
        {
            self.owner.invalidate();
            self.active = active;
            self.resume = resume;
            self.revision = revision;
            self.geometry = self
                .geometry
                .checked_add(1)
                .ok_or(WgpuRenderError::Capacity("offscreen window geometry"))?;
            invalidated = self.window.as_ref().map(|w| w.id);
        }
        self.window = window;
        Ok(invalidated)
    }
    fn surface(&self, runtime: u64) -> Option<WindowSurfaceStamp> {
        let window = self.window.as_ref()?;
        (self.active && !window.resolution.is_zero_sized())
            .then(|| WindowSurfaceStamp::offscreen(window.id, runtime, self.geometry))
    }
    pub(super) fn acquire(
        &mut self,
        runtime: &RuntimeInstance,
        epoch: std::num::NonZeroU64,
    ) -> Result<nara_window::PresentationPermit, OffscreenRunnerError> {
        let surface = self
            .surface(runtime.generation().get())
            .ok_or(OffscreenRunnerError::WindowSuspended)?;
        self.owner
            .acquire(
                self.generation
                    .ok_or(OffscreenRunnerError::WindowSuspended)?,
                surface,
                epoch,
            )
            .map_err(|_| OffscreenRunnerError::WindowSuspended)
    }
    pub(super) fn discard(&mut self, permit: nara_window::PresentationPermit) {
        self.owner.discard(permit);
    }
    fn confirm(
        &mut self,
        runtime: u64,
        p: nara_window::PresentationPermit,
        epoch: std::num::NonZeroU64,
        stamp: WindowPresentationStamp,
    ) -> bool {
        let Some(surface) = self.surface(runtime) else {
            return false;
        };
        self.generation.is_some_and(|generation| {
            self.owner
                .consume(p, generation, surface, epoch, stamp)
                .is_ok()
        })
    }

    pub(super) fn commit(
        &mut self,
        runtime: &mut RuntimeInstance,
        renderer: &mut Renderer,
        frame: &super::OffscreenFrame,
        output: &RenderFrameOutput,
        valid: bool,
    ) -> Result<bool, OffscreenRunnerError> {
        self.refresh(runtime, renderer)?;
        let Some(packet) = frame
            .0
            .packets()
            .iter()
            .find(|packet| packet.presentation_window().is_some())
        else {
            return Ok(false);
        };
        let window = packet
            .presentation_window()
            .expect("window packet has geometry");
        let Some(permit) = frame.1 else {
            return Ok(false);
        };
        let Some(presented) = output.report.presented_packet(packet.target()) else {
            self.discard(permit);
            return Ok(false);
        };
        let RenderFrameTarget::Image(_) = presented.target() else {
            unreachable!("offscreen packet has an image backing")
        };
        let render = presented.presentation_stamp();
        let stamp = WindowPresentationStamp {
            surface: permit.surface(),
            gpu_epoch: output.report.ticket.ticket().epoch.nonzero(),
            frame_index: render.frame_index,
            presentation_sequence: permit.acquisition_serial().get(),
            external_texture_revision: None,
        };
        let context = renderer.context().clone();
        let confirmed = (|| {
            if !valid
                || output.report.ticket.status() != GpuWorkStatus::Complete
                || window.id != stamp.surface.window
            {
                return Ok(false);
            }
            let boundary = context.owner()?;
            context.check_device_health(&boundary)?;
            Ok::<_, WgpuRenderError>(self.confirm(
                runtime.generation().get(),
                permit,
                context.epoch().nonzero(),
                stamp,
            ))
        })();
        if !matches!(confirmed, Ok(true)) {
            self.discard(permit);
            renderer
                .passes_mut()
                .discard_window_submission(window.id, render);
            confirmed?;
            return Ok(false);
        }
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

#[test]
fn offscreen_submission_rejects_unobserved_a_b_a_and_resume() {
    use nara_window::{WindowPlugin, WindowResolution, WindowViewportMetrics, set_window_viewport};
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut backing = WindowBacking::default();
    backing.observe(&runtime).unwrap();
    let epoch = std::num::NonZeroU64::MIN;
    let generation = runtime.generation().get();
    let window = backing.window.clone().unwrap();
    let res = window.resolution;
    let stamp = |p: nara_window::PresentationPermit| WindowPresentationStamp {
        surface: p.surface(),
        gpu_epoch: epoch,
        frame_index: 1,
        presentation_sequence: p.acquisition_serial().get(),
        external_texture_revision: None,
    };
    for direct_event in [false, true] {
        let p = backing.acquire(&runtime, epoch).unwrap();
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    for resolution in [
                        WindowResolution::new(res.physical_width + 1, res.physical_height),
                        res,
                    ] {
                        if direct_event {
                            nara_window::apply_window_event(
                                world,
                                &nara_window::WindowEvent::Resized {
                                    window_id: window.id,
                                    resolution,
                                },
                            );
                        } else {
                            assert!(
                                set_window_viewport(
                                    world,
                                    window.id,
                                    WindowViewportMetrics::from_resolution(resolution, 0).unwrap()
                                )
                                .unwrap()
                            );
                        }
                    }
                })
            })
            .unwrap();
        assert_eq!(backing.observe(&runtime).unwrap(), Some(window.id));
        assert_eq!(backing.window.as_ref().unwrap().resolution, res);
        assert!(!backing.confirm(generation, p, epoch, stamp(p)));
    }
    let p = backing.acquire(&runtime, epoch).unwrap();
    runtime.suspend_simulation().unwrap();
    runtime
        .resume_simulation(std::time::Duration::from_secs(30))
        .unwrap();
    backing.observe(&runtime).unwrap();
    assert!(!backing.confirm(generation, p, epoch, stamp(p)));
    let fresh = backing.acquire(&runtime, epoch).unwrap();
    assert!(backing.confirm(generation, fresh, epoch, stamp(fresh)));
    assert!(!backing.confirm(generation, fresh, epoch, stamp(fresh)));
}
