use nara_render_core::{RenderFramePacket, RenderImage2d, gpu::RenderViewPass};

use super::*;

#[test]
fn cached_query_matches_new_archetypes_and_switches_worlds() {
    #[derive(nara_ecs::Component)]
    struct Value(u32);
    #[derive(nara_ecs::Component)]
    struct Marker;

    let mut query = CachedQuery::<&Value>::default();
    let mut first = World::new();
    assert!(query.iter(&first).next().is_none());
    first.spawn(Value(3));
    assert_eq!(
        query.iter(&first).map(|value| value.0).collect::<Vec<_>>(),
        [3]
    );
    first.spawn((Value(5), Marker));
    let mut values: Vec<_> = query.iter(&first).map(|value| value.0).collect();
    values.sort_unstable();
    assert_eq!(values, [3, 5]);

    let mut second = World::new();
    second.spawn(Marker);
    assert!(query.iter(&second).next().is_none());
    second.spawn(Value(8));
    assert_eq!(
        query.iter(&second).map(|value| value.0).collect::<Vec<_>>(),
        [8]
    );
    assert_eq!(query.iter(&first).count(), 2);
}

#[test]
fn image_capture_cache_restores_targets_in_dependency_order() {
    use nara_core::{Color, Mat4};
    use nara_ecs::Entity;
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket, RenderTarget, RenderViewId,
        build_image_render_frame_packet,
    };

    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::new(0, 0, extent.width, extent.height).unwrap();
    let frame = || {
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let id = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            id,
            Entity::PLACEHOLDER,
            RenderTarget::Image(image.image()),
            viewport,
            crate::Projection3d::default()
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap(),
            0,
            Some(Color::BLACK),
        ));
        let frame = build_image_render_frame_packet(generation, 1, &views, image)
            .unwrap()
            .unwrap();
        (frame, id)
    };

    let (consumer, consumer_id) = frame();
    let (producer, producer_id) = frame();
    let mut cache = TargetCaptures::default();
    let mut scene = Scene::default();
    let mut draws = ViewDraws::default();
    let world = World::new();
    for frame in [&consumer, &producer] {
        assert!(!cache.select(frame, false, &mut scene.target, &mut draws));
        scene.capture(&world, frame, false, &LodViews::default());
        draws.prepare(&scene, frame, None);
    }
    for (frame, id) in [(producer, producer_id), (consumer.clone(), consumer_id)] {
        assert!(cache.select(&frame, false, &mut scene.target, &mut draws));
        assert_eq!(scene.view_order, [id]);
        assert!(draws.view(id).is_ok());
    }
    assert!(!cache.select(&consumer, true, &mut scene.target, &mut draws));
    cache.clear();
    assert!(!cache.select(&consumer, false, &mut scene.target, &mut draws));
}

#[test]
fn viewport_must_be_nonempty_and_fit_its_attachment() {
    let extent = Extent2d {
        width: 128,
        height: 64,
    };
    assert!(validate_viewport(ViewportRect::new(32, 16, 96, 48).unwrap(), extent).is_ok());

    for (x, y, width, height) in [
        (0, 0, 0, 1),
        (0, 0, 1, 0),
        (32, 16, 97, 48),
        (32, 16, 96, 49),
        (u32::MAX, 0, 2, 1),
        (0, u32::MAX, 1, 2),
    ] {
        let viewport = ViewportRect {
            physical_x: x,
            physical_y: y,
            physical_width: width,
            physical_height: height,
        };
        assert!(matches!(
            validate_viewport(viewport, extent),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
    }
}

#[test]
fn prepare_extracts_ecs_state_for_both_feature_stages() {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    use nara_core::{Color, Mat4};
    use nara_ecs::Resource;
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, build_image_render_frame_packet,
    };

    use crate::{Camera3d, Projection3d};

    #[derive(Resource)]
    struct CounterResource(u32);

    struct ExtractingFeature {
        observed: Arc<AtomicU32>,
        multiplier: u32,
    }

    impl RenderFeature3d for ExtractingFeature {
        fn extract(&mut self, world: &World, _frame: &RenderFramePacket) {
            if let Some(counter) = world.get_resource::<CounterResource>() {
                self.observed
                    .store(counter.0 * self.multiplier, Ordering::SeqCst);
            }
        }

        fn record(
            &mut self,
            _view: &RenderFeature3dView<'_>,
            _pass: &mut wgpu::RenderPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let after_opaque = Arc::new(AtomicU32::new(0));
    let after_transparent = Arc::new(AtomicU32::new(0));

    let mut pass = Gpu3dPass::default();
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        ExtractingFeature {
            observed: Arc::clone(&after_opaque),
            multiplier: 3,
        },
    );
    pass.register_feature(
        RenderFeature3dStage::AfterTransparent,
        ExtractingFeature {
            observed: Arc::clone(&after_transparent),
            multiplier: 7,
        },
    );

    let mut world = World::new();
    world.insert_resource(CounterResource(6));
    let camera = world.spawn(Camera3d::default()).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::new(0, 0, extent.width, extent.height).unwrap();
    let mut extracted = ExtractedViews::default();
    extracted.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::Image(image.image()),
        viewport,
        Projection3d::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: None,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap();

    pass.prepare(&world, &frame);
    assert_eq!(after_opaque.load(Ordering::SeqCst), 18);
    assert_eq!(after_transparent.load(Ordering::SeqCst), 42);
}
