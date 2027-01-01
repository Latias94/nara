use super::*;
use nara_app::{App, RuntimeGeneration};
#[cfg(feature = "3d")]
use nara_core::Vec3;
use nara_ecs::Entity;
use nara_render_frame::{ExtractedViews, RenderImageTargets};
#[cfg(feature = "3d")]
use nara_render_frame::{RenderFramePacket, RenderViewId};

#[test]
fn epochs_retire_without_growing_under_a_pinned_target() {
    let mut h = OriginHistory::default();
    let lease = h.lease();
    for i in 1..=10000 {
        h.advance(
            [i as f64; 3],
            [-1.; 3],
            std::iter::once((Entity::PLACEHOLDER, [-1.; 3])),
        );
    }
    assert_eq!(h.samples.len(), 2);
    assert!(h.samples.iter().all(|s| s.changes.is_empty()));
    assert!(h.since(lease.epoch(), [-10000.; 3]).is_ok());
    drop(lease);
    h.advance([10001.; 3], [-1.; 3], std::iter::empty());
    assert!(matches!(
        h.since(0, [0.; 3]),
        Err(PickUnavailable::RetiredOrigin)
    ));
}

#[test]
fn preinitialization_keeps_exact_origin_across_large_rebases() {
    use nara_scene::{
        FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
        spatial::{SpatialPlugin, Transform},
    };
    let mut app = App::new();
    app.init_resource::<OriginHistory>().unwrap();
    app.add_plugins((SpatialPlugin, nara_input::InputPlugin, crate::PickingPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset[0] = f64::from(0.1_f32);
    world.resource_mut::<FloatingOriginSettings3d>().grid_snap = 0.;
    let lease = world.resource::<OriginHistory>().lease();
    world.spawn((
        FloatingOrigin3d,
        Transform::from_xyz((1_u32 << 30) as f32, 0., 0.),
    ));
    app.step_fixed(std::time::Duration::from_millis(17))
        .unwrap();
    let history = app.world().resource::<OriginHistory>();
    assert_eq!(history.cursor(), 1);
    assert_eq!(history.samples[0].before, [f64::from(0.1_f32), 0., 0.]);
    assert!(history.require_epoch(lease.epoch()).is_ok());
}

#[cfg(feature = "3d")]
#[test]
fn independent_producers_with_the_same_index_cannot_reuse_a_retired_epoch() {
    use nara_core::{Mat4, Ray3d, Vec2};
    use nara_render_frame::{
        ExtractedView, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        ViewMapping3d, ViewportRect, build_image_render_frame_packet,
    };
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        nara_core::Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let view = RenderViewId::try_acquire().unwrap();
    let mut world = nara_ecs::World::new();
    let entity = world.spawn_empty().id();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        view,
        entity,
        nara_core::RenderLayerMask::DEFAULT,
        target,
        ViewportRect::from_extent(image.extent()).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    ));
    let packet = || {
        build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap()
    };
    let old = packet();
    let mid = packet().with_world_origin_offset([4096., 0., 0.]);
    let new = packet();
    let mut history = OriginHistory::default();
    history.bind_presentation(&old, &history.lease()).unwrap();
    history.advance(
        [4096., 0., 0.],
        [-4096., 0., 0.],
        std::iter::once((entity, [0.; 3])),
    );
    history.bind_presentation(&mid, &history.lease()).unwrap();
    world
        .entity_mut(entity)
        .insert(nara_scene::spatial::OriginExempt);
    history.advance([0.; 3], [4096., 0., 0.], std::iter::once((entity, [0.; 3])));
    history.bind_presentation(&new, &history.lease()).unwrap();
    let ray = |packet: &RenderFramePacket| nara_render_frame::PresentedRay3d {
        window: nara_window::WindowId::PRIMARY,
        target,
        view,
        camera: entity,
        presentation: packet.presentation_stamp(),
        frame_index: packet.frame_index(),
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    assert!(!history.is_live(0));
    assert!(matches!(
        history.for_packet(ray(&old), [0.; 3], [0.; 3]),
        Err(PickUnavailable::RetiredOrigin)
    ));
    assert!(history.for_packet(ray(&new), [0.; 3], [0.; 3]).is_ok());
}

#[cfg(feature = "2d")]
#[test]
fn runtime_receipts_bound_parallax_history_while_a_window_stays_frozen() {
    use nara_app::RealTime;
    use nara_render_frame::{
        WorldInputMapping2d, build_render_frame_packet_with_world_canvas,
        runtime_integration::publish_presented_world_frame,
    };
    let mut app = App::new();
    app.add_plugins((
        nara_scene::spatial::SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        crate::RayPick2dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let window = nara_window::Window::new("Frozen", nara_window::WindowResolution::new(100, 100));
    world.insert_resource(nara_window::PrimaryWindowId(window.id));
    world.spawn(window.clone());
    let camera = world
        .spawn((
            nara_render_2d::Camera::default(),
            nara_scene::spatial::Transform::IDENTITY,
        ))
        .id();
    app.update_display_boundary(false).unwrap();
    let world = app.world();
    let frame = world.resource::<RealTime>().frame;
    let views = world.resource::<ExtractedViews>();
    let packet = build_render_frame_packet_with_world_canvas(
        *world.resource::<RuntimeGeneration>(),
        frame,
        Some(window.id),
        [&window],
        views,
        views.world_canvas(),
    )
    .unwrap()
    .unwrap();
    let stamp = packet.presentation_stamp();
    let view = packet.views()[0].id;
    publish_presented_world_frame(
        app.world_mut().unwrap(),
        &packet,
        Some(WorldInputMapping2d::identity()),
    );
    drop(packet);
    for enabled in (0..96).map(|index| index % 2 == 0) {
        app.world_mut()
            .unwrap()
            .get_mut::<nara_render_2d::Camera>(camera)
            .unwrap()
            .flat_mut()
            .unwrap()
            .parallax = enabled;
        app.update_display_boundary(false).unwrap();
        let history = app.world().resource::<OriginHistory>();
        assert!(history.candidates.len() <= 3);
        assert!(
            history
                .window_origin(window.id, stamp, view)
                .unwrap()
                .2
                .parallax
        );
    }
}

#[cfg(feature = "2d")]
#[test]
fn active_rtt_commit_survives_failed_extraction_without_sprite3d() {
    use nara_app::RealTime;
    use nara_render_frame::{
        ImageTargetState, RenderImage2d, RenderImagePacket, build_image_render_frame_packet,
    };
    use nara_scene::{
        FloatingOrigin3d,
        spatial::{SpatialPlugin, Transform},
    };
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        crate::PickingPlugin,
    ))
    .unwrap();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        nara_core::Extent2d::new(64, 64).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.spawn((
        nara_render_2d::Camera {
            target,
            ..Default::default()
        },
        Transform::IDENTITY,
    ));
    let anchor = world.spawn(FloatingOrigin3d).id();
    let capture = |app: &mut App| {
        app.update_display_boundary(false).unwrap();
        let world = app.world();
        build_image_render_frame_packet(
            (*world.resource::<RuntimeGeneration>()).into(),
            world.resource::<RealTime>().frame,
            world.resource::<ExtractedViews>(),
            image,
        )
        .unwrap()
        .unwrap()
    };
    let old = capture(&mut app);
    let (stamp, view) = (old.presentation_stamp(), old.views()[0].id);
    assert!(old.finish_submission(app.world_mut().unwrap(), true));
    drop(old);
    for _ in 0..4 {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_xyz(4096., 0., 0.));
        app.step_fixed(std::time::Duration::from_millis(17))
            .unwrap();
        let failed = capture(&mut app);
        assert!(failed.finish_submission(app.world_mut().unwrap(), false));
        let history = app.world().resource::<OriginHistory>();
        assert!(history.require_epoch(0).is_ok());
        assert_eq!(
            history.capture(target, stamp, view).unwrap().lease.epoch(),
            0
        );
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .set_state(image.image(), ImageTargetState::Retained);
    app.advance_simulation_frame_boundary(false).unwrap();
    let history = app.world().resource::<OriginHistory>();
    assert_eq!(history.retained[&target].0, stamp);
    assert!(!history.displayed.contains_key(&target));
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .set_state(image.image(), ImageTargetState::Active);
    let abandoned = capture(&mut app);
    drop(abandoned);
    assert_eq!(
        app.world().resource::<OriginHistory>().displayed[&target].0,
        stamp
    );
    let mut replacement = capture(&mut app);
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    replacement.set_submission(
        7.try_into().unwrap(),
        nara_render_frame::frame::PresentationEpoch::new(Arc::downgrade(&signal)),
    );
    let receipt = replacement.presentation_stamp();
    let epoch = replacement
        .view_override::<PickOriginLease>(view)
        .unwrap()
        .epoch();
    assert!(epoch > 0);
    let world = app.world_mut().unwrap();
    assert!(replacement.finish_submission(world, true));
    world
        .resource_mut::<OriginHistory>()
        .bind_extracted_presentation(&replacement)
        .unwrap();
    drop(replacement);
    app.advance_simulation_frame_boundary(false).unwrap();
    let history = app.world().resource::<OriginHistory>();
    assert_eq!(history.validate(target, receipt, view, epoch), Ok(()));
    assert_eq!(
        history.validate(target, receipt.extracted(), view, epoch),
        Err(PickUnavailable::MissingPresentation)
    );
    assert_eq!(
        history.validate(target, stamp, view, 0),
        Err(PickUnavailable::MissingPresentation)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .set_state(image.image(), ImageTargetState::Dormant);
    app.advance_simulation_frame_boundary(false).unwrap();
    assert!(
        app.world()
            .resource::<OriginHistory>()
            .capture(target, stamp, view)
            .is_none()
    );
    assert_eq!(
        app.world()
            .resource::<OriginHistory>()
            .validate(target, receipt, view, epoch),
        Err(PickUnavailable::MissingPresentation)
    );
}

#[cfg(feature = "3d")]
#[test]
fn mesh_only_rtt_keeps_the_last_successful_origin_after_a_failed_submit() {
    use nara_core::{Mat4, Ray3d, Vec2};
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_frame::{
        AdditionalViews, ExtractedView, PresentedMeshes3d, PresentedRay3d, RenderImage2d,
        RenderImagePacket, TargetMeshes, ViewDimension, ViewMapping3d, ViewportRect,
        build_image_render_frame_packet,
    };
    use nara_scene::{
        FloatingOrigin3d,
        spatial::{SpatialPlugin, Transform},
    };
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        crate::RayPick3dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn_empty().id();
    let anchor = world.spawn(FloatingOrigin3d).id();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        nara_core::Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    let target = RenderTarget::Image(image.image());
    let view = RenderViewId::try_acquire().unwrap();
    world.resource_mut::<AdditionalViews>().extend(
        ViewDimension::ThreeD,
        [ExtractedView::from_camera(
            view,
            camera,
            nara_core::RenderLayerMask::DEFAULT,
            target,
            ViewportRect::from_extent(image.extent()).unwrap(),
            ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            0,
            Some(nara_core::Color::BLACK),
        )],
    );
    let capture = |app: &mut App| {
        app.update_display_boundary(false).unwrap();
        let world = app.world();
        build_image_render_frame_packet(
            (*world.resource::<RuntimeGeneration>()).into(),
            world.resource::<nara_app::RealTime>().frame,
            world.resource::<ExtractedViews>(),
            image,
        )
        .unwrap()
        .unwrap()
    };
    let mut packet = capture(&mut app);
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    packet.set_submission(
        3.try_into().unwrap(),
        nara_render_frame::frame::PresentationEpoch::new(Arc::downgrade(&signal)),
    );
    let presentation = packet.presentation_stamp();
    let world = app.world_mut().unwrap();
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(presentation, [0.; 3], [(view, Vec::new())].into(), || true),
    );
    assert!(packet.finish_submission(world, true));
    drop(packet);
    for _ in 0..3 {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_xyz(4096., 0., 0.));
        app.step_fixed(std::time::Duration::from_millis(17))
            .unwrap();
        let failed = capture(&mut app);
        assert!(failed.finish_submission(app.world_mut().unwrap(), false));
    }
    let ray = PresentedRay3d {
        window: nara_window::WindowId::PRIMARY,
        target,
        view,
        camera,
        presentation,
        frame_index: presentation.frame_index,
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    let world = app.world_mut().unwrap();
    assert!(world.resource::<OriginHistory>().cursor() >= 3);
    assert_eq!(
        world
            .resource::<OriginHistory>()
            .capture(target, presentation, view)
            .unwrap()
            .lease
            .epoch(),
        0
    );
    let hit = world
        .run_system_once(move |query: crate::RayPickQuery3d| {
            query.try_cast_presented(
                ray,
                crate::RayPick3d::default(),
                nara_render_data::RenderLayers::DEFAULT,
            )
        })
        .unwrap();
    assert_eq!(hit, Ok(None));
}

#[cfg(all(test, feature = "2d"))]
#[test]
fn picking_schedules_have_no_ambiguities_with_spatial_and_atmosphere() {
    use nara_app::CoreStage;
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};

    let mut app = App::new();
    app.add_plugins((
        nara_scene::spatial::SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        crate::PickingPlugin,
    ))
    .unwrap();
    nara_render_data::install_atmosphere(&mut app).unwrap();
    for stage in [
        CoreStage::FixedUpdate,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        app.set_schedule_build_settings(
            stage,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
    }
    app.update_display_boundary(false).unwrap();
}
