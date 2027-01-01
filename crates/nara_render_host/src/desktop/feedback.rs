use super::*;
use nara_ecs::{Query, Res, ResMut};
use nara_render_core::{
    CameraCanvasInputs, PixelArtPreset2d, WorldCanvas, gpu::SubmissionFeedback,
};
use nara_render_settings::{
    DynamicResolutionController, HostDynamicResolutionPolicy, ResolutionTimingSource,
};

#[derive(Clone, Copy, Debug, Resource, Default)]
pub struct DesktopGpuHealth {
    pub frames_in_flight: u32,
    pub frame_limit: u32,
    pub drs_scale: Option<f32>,
    pub timing_source: ResolutionTimingSource,
}
#[derive(Default, Resource)]
pub(super) struct Resolution {
    controller: DynamicResolutionController,
    source: ResolutionTimingSource,
    applied: Option<Applied>,
    last_presented_canvas: Option<WorldCanvas>,
    last_extracted_canvas: Option<Extent2d>,
    config: HostDynamicResolutionPolicy,
    declaration: Option<nara_ecs::Entity>,
}
#[derive(Clone, Copy, PartialEq)]
struct Applied {
    window: WindowId,
    native: Extent2d,
    canvas: Option<Extent2d>,
    scale: f32,
}
fn preset(extent: Extent2d) -> PixelArtPreset2d {
    PixelArtPreset2d::new([extent.width, extent.height].into())
        .with_integer_scaling(false)
        .with_pixel_snap(false)
        .with_nearest_sampling(false)
}
impl Resolution {
    fn withdraw(&mut self, inputs: &mut CameraCanvasInputs) {
        // Standalone view producers may leave our previous declaration in place.
        if let Some(owner) = self.declaration.take()
            && let Some(previous) = self.applied
            && let Some(size) = previous.canvas
            && let Some(index) = inputs.declarations.iter().rposition(|entry| {
                *entry == (owner, RenderTarget::Window(previous.window), preset(size))
            })
        {
            inputs.declarations.remove(index);
        }
    }
    pub(super) fn retire(world: &mut World) {
        if let Some(mut state) = world.remove_resource::<Self>()
            && let Some(mut inputs) = world.get_resource_mut::<CameraCanvasInputs>()
        {
            state.withdraw(&mut inputs);
        }
        world.init_resource::<Self>();
    }
    pub(super) fn reset_timing(&mut self) {
        self.controller.reset_timing();
        self.source = ResolutionTimingSource::Unavailable;
    }
    fn apply(&mut self, window: WindowId, native: Extent2d) -> Option<PixelArtPreset2d> {
        let scale = self.controller.current_scale();
        let canvas = if scale < 1. {
            let (width, height) = self.controller.scaled_extent(native.width, native.height);
            Extent2d::new(width, height)
        } else {
            None
        };
        self.last_extracted_canvas = canvas;
        self.applied = Some(Applied {
            window,
            native,
            canvas,
            scale,
        });
        canvas.map(preset)
    }
    fn record(&mut self, applied: Applied, feedback: SubmissionFeedback) {
        if self.applied != Some(applied) || self.controller.current_scale() != applied.scale {
            return;
        }
        if let SubmissionFeedback::Ready(source, time) = feedback
            && !time.is_zero()
        {
            if source != self.source {
                self.controller.reset_timing();
                self.source = source;
            }
            self.controller
                .record_gpu_frame_ms(&self.config.0, time.as_secs_f32() * 1000.);
        }
    }
}
fn automatic_canvas(canvas: WorldCanvas) -> bool {
    let Some(explicit) = WorldCanvas::from_pixel_art(preset(canvas.extent())) else {
        return false;
    };
    canvas.scale() == explicit.scale()
        && canvas.sampling() == explicit.sampling()
        && canvas.bar_color() == explicit.bar_color()
        && canvas != explicit
}
fn fullscreen(views: &[nara_render_core::ExtractedView], id: WindowId, raster: Extent2d) -> bool {
    views.iter().all(|view| {
        view.target.window_id(Some(id)) != Some(id)
            || (view.viewport.physical_x == 0
                && view.viewport.physical_y == 0
                && view.viewport.extent() == raster)
    })
}
/// Use the previous frozen raster to exclude sub-viewports. Only the shared
/// resolver creates automatic canvases. An identical explicit canvas compares
/// unequal because the automatic flag participates in WorldCanvas equality.
pub(super) fn collect(
    policy: Option<Res<HostDynamicResolutionPolicy>>,
    mut state: ResMut<Resolution>,
    primary: Option<Res<PrimaryWindowId>>,
    windows: Query<(nara_ecs::Entity, &Window)>,
    canvas: Option<Res<WorldCanvas>>,
    views: Option<Res<ExtractedViews>>,
    mut inputs: ResMut<CameraCanvasInputs>,
) {
    state.withdraw(&mut inputs);
    let Some(policy) = policy.filter(|p| p.0.enabled) else {
        *state = Resolution::default();
        return;
    };
    state.applied = None;
    let extracted = state.last_extracted_canvas.take();
    let Ok((entity, window)) = windows.single() else {
        return;
    };
    if primary.as_deref().map_or(WindowId::PRIMARY, |p| p.0) != window.id
        || window.resolution.is_zero_sized()
        || inputs.failed
        || !inputs.declarations.is_empty()
    {
        return;
    }
    let native = Extent2d {
        width: window.resolution.physical_width,
        height: window.resolution.physical_height,
    };
    // WorldCanvas follows presentation, while the frozen views can already
    // be one extraction ahead. Validate the two rasters independently.
    let presented = state.last_presented_canvas;
    let owned = |c: WorldCanvas| {
        Some(c) == presented || (Some(c.extent()) == extracted && automatic_canvas(c))
    };
    if canvas.as_deref().is_some_and(|c| !owned(*c)) {
        return;
    }
    if let Some(views) = views {
        let frozen = views.world_canvas();
        if frozen.is_some_and(|c| !owned(c))
            || !fullscreen(
                views.as_slice(),
                window.id,
                frozen.map_or(native, WorldCanvas::extent),
            )
        {
            return;
        }
    }
    state.config = *policy;
    if let Some(preset) = state.apply(window.id, native) {
        state.declaration = Some(entity);
        inputs
            .declarations
            .push((entity, RenderTarget::Window(window.id), preset));
    }
}

