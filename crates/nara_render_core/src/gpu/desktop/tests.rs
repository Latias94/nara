use nara_core::Mat3;
use nara_ecs::Entity;
use nara_window::{WindowPlugin, WindowResolution};

use crate::{
    ExtractedView, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, RenderTargetDependency, RenderViewId, ViewDimension, ViewLoadOp,
    ViewMapping2d, ViewportRect, WorldCanvas, view::AdditionalViews,
};

use super::*;

fn desktop_runtime(world_canvas: Option<WorldCanvas>, camera: bool) -> RuntimeInstance {
    let mut app = App::new();
    app.add_plugins((
        WindowPlugin {
            primary_window: Some(Window::new(
                "Desktop test",
                WindowResolution::new(1152, 768),
            )),
        },
        RenderPlugin { world_canvas },
        DesktopPresentationPlugin,
    ))
    .unwrap();
    if camera {
        let extent = world_canvas.map_or(Extent2d::new(1152, 768).unwrap(), WorldCanvas::extent);
        publish_view(
            app.world_mut().unwrap(),
            RenderTarget::PrimaryWindow,
            extent,
        );
    }
    RuntimeInstance::start(app).unwrap()
}

fn publish_view(world: &mut World, target: RenderTarget, extent: Extent2d) {
    let mut contributions = world.resource_mut::<AdditionalViews>();
    let mut frame = contributions.views(ViewDimension::TwoD).unwrap().to_vec();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    frame.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Load,
    });
    contributions
        .capture(ViewDimension::TwoD, |views| {
            *views = frame;
            Ok::<_, std::convert::Infallible>(())
        })
        .unwrap();
}

#[test]
fn capture_keeps_world_canvas_and_surface_at_distinct_extents() {
    let canvas = WorldCanvas::new(320, 180).unwrap();
    let mut runtime = desktop_runtime(Some(canvas), true);
    runtime.drive(Duration::from_millis(16)).unwrap();
    let world = runtime.world();
    let window = world
        .iter_entities()
        .find_map(|entity| entity.get::<Window>())
        .unwrap();
    let frame = capture_desktop_frame(world, runtime.generation(), 1, window, None)
        .unwrap()
        .unwrap();
    let [packet] = frame.packets() else {
        panic!("expected one window")
    };

    assert!(matches!(packet.target(), RenderFrameTarget::Window(target) if target.id == window.id));
    assert_eq!(packet.target().extent(), Extent2d::new(1152, 768).unwrap());
    assert_eq!(packet.world_canvas().unwrap().extent(), canvas.extent());
    assert_eq!(packet.views()[0].viewport.extent(), canvas.extent());
}

#[test]
fn camera_free_capture_uses_window_space_for_any_overlay() {
    struct Overlay;
    impl super::super::RenderPass for Overlay {
        fn execute(
            &mut self,
            _: &mut super::super::RenderPassContext<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    let mut runtime = desktop_runtime(None, false);
    runtime.drive(Duration::from_millis(16)).unwrap();
    let world = runtime.world();
    let window = world
        .iter_entities()
        .find_map(|entity| entity.get::<Window>())
        .unwrap();
    assert!(
        capture_desktop_frame(world, runtime.generation(), 1, window, None)
            .unwrap()
            .is_none()
    );
    let mut passes = RenderPassRegistry::default();
    passes
        .register_overlay(crate::graph::PassId("test.overlay"), Overlay)
        .unwrap();
    let frame = capture_desktop_frame(world, runtime.generation(), 1, window, Some(&passes))
        .unwrap()
        .unwrap();
    let [packet] = frame.packets() else {
        panic!("expected one window")
    };
    assert!(packet.views().is_empty());
    assert_eq!(packet.target().extent(), Extent2d::new(1152, 768).unwrap());
}

#[test]
fn desktop_capture_orders_registered_image_before_its_window_consumer() {
    let mut runtime = desktop_runtime(None, true);
    let image = RenderImage2d::allocate_handle().unwrap();
    let extent = Extent2d::new(48, 32).unwrap();
    let image_packet = RenderImagePacket::new(image, extent).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut targets = world.resource_mut::<RenderImageTargets>();
                targets.insert(image_packet);
                targets.add_dependency(RenderTargetDependency {
                    producer: image,
                    consumer: RenderTarget::PrimaryWindow,
                });
                publish_view(world, RenderTarget::Image(image), extent);
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let resized =
                    RenderImagePacket::new(image, Extent2d::new(24, 16).unwrap()).unwrap();
                world.resource_mut::<RenderImageTargets>().insert(resized);
            })
        })
        .unwrap();
    let world = runtime.world();
    let window = world
        .iter_entities()
        .find_map(|entity| entity.get::<Window>())
        .unwrap();
    let frame = capture_desktop_frame(world, runtime.generation(), 1, window, None)
        .unwrap()
        .unwrap();
    let [producer, consumer] = frame.packets() else {
        panic!("expected image and window")
    };
    assert_eq!(producer.target(), RenderFrameTarget::Image(image_packet));
    assert_eq!(producer.views()[0].viewport.extent(), extent);
    assert_eq!(consumer.image_inputs(), &[image]);
}

