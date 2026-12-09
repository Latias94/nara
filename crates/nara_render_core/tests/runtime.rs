#![cfg(feature = "runtime")]

use std::convert::Infallible;

use nara_app::{App, RealTime, RuntimeInstance};
use nara_core::{Color, Mat3, Mat4};
use nara_ecs::Entity;
use nara_window::{PrimaryWindowId, Window, WindowId};

use nara_render_core::{
    ClearColor, ExtractedView, ExtractedViews, MAX_VIEWS_PER_TARGET, RenderFramePacketError,
    RenderImage2d, RenderImagePacket, RenderImageTargets, RenderTarget, RenderViewId,
    ViewDimension, ViewLoadOp, ViewMapping2d, ViewMapping3d, ViewportRect, WorldCanvas,
    build_render_frame_packet, plugin, view::AdditionalViews,
};

#[test]
fn mixed_views_are_sorted_and_each_physical_target_is_initialized() {
    let canvas = WorldCanvas::new(320, 180).unwrap();
    let viewport = ViewportRect::from_extent(canvas.extent()).unwrap();
    let primary = WindowId::new(25);
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut app = App::new();
    app.add_plugins(plugin(Some(canvas))).unwrap();
    app.insert_resource(PrimaryWindowId(primary)).unwrap();
    app.insert_resource(ClearColor(Color::WHITE)).unwrap();
    let world = app.world_mut().unwrap();
    let camera_entity = world.spawn_empty().id();
    let image_target = RenderImagePacket::new(image, canvas.extent()).unwrap();
    world
        .resource_mut::<RenderImageTargets>()
        .insert(image_target);
    let window_2d = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Window(primary),
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 180.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Load,
    };
    let image_2d = ExtractedView {
        id: window_2d.id.subview(0),
        target: RenderTarget::Image(image),
        order: -1,
        ..window_2d
    };
    let window_3d = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        target: RenderTarget::PrimaryWindow,
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        ..window_2d
    };
    let explicit_clear = ExtractedView {
        id: window_2d.id.subview(1),
        order: 1,
        load: ViewLoadOp::Clear(Color::BLACK),
        ..window_2d
    };
    let mut contributions = world.resource_mut::<AdditionalViews>();
    contributions
        .capture(ViewDimension::TwoD, |views| {
            views.extend([window_2d, explicit_clear, image_2d]);
            Ok::<_, Infallible>(())
        })
        .unwrap();
    contributions
        .capture(ViewDimension::ThreeD, |views| {
            views.push(window_3d);
            Ok::<_, Infallible>(())
        })
        .unwrap();

    app.update().unwrap();
    let extracted = app.world().resource::<ExtractedViews>();
    assert_eq!(
        extracted.as_slice(),
        &[
            ExtractedView {
                load: ViewLoadOp::Clear(Color::WHITE),
                ..image_2d
            },
            ExtractedView {
                load: ViewLoadOp::Clear(Color::WHITE),
                ..window_3d
            },
            window_2d,
            explicit_clear,
        ]
    );
    assert_eq!(extracted.world_canvas(), Some(canvas));
    assert_eq!(extracted.image_targets().get(image), Some(image_target));
    assert_eq!(
        extracted.captured_time().unwrap().real(),
        *app.world().resource::<RealTime>()
    );

    let previous = extracted.clone();
    let mut contributions = app.world_mut().unwrap().resource_mut::<AdditionalViews>();
    assert_eq!(
        contributions.capture(ViewDimension::ThreeD, |views| {
            views.push(window_3d);
            Err(())
        }),
        Err(())
    );
    app.update().unwrap();
    assert_eq!(app.world().resource::<ExtractedViews>(), &previous);

    app.world_mut()
        .unwrap()
        .resource_mut::<AdditionalViews>()
        .capture(ViewDimension::ThreeD, |_| Ok::<_, Infallible>(()))
        .unwrap();
    app.update().unwrap();
    let extracted = app.world().resource::<ExtractedViews>();
    assert_eq!(extracted.len(), 3);
    assert_eq!(extracted.as_slice()[1].id, window_2d.id);
    assert_eq!(
        extracted.as_slice()[1].load,
        ViewLoadOp::Clear(Color::WHITE)
    );
}

#[test]
fn packet_rejects_invalid_view_lists() {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let window = Window::default();
    let viewport = ViewportRect::new(
        0,
        0,
        window.resolution.physical_width,
        window.resolution.physical_height,
    )
    .unwrap();
    let first = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 720.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let later = ExtractedView {
        id: first.id.subview(0),
        order: 1,
        ..first
    };
    let other_window = WindowId::new(2);
    let cases = [
        (
            vec![ExtractedView {
                load: ViewLoadOp::Load,
                ..first
            }],
            RenderFramePacketError::UninitializedTarget,
        ),
        (
            vec![first, later, first],
            RenderFramePacketError::DuplicateViewId { id: first.id },
        ),
        (vec![later, first], RenderFramePacketError::UnorderedViews),
        (
            vec![
                first,
                ExtractedView {
                    target: RenderTarget::Window(other_window),
                    ..later
                },
            ],
            RenderFramePacketError::MixedRenderTargets,
        ),
        (
            vec![ExtractedView {
                target: RenderTarget::Window(other_window),
                ..first
            }],
            RenderFramePacketError::TargetWindowMismatch {
                window_id: other_window,
            },
        ),
        (
            vec![ExtractedView {
                viewport: ViewportRect::new(1, 0, 1280, 720).unwrap(),
                ..first
            }],
            RenderFramePacketError::ViewportOutsideTarget,
        ),
        (
            vec![first; MAX_VIEWS_PER_TARGET + 1],
            RenderFramePacketError::TooManyViews {
                actual: MAX_VIEWS_PER_TARGET + 1,
                maximum: MAX_VIEWS_PER_TARGET,
            },
        ),
    ];
    for (manual, error) in cases {
        let mut views = ExtractedViews::default();
        for view in manual {
            views.push(view);
        }
        assert_eq!(
            build_render_frame_packet(runtime.generation(), 1, None, [&window], &views),
            Err(error)
        );
    }
    runtime.finish().unwrap();
}