#[derive(Clone, Copy)]
struct Extraction {
    applied: Applied,
    identity: (RuntimeGeneration, u64),
    overrides: u64,
}
#[derive(Default)]
pub(super) struct Feedback {
    frames: [Option<GpuSubmission>; 3],
    extracted: Option<Extraction>,
    samples: [Option<(GpuSubmission, Extraction)>; 8],
    last: Option<(nara_render_core::gpu::SubmissionTicket, WindowId, u64)>,
}
impl Feedback {
    fn depth(&self) -> u32 {
        self.frames.iter().flatten().count() as u32
    }
    pub fn full(&self, limit: u32) -> bool {
        self.depth() >= limit
    }
    pub fn submitted(&mut self, ticket: &GpuSubmission) {
        if self
            .frames
            .iter()
            .flatten()
            .any(|s| s.ticket() == ticket.ticket())
        {
            return;
        }
        if let Some(slot) = self.frames.iter_mut().find(|s| s.is_none()) {
            *slot = Some(ticket.clone());
        }
    }
    // One draw may be away on the pipeline worker. Capture its settings before
    // handoff, independently of the next ECS extraction and of retry redraws.
    pub fn extract(&mut self, world: &mut World, frame: &RenderFrame, fresh: bool) {
        self.extracted = None;
        if !fresh {
            return;
        }
        let Some(mut resolution) = world.get_resource_mut::<Resolution>() else {
            return;
        };
        let Some(applied) = resolution.applied else {
            self.suspend();
            return;
        };
        let Some(packet) = frame.packet(RenderTarget::Window(applied.window)) else {
            return;
        };
        if packet
            .captured_time()
            .is_some_and(|time| time.real().delta >= Duration::from_millis(100))
        {
            resolution.reset_timing();
            self.suspend();
            return;
        }
        // Host redraw numbering can advance without a new Extract clock.
        self.extracted = packet.runtime_frame_identity().map(|identity| Extraction {
            applied,
            identity,
            overrides: packet.override_generation(),
        });
    }
    pub fn presented(
        &mut self,
        world: &mut World,
        ticket: &GpuSubmission,
        packet: &RenderFramePacket,
        id: WindowId,
        extent: Extent2d,
    ) {
        let Some(extraction) = self.extracted else {
            return;
        };
        let applied = extraction.applied;
        if packet.runtime_frame_identity() != Some(extraction.identity)
            || packet.override_generation() != extraction.overrides
            || packet.views().is_empty()
            || applied.window != id
            || applied.native != extent
            || packet.world_canvas().map(|c| c.extent()) != applied.canvas
            || packet
                .world_canvas()
                .is_some_and(|c| !automatic_canvas(c.canvas()))
        {
            return;
        }
        if let Some(mut state) = world.get_resource_mut::<Resolution>() {
            state.last_presented_canvas = packet.world_canvas().map(|c| c.canvas());
        }
        if !fullscreen(packet.views(), id, applied.canvas.unwrap_or(extent)) {
            return;
        }
        let generation = extraction.identity.1;
        if !self.admit(ticket.ticket(), id, generation) {
            return;
        }
        self.queue_sample(ticket.clone(), extraction);
    }
    fn queue_sample(&mut self, ticket: GpuSubmission, extraction: Extraction) {
        let slot = self
            .samples
            .iter_mut()
            .min_by_key(|s| s.as_ref().map(|(t, _)| t.ticket().serial))
            .unwrap();
        *slot = Some((ticket, extraction));
    }
    fn admit(
        &mut self,
        ticket: nara_render_core::gpu::SubmissionTicket,
        id: WindowId,
        generation: u64,
    ) -> bool {
        if self.last.is_some_and(|(prior, w, g)| {
            prior.epoch != ticket.epoch
                || prior.serial >= ticket.serial
                || (w == id && g >= generation)
        }) {
            return false;
        }
        self.last = Some((ticket, id, generation));
        true
    }
    pub fn poll(&mut self, world: &mut World, renderer: &Renderer) -> bool {
        let before = self.depth();
        for slot in &mut self.frames {
            if slot
                .as_ref()
                .is_some_and(|t| t.status() != GpuWorkStatus::Pending)
            {
                *slot = None;
            }
        }
        if let Some(mut resolution) = world.get_resource_mut::<Resolution>() {
            for slot in &mut self.samples {
                if let Some((ticket, extraction)) = slot
                    && let feedback = renderer.submission_feedback(ticket)
                    && feedback != SubmissionFeedback::Pending
                {
                    resolution.record(extraction.applied, feedback);
                    *slot = None;
                }
            }
        }
        self.depth() < before
    }
    pub fn publish(&self, world: &mut World, worker_in_flight: bool) {
        let resolution = world.get_resource::<Resolution>();
        world.insert_resource(DesktopGpuHealth {
            frames_in_flight: self.depth() + u32::from(worker_in_flight),
            frame_limit: pacing(world).effective_limit(),
            drs_scale: resolution.and_then(|s| s.applied.map(|a| a.scale)),
            timing_source: resolution
                .filter(|s| s.applied.is_some())
                .map(|s| s.source)
                .unwrap_or_default(),
        });
    }
    pub fn suspend(&mut self) {
        self.extracted = None;
        self.samples = Default::default();
    }
}
pub(super) fn pacing(world: &World) -> nara_render_settings::FramePacingConfig {
    world.get_resource().copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::{
        DisplaySampling, DisplayScale,
        gpu::{DeviceLifecycle, SubmissionTicket},
    };
    use nara_render_settings::{DynamicResolutionConfig, FramePacingConfig};
    fn active() -> Resolution {
        Resolution {
            config: HostDynamicResolutionPolicy(DynamicResolutionConfig {
                enabled: true,
                ema_alpha: 1.,
                target_frame_time_ms: 20.,
                cooldown_frames: 0,
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    fn sample(s: &mut Resolution, ms: u64) {
        s.apply(WindowId::PRIMARY, Extent2d::new(1920, 1080).unwrap());
        s.record(
            s.applied.unwrap(),
            SubmissionFeedback::Ready(
                ResolutionTimingSource::GpuTimestamp,
                Duration::from_millis(ms),
            ),
        );
    }
    #[test]
    fn withdraw_preserves_interleaved_producers() {
        let mut s = active();
        sample(&mut s, 40);
        let owner = nara_ecs::Entity::PLACEHOLDER;
        let canvas = s
            .apply(WindowId::PRIMARY, Extent2d::new(1920, 1080).unwrap())
            .unwrap();
        s.declaration = Some(owner);
        let other = (
            owner,
            RenderTarget::PrimaryWindow,
            PixelArtPreset2d::default(),
        );
        let mut inputs = CameraCanvasInputs {
            declarations: vec![
                (owner, RenderTarget::Window(WindowId::PRIMARY), canvas),
                other,
            ],
            failed: false,
        };
        s.withdraw(&mut inputs);
        assert_eq!(inputs.declarations, [other]);
    }
    #[test]
    fn d01_disabled() {
        let mut s = Resolution::default();
        for _ in 0..100 {
            sample(&mut s, 40);
        }
        assert_eq!(s.controller.current_scale(), 1.);
        assert_eq!(s.controller.ema_frame_time_ms(), None);
    }
    #[test]
    fn d02_d03_threshold() {
        let mut s = active();
        sample(&mut s, 18);
        assert_eq!(s.controller.current_scale(), 1.);
        sample(&mut s, 19);
        assert_eq!(s.controller.current_scale(), 0.95);
    }
    #[test]
    fn d04_d05_limits() {
        let mut s = active();
        for _ in 0..30 {
            sample(&mut s, 35);
        }
        assert_eq!(s.controller.current_scale(), 0.5);
        for _ in 0..30 {
            sample(&mut s, 5);
        }
        assert_eq!(s.controller.current_scale(), 1.);
    }
    #[test]
    fn d06_d07_d08_ticket_gate() {
        let mut f = Feedback::default();
        let id = WindowId::PRIMARY;
        let mut ticket = SubmissionTicket {
            epoch: DeviceLifecycle::default().begin_request().unwrap(),
            serial: 1,
        };
        assert!(f.admit(ticket, id, 1));
        for i in 2..12 {
            assert!(!f.admit(ticket, id, i));
        }
        ticket.serial = 2;
        assert!(!f.admit(ticket, id, 1));
        assert!(f.admit(ticket, id, 2));
        ticket.epoch = DeviceLifecycle::default().begin_request().unwrap();
        assert!(!f.admit(ticket, id, 3));
    }
    #[test]
    fn d09_pending_and_failed() {
        let mut s = active();
        sample(&mut s, 17);
        let key = s.applied.unwrap();
        for feedback in [SubmissionFeedback::Pending, SubmissionFeedback::Unavailable] {
            s.record(key, feedback);
        }
        assert_eq!(s.controller.ema_frame_time_ms(), Some(17.));
    }
    #[test]
    fn d10_d11_switch_retains_scale() {
        let mut s = active();
        s.config.0.ema_alpha = 0.1;
        sample(&mut s, 40);
        s.apply(WindowId::PRIMARY, Extent2d::new(1920, 1080).unwrap());
        let key = s.applied.unwrap();
        s.record(
            key,
            SubmissionFeedback::Ready(
                ResolutionTimingSource::CompletionEstimate,
                Duration::from_millis(17),
            ),
        );
        assert_eq!(s.controller.current_scale(), 0.95);
        sample(&mut s, 4);
        assert_eq!(s.controller.ema_frame_time_ms(), Some(4.));
        assert!(s.controller.current_scale() > 0.95);
    }
    #[test]
    fn d12_d13_d20_canvas() {
        let mut s = active();
        let id = WindowId::PRIMARY;
        assert!(s.apply(id, Extent2d::new(1365, 768).unwrap()).is_none());
        s.config.0.step_down = 0.25;
        sample(&mut s, 35);
        let native = Extent2d::new(1920, 1080).unwrap();
        let c = WorldCanvas::from_pixel_art(s.apply(id, native).unwrap()).unwrap();
        assert_eq!(c.extent(), Extent2d::new(1440, 810).unwrap());
        assert_eq!(c.scale(), DisplayScale::Fit);
        assert_eq!(c.sampling(), DisplaySampling::Linear);
        let mapping = nara_render_core::WorldCanvasFrame::new(
            c,
            nara_window::WindowResolution::new(1920, 1080),
        )
        .unwrap()
        .mapping();
        assert_eq!(mapping.panel_to_target([960., 540.]), Some([720., 405.]));
        assert_eq!(s.applied.unwrap().native, native);
        let old = s.applied.unwrap();
        s.apply(id, Extent2d::new(1280, 720).unwrap());
        s.record(
            old,
            SubmissionFeedback::Ready(
                ResolutionTimingSource::GpuTimestamp,
                Duration::from_millis(45),
            ),
        );
        assert_eq!(s.controller.current_scale(), 0.75);
    }
    #[test]
    fn d14_conflicts_and_zero_extent() {
        use nara_ecs::bevy_ecs::system::RunSystemOnce;
        use nara_window::WindowResolution;
        let mut w = World::new();
        let mut s = active();
        sample(&mut s, 30);
        w.insert_resource(s.config);
        w.insert_resource(s);
        w.init_resource::<CameraCanvasInputs>();
        let id = w
            .spawn(Window::new("primary", WindowResolution::new(1920, 1080)))
            .id();
        w.run_system_once(collect).unwrap();
        assert_eq!(w.resource::<CameraCanvasInputs>().declarations.len(), 1);
        Resolution::retire(&mut w);
        assert!(w.resource::<CameraCanvasInputs>().declarations.is_empty());
        w.insert_resource(active());
        sample(&mut w.resource_mut::<Resolution>(), 30);
        w.insert_resource(WorldCanvas::new(320, 200).unwrap());
        w.run_system_once(collect).unwrap();
        assert!(w.resource::<CameraCanvasInputs>().declarations.is_empty());
        w.remove_resource::<WorldCanvas>();
        let second = w
            .spawn(Window::new("secondary", WindowResolution::default()))
            .id();
        w.run_system_once(collect).unwrap();
        assert!(w.resource::<Resolution>().applied.is_none());
        w.despawn(second);
        w.get_mut::<Window>(id).unwrap().resolution.physical_width = 0;
        w.run_system_once(collect).unwrap();
        assert!(w.resource::<Resolution>().applied.is_none());
    }
    #[test]
    fn d15_d16_d17_count_once_per_batch() {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
        let mut f = Feedback::default();
        for i in 1..=3 {
            assert!(!f.full(i));
            let ticket = gpu.submit([], &[]).unwrap();
            f.submitted(&ticket);
            f.submitted(&ticket);
            assert_eq!(f.depth(), i);
            assert!(f.full(i));
        }
        let r = Renderer::new(gpu.clone());
        gpu.retire().unwrap();
        assert!(f.poll(&mut World::new(), &r));
        assert_eq!(f.depth(), 0);
    }
    #[test]
    fn pipeline_tracks_extraction_ahead_of_presentation() {
        use nara_render_core::{
            ExtractedView, RenderPlugin, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
        };
        use nara_window::{WindowPlugin, WindowResolution};
        let mut app = App::new();
        app.add_plugins((
            WindowPlugin {
                primary_window: Some(Window::new("primary", WindowResolution::new(1920, 1080))),
            },
            RenderPlugin::default(),
            DesktopPresentationPlugin,
        ))
        .unwrap();
        app.insert_resource(active().config).unwrap();
        app.insert_resource(active()).unwrap();
        let mut runtime = RuntimeInstance::start(app).unwrap();
        let mut presented = None;
        for scale in [0.95, 0.90] {
            runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|w| {
                        let mut r = w.resource_mut::<Resolution>();
                        sample(&mut r, 35);
                        r.last_presented_canvas = presented;
                        if let Some(c) = presented {
                            w.insert_resource(c);
                        }
                    })
                })
                .unwrap();
            for _ in 0..2 {
                runtime.drive(Duration::from_millis(16)).unwrap();
                runtime
                    .with_driver_scope(|scope| {
                        scope.with_world_mut(|w| {
                            let applied = w.resource::<Resolution>().applied.unwrap();
                            assert!((applied.scale - scale).abs() < 0.001);
                            let mut views = w.resource_mut::<ExtractedViews>();
                            let canvas = views.world_canvas().unwrap();
                            assert_eq!(Some(canvas.extent()), applied.canvas);
                            presented = Some(canvas);
                            let viewport = ViewportRect::from_extent(canvas.extent()).unwrap();
                            views.push(ExtractedView {
                                view_layers: Default::default(),
                                id: RenderViewId::try_acquire().unwrap(),
                                camera_entity: nara_ecs::Entity::PLACEHOLDER,
                                target: RenderTarget::PrimaryWindow,
                                viewport,
                                mapping: ViewMapping2d::orthographic(
                                    nara_core::Mat3::IDENTITY,
                                    2.,
                                    viewport,
                                )
                                .unwrap()
                                .into(),
                                order: 0,
                                load: ViewLoadOp::Clear(nara_core::Color::BLACK),
                            });
                        })
                    })
                    .unwrap();
            }
        }
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|w| {
                    let canvas = presented.unwrap();
                    w.insert_resource(
                        WorldCanvas::from_pixel_art(preset(canvas.extent())).unwrap(),
                    );
                })
            })
            .unwrap();
        runtime.drive(Duration::from_millis(16)).unwrap();
        assert!(runtime.world().resource::<Resolution>().applied.is_none());
    }

    #[test]
    fn submitted_subviewport_does_not_enter_feedback() {
        use nara_render_core::{
            ExtractedView, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
        };
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
        let mut world = World::new();
        let window = Window::new("primary", nara_window::WindowResolution::new(1920, 1080));
        let native = Extent2d::new(1920, 1080).unwrap();
        let mut r = active();
        r.apply(window.id, native);
        world.insert_resource(r);
        for width in [960, 1920] {
            let viewport = ViewportRect::new(0, 0, width, 1080).unwrap();
            let mut views = ExtractedViews::default();
            views.push(ExtractedView {
                view_layers: Default::default(),
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: nara_ecs::Entity::PLACEHOLDER,
                target: RenderTarget::Window(window.id),
                viewport,
                mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2., viewport)
                    .unwrap()
                    .into(),
                order: 0,
                load: ViewLoadOp::Clear(nara_core::Color::BLACK),
            });
            world.insert_resource(views);
            let frame = crate::desktop::draw::capture_desktop_frame(
                &world,
                runtime.generation(),
                1,
                [&window],
                None,
            )
            .unwrap()
            .unwrap();
            let packet = frame.packet(RenderTarget::Window(window.id)).unwrap();
            let mut feedback = Feedback::default();
            feedback.extract(&mut world, &frame, true);
            feedback.presented(
                &mut world,
                &gpu.submit([], &[]).unwrap(),
                packet,
                window.id,
                native,
            );
            assert_eq!(
                feedback.samples.iter().flatten().count(),
                usize::from(width == 1920)
            );
        }
    }

    #[test]
    fn pending_sample_survives_reuse_and_worker_counts_until_reply() {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
        let mut f = Feedback::default();
        let mut world = World::new();
        f.publish(&mut world, true);
        assert_eq!(world.resource::<DesktopGpuHealth>().frames_in_flight, 1);
        let first = gpu.submit([], &[]).unwrap();
        f.submitted(&first);
        f.publish(&mut world, false);
        assert_eq!(world.resource::<DesktopGpuHealth>().frames_in_flight, 1);
        f.publish(&mut world, true);
        assert_eq!(world.resource::<DesktopGpuHealth>().frames_in_flight, 2);
        let mut r = active();
        sample(&mut r, 17);
        let e = Extraction {
            applied: r.applied.unwrap(),
            identity: (RuntimeInstance::start(App::new()).unwrap().generation(), 1),
            overrides: 0,
        };
        f.queue_sample(first.clone(), e);
        for _ in 0..10 {
            let next = gpu.submit([], &[]).unwrap();
            f.queue_sample(next.clone(), e);
            for slot in &mut f.samples {
                if slot
                    .as_ref()
                    .is_some_and(|(t, _)| t.ticket() == next.ticket())
                {
                    *slot = None;
                }
            }
            assert!(
                f.samples
                    .iter()
                    .flatten()
                    .any(|(t, _)| t.ticket() == first.ticket())
            );
        }
    }
    #[test]
    #[cfg(feature = "render-diagnostics")]
    fn health_tracks_applied_resolution_queue_pressure_and_real_loss_window() {
        use nara_render_core::gpu::RenderMemoryPressure;
        let mut world = World::new();
        let mut resolution = active();
        sample(&mut resolution, 35);
        resolution.apply(WindowId::PRIMARY, Extent2d::new(1920, 1080).unwrap());
        world.insert_resource(resolution);
        world.insert_resource(FramePacingConfig {
            max_frames_in_flight: 8,
        });
        world.insert_resource(RenderMemoryPressure(
            nara_core::MemoryPressureLevel::Critical,
        ));
        world.insert_resource(nara_window::PlatformServiceState {
            memory_pressure: nara_window::MemoryPressureLevel::Warning,
            ..Default::default()
        });
        Feedback::default().publish(&mut world, true);
        let mut history = crate::recovery::DeviceLossHistory::default();
        let now = Instant::now();
        for (n, state) in ["Healthy", "Healthy", "Degraded", "Open"]
            .into_iter()
            .enumerate()
        {
            if n > 0 {
                history.install(n as u64, now);
                history.lose(n as u64, now);
            }
            world.insert_resource(history.stats);
            crate::recovery::publish_health(
                &mut world,
                Some(RenderMemoryPressure(
                    nara_core::MemoryPressureLevel::Nominal,
                )),
            );
            let h = world.resource::<RenderDiagnostics>().health().unwrap();
            assert_eq!(h.gpu_breaker.value().unwrap().to_string(), state);
            assert_eq!(h.recent_device_losses.value(), Some(&(n as u32)));
            assert_eq!(
                h.device_recoveries.value(),
                Some(&history.stats.device_recoveries)
            );
            assert_eq!(h.device_losses.value(), Some(&(n as u64)));
            assert_eq!(h.frames_in_flight.value(), Some(&1));
            assert_eq!(h.frame_limit.value(), Some(&3));
            assert_eq!(h.drs_scale_bps.value(), Some(&9500));
            assert_eq!(
                h.drs_timing_source.value().unwrap().to_string(),
                "GPU timestamp"
            );
            assert_eq!(h.gpu_pressure.value().unwrap().to_string(), "Critical");
            assert_eq!(h.cpu_pressure.value().unwrap().to_string(), "Elevated");
            assert_eq!(h.io_rejected, Default::default());
            #[cfg(all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            ))]
            assert_eq!(
                h,
                &world.resource::<nara_dev_runtime::ObservedEngineHealth>().0
            );
        }
        world.insert_resource(nara_asset::AssetServer::new());
        crate::recovery::publish_health(&mut world, None);
        assert_eq!(
            world
                .resource::<RenderDiagnostics>()
                .health()
                .unwrap()
                .io_queued
                .value(),
            Some(&0)
        );
    }

    #[test]
    fn d18_d19_pacing_limits() {
        for (n, expected) in [(0, 1), (1, 1), (2, 2), (3, 3), (4, 3)] {
            assert_eq!(
                FramePacingConfig {
                    max_frames_in_flight: n
                }
                .effective_limit(),
                expected
            );
        }
    }
}