#[test]
fn maintenance_without_a_native_surface_cannot_publish_a_frame() {
    let mut runtime = desktop_runtime(None, true);
    let mut driver = DesktopPresentationDriver::default();
    let handles = BackendWindowHandles::default();
    runtime.drive(Duration::from_millis(16)).unwrap();

    let now = Instant::now();
    assert_eq!(
        driver.maintain(&mut runtime, &handles, now).unwrap(),
        Default::default()
    );
    assert_eq!(
        runtime.world().resource::<DesktopPresentation>().latest(),
        None
    );
    assert!(
        driver
            .retire(&mut runtime, &handles, &[WindowId::PRIMARY], now)
            .unwrap()
    );
}

#[test]
fn surface_retry_waits_through_earlier_callbacks_and_new_frames() {
    let mut runtime = desktop_runtime(None, true);
    let now = Instant::now();
    let retry_at = now + SURFACE_RETRY_INTERVAL;
    let mut driver = DesktopPresentationDriver {
        retry_at: Some(retry_at),
        pending_registration_error: Some("registration error from the retrying frame".into()),
        ..Default::default()
    };
    let handles = BackendWindowHandles::default();

    for check_at in [now, retry_at - Duration::from_millis(1)] {
        runtime.drive(Duration::from_millis(16)).unwrap();
        let progress = driver.maintain(&mut runtime, &handles, check_at).unwrap();
        assert_eq!(progress.next_wake, Some(retry_at));
        assert_eq!(driver.last_frame, None);
        assert!(driver.pending_registration_error.is_some());
    }
    let progress = driver.maintain(&mut runtime, &handles, retry_at).unwrap();
    assert_eq!(progress, Default::default());
    assert!(driver.last_frame.is_some());
    assert!(driver.retry_at.is_none());
    assert!(driver.pending_registration_error.is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn a_lost_device_reports_once_and_releases_the_renderer_on_close() {
    let mut runtime = desktop_runtime(None, true);
    let context = GpuContext::request(wgpu::Instance::default(), None).unwrap();
    context.device().destroy();
    let mut driver = DesktopPresentationDriver {
        renderer: Some(Renderer::new(context)),
        ..Default::default()
    };
    let handles = BackendWindowHandles::default();
    let now = Instant::now();

    let error = driver.maintain(&mut runtime, &handles, now).unwrap_err();
    assert!(error.to_string().contains("device was lost"));
    assert!(
        driver
            .retire(&mut runtime, &handles, &[WindowId::PRIMARY], now)
            .unwrap()
    );
    assert!(driver.renderer.is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn duplicate_late_registration_preserves_the_active_desktop_registry() {
    use crate::{
        gpu::{RenderPass, RenderPassContext},
        graph::PassId,
    };

    struct Overlay;
    impl RenderPass for Overlay {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let context = GpuContext::request(wgpu::Instance::default(), None).unwrap();
    let mut renderer = Renderer::new(context);
    let id = PassId("test.original");
    renderer.passes_mut().register_overlay(id, Overlay).unwrap();
    let mut driver = DesktopPresentationDriver {
        renderer: Some(renderer),
        ..Default::default()
    };
    let mut pending = RenderPassRegistry::default();
    pending.register_overlay(id, Overlay).unwrap();
    let mut world = World::new();
    world.insert_non_send(pending);
    driver.adopt_late_passes(&mut world);
    // A retry sees no pending registrations because the first attempt rejected the batch.
    driver.adopt_late_passes(&mut world);
    let error = driver.pending_registration_error.as_deref().unwrap();
    assert!(error.contains(id.0));
    assert_eq!(
        world.resource::<DesktopPresentation>().last_error(),
        Some(error)
    );
    assert!(world.get_non_send::<RenderPassRegistry>().is_none());
    assert!(
        driver
            .renderer
            .as_ref()
            .unwrap()
            .passes()
            .overlay_ids()
            .eq([id])
    );
}
