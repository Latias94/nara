use nara_ecs::World;
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderImage2d, ViewportRect, gpu::RenderViewPass,
};

use super::*;
use crate::RenderFeature3dStage;

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn compute_only_feature_never_prepares_draws_or_allocates_raster_scratch() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use nara_core::{Color, Mat4};
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket, RenderTarget, RenderViewId,
        build_image_render_frame_packet,
        gpu::{GpuContext, PooledTextureDescriptor, RenderInput, Renderer},
    };

    struct Count {
        flags: FeatureFlags,
        calls: Arc<[AtomicUsize; 4]>,
    }

    impl RenderFeature3d for Count {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: self.flags,
                ..crate::FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }

        fn scratch_texture(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
            self.calls[0].fetch_add(1, Ordering::Relaxed);
            Some(PooledTextureDescriptor::target(
                view.viewport.extent(),
                wgpu::TextureFormat::Rgba8Unorm,
            ))
        }

        fn compute(
            &mut self,
            _: &mut crate::RenderFeature3dPrepare<'_, '_>,
            _: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls[1].fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn prepare(
            &mut self,
            gpu: &mut crate::RenderFeature3dPrepare<'_, '_>,
            _: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls[2].fetch_add(1, Ordering::Relaxed);
            assert!(gpu.scratch_texture().is_some());
            Ok(())
        }

        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls[3].fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut pass = Gpu3dPass::default();
    let [compute, raster] =
        std::array::from_fn::<_, 2, _>(|_| Arc::new(std::array::from_fn(|_| AtomicUsize::new(0))));
    pass.register_feature(Count {
        flags: FeatureFlags::COMPUTE_ONLY | FeatureFlags::EARLY_COMPUTE,
        calls: compute.clone(),
    });
    pass.register_feature(Count {
        flags: FeatureFlags::empty(),
        calls: raster.clone(),
    });
    let mut renderer = Renderer::new(gpu);
    pass.register(renderer.passes_mut()).unwrap();
    let mut world = World::new();
    let camera = world.spawn(crate::Camera::pbr_3d()).id();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        crate::CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, frame);
    let _output = renderer.render_to_image(&world, &input).unwrap();
    renderer.poll_gpu().unwrap();
    renderer.check_errors().unwrap();
    let counts = |calls: &[AtomicUsize; 4]| {
        std::array::from_fn::<_, 4, _>(|i| calls[i].load(Ordering::Relaxed))
    };
    assert_eq!(counts(&compute), [0, 1, 0, 0]);
    let [scratch, compute, prepare, draw] = counts(&raster);
    assert!(scratch > 0);
    assert_eq!([compute, prepare, draw], [0, 1, 1]);
}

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
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            crate::CameraProjection::default()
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
    let mut pass = Gpu3dPass::default();
    let world = World::new();
    let (feed, feed_id) = frame();
    let frames = [&consumer, &producer, &feed];
    pass.begin_frame_extraction(&world, &frames, true);
    for frame in frames {
        pass.inspect_image_reads(&world, frame, &|_, _| false, &mut |_| {})
            .unwrap();
    }
    pass.begin_frame(&world, &frames);
    for frame in [&producer, &consumer.clone(), &feed] {
        pass.extract(&world, frame, &|_, label| {
            label == crate::Outline3d::MASK_LABEL && frame.target() == consumer.target()
        });
        assert!(
            pass.target_captures
                .active()
                .draws
                .inspected_image_reads
                .is_some()
        );
    }
    let mut selections = std::collections::HashMap::new();
    for (frame, id, revisit) in [
        (&producer, producer_id, false),
        (&consumer, consumer_id, false),
        (&feed, feed_id, false),
        (&producer, producer_id, true),
        (&consumer, consumer_id, true),
        (&feed, feed_id, true),
    ] {
        pass.begin_target(frame.target());
        for other in frames {
            assert_eq!(
                pass.target_captures.for_recording(other.target()).is_ok(),
                other.target() == frame.target()
            );
        }
        let capture = pass.target_captures.active_mut();
        assert_eq!(capture.scene.view_order, [id]);
        for other in [consumer_id, producer_id, feed_id] {
            assert_eq!(capture.draws.view(other).is_ok(), other == id);
        }
        assert_eq!(capture.selected, revisit);
        assert_eq!(
            capture.active_features_for_target,
            revisit && id == producer_id
        );
        let selection = std::sync::Arc::as_ptr(&capture.selection);
        if revisit {
            assert_eq!(selections[&id], selection);
        } else {
            assert!(!selections.values().any(|prior| *prior == selection));
            selections.insert(id, selection);
        }
        capture.active_features_for_target = id == producer_id;
        capture.selected = true;
    }
    pass.finish_unpresented_target(&producer, false);
    pass.begin_target(producer.target());
    assert!(pass.target_captures.current().is_none());
    assert!(!pass.requires_linear_scene());
    pass.begin_target(feed.target());
    assert!(pass.target_captures.active().selected);
    pass.extract(&world, &producer, &|_, _| false);
    assert!(!pass.target_captures.active().selected);
    assert_eq!(
        pass.target_captures.active().scene.view_order,
        [producer_id]
    );
    pass.target_captures.invalidate_pipelines();
    let retried = pass
        .target_captures
        .for_recording(producer.target())
        .unwrap();
    assert!(!retried.selected);
    pass.begin_target(feed.target());
    assert!(
        !pass
            .target_captures
            .for_recording(feed.target())
            .unwrap()
            .selected
    );
    pass.finish_frame_extraction(false);
    pass.begin_target(feed.target());
    assert!(pass.target_captures.current().is_none());
    pass.begin_frame_extraction(&world, &frames, true);
    pass.begin_frame(&world, &frames);
    pass.extract(&world, &consumer, &|_, _| false);
    assert!(!pass.target_captures.active().selected);
    assert!(
        pass.target_captures
            .active()
            .draws
            .inspected_image_reads
            .is_none()
    );
    pass.abort_frame();
    pass.begin_target(consumer.target());
    assert!(pass.target_captures.current().is_none());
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

    use nara_ecs::Resource;
    #[derive(Resource)]
    struct CounterResource(u32);

    struct ExtractingFeature {
        stage: RenderFeature3dStage,
        flags: FeatureFlags,
        observed: Arc<AtomicU32>,
        multiplier: u32,
    }

    impl RenderFeature3d for ExtractingFeature {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: self.flags,
                ..crate::FeatureDescriptor::new(self.stage)
            }
        }

        fn extract(&mut self, world: &World, _: &[&RenderFramePacket]) {
            if let Some(counter) = world.get_resource::<CounterResource>() {
                self.observed
                    .store(counter.0 * self.multiplier, Ordering::SeqCst);
            }
        }

        fn draw(
            &mut self,
            _pass: &mut wgpu::RenderPass<'_>,
            _board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let after_opaque = Arc::new(AtomicU32::new(0));
    let after_transparent = Arc::new(AtomicU32::new(0));

    let mut pass = Gpu3dPass::default();
    pass.register_feature(ExtractingFeature {
        stage: RenderFeature3dStage::AfterOpaque,
        flags: FeatureFlags::empty(),
        observed: Arc::clone(&after_opaque),
        multiplier: 3,
    });
    pass.register_feature(ExtractingFeature {
        stage: RenderFeature3dStage::AfterTransparent,
        flags: FeatureFlags::LATE_DRAW,
        observed: Arc::clone(&after_transparent),
        multiplier: 7,
    });
    pass.register_feature(ExtractingFeature {
        stage: RenderFeature3dStage::AfterTransparent,
        flags: FeatureFlags::empty(),
        observed: Arc::clone(&after_transparent),
        multiplier: 5,
    });

    let mut world = World::new();
    world.insert_resource(CounterResource(6));
    let frame = feature_frame(&mut world);
    pass.begin_frame(&world, &[&frame]);
    pass.extract(&world, &frame, &|_, _| false);
    assert_eq!(after_opaque.load(Ordering::SeqCst), 18);
    assert_eq!(after_transparent.load(Ordering::SeqCst), 42);
}

pub(super) fn feature_frame(world: &mut World) -> RenderFramePacket {
    use nara_core::{Color, Mat4};
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, build_image_render_frame_packet,
    };

    use crate::{Camera, CameraProjection};

    let camera = world.spawn(Camera::pbr_3d()).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::new(0, 0, extent.width, extent.height).unwrap();
    let mut extracted = ExtractedViews::default();
    extracted.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: None,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap()
}

#[test]
fn pre_visibility_settles_once_on_present_discard_and_abort() {
    use nara_render_core::gpu::RenderPresentationHook;
    use std::sync::{Arc, Mutex};
    #[derive(Debug, PartialEq)]
    enum Event {
        Begin,
        Extract,
        Finish(bool),
        Target(bool),
        Retire,
    }
    struct Producer(Arc<Mutex<Vec<Event>>>);
    impl RenderFeature3d for Producer {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
        fn begin_frame_extraction(&mut self, _: &World, _: &[&RenderFramePacket], _: bool) {
            self.0.lock().unwrap().push(Event::Begin);
        }
        fn extract(&mut self, _: &World, _: &[&RenderFramePacket]) {
            self.0.lock().unwrap().push(Event::Extract);
        }
        fn finish_frame_extraction(&mut self, submitted: bool) {
            self.0.lock().unwrap().push(Event::Finish(submitted));
        }
        fn finish_target(&mut self, _: &RenderFramePacket, submitted: bool) {
            self.0.lock().unwrap().push(Event::Target(submitted));
        }
        fn retire_targets(
            &mut self,
            _: &dyn Fn(RenderTarget, nara_render_core::RenderPresentationStamp) -> bool,
        ) {
            self.0.lock().unwrap().push(Event::Retire);
        }
    }
    let mut world = World::new();
    let frame = feature_frame(&mut world);
    let mut pass = Gpu3dPass::default();
    let events = Arc::new(Mutex::new(Vec::new()));
    pass.register_feature(Producer(events.clone()));
    for (present, submitted) in [(true, true), (false, true), (false, false)] {
        pass.begin_frame_extraction(&world, &[&frame], true);
        pass.begin_frame(&world, &[&frame]);
        if present {
            pass.finish_frame_extraction(true);
            pass.on_image_submitted(&world, &frame);
            pass.on_presented(&mut world, &frame).unwrap();
        } else {
            pass.finish_unpresented_target(&frame, submitted);
            if !submitted {
                pass.abort_frame();
            }
            pass.finish_frame_extraction(submitted);
        }
        let RenderTarget::Image(image) = frame.target().logical_id() else {
            unreachable!()
        };
        pass.on_image_invalidated(&world, image, None);
        let mut expected = vec![
            Event::Begin,
            Event::Extract,
            Event::Finish(submitted),
            Event::Target(submitted),
            Event::Retire,
        ];
        if !present {
            expected.swap(2, 3);
        }
        assert_eq!(std::mem::take(&mut *events.lock().unwrap()), expected);
    }
    pass.begin_frame_extraction(&world, &[&frame], true);
    pass.finish_frame_extraction(false);
    assert_eq!(
        *events.lock().unwrap(),
        [Event::Begin, Event::Finish(false)]
    );
}

#[test]
fn zero_mesh_effect_lighting_is_frozen_per_target_in_either_order() {
    check_effect_lighting(false, false);
    check_effect_lighting(false, true);
}

#[test]
fn effect_lighting_changes_finalize_probes_materials_and_gi_in_both_directions() {
    check_effect_lighting(true, false);
}

#[test]
fn changed_effect_shadow_reads_reject_uninspected_rtt_dependencies() {
    check_effect_lighting(true, true);
}

fn check_effect_lighting(flip: bool, with_caster: bool) {
    use crate::DecalFrustum3d;
    use crate::{
        DecalTargets3d, EffectView3d, RenderEffects3d, SortedTransparency3d, ViewVisibility,
    };
    use nara_core::{Color, Mat4, Vec2, Vec3};
    use nara_ecs::Entity;
    use nara_render_core::gpu::{GpuAllocationId, RenderPassContext, RenderTargetView};
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket, RenderTarget, RenderViewId,
        build_image_render_frame_packet,
    };
    use nara_render_data::RenderLayers;
    use nara_scene::spatial::{GlobalTransform, Transform};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    };

    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::new(0, 0, extent.width, extent.height).unwrap();
    let mut world = World::new();
    let mut frame = || {
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let id = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        let projection = crate::CameraProjection::Orthographic {
            zoom: 1.,
            height: 6.,
            near: 0.1,
            far: 60.,
        };
        let camera = world
            .spawn(crate::Camera {
                projection,
                target: RenderTarget::Image(image.image()),
                ..crate::Camera::pbr_3d()
            })
            .id();
        views.push(ExtractedView::from_camera(
            id,
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            projection.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            0,
            Some(Color::BLACK),
        ));
        let frame = build_image_render_frame_packet(generation, 1, &views, image)
            .unwrap()
            .unwrap();
        (frame, id)
    };

    struct Effects {
        clears: Arc<AtomicUsize>,
        lit: RenderTarget,
        flip: bool,
        extracts: Arc<AtomicUsize>,
        selected: Arc<AtomicUsize>,
    }
    struct LightingRevision(Arc<AtomicUsize>);
    impl RenderFeature3d for LightingRevision {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
        fn lighting_history_key(&self, _: &ExtractedView) -> Option<u64> {
            Some(self.0.load(Relaxed) as u64)
        }
    }
    impl RenderEffects3d for Effects {
        fn inspect_lighting_demand(&self, _: &World, target: RenderTarget) -> bool {
            (target == self.lit) ^ self.flip
        }
        fn needs_scene_lighting_for_target(&self, target: RenderTarget) -> bool {
            target == self.lit
        }
        fn needs_scene_lighting(&self) -> bool {
            panic!("global demand must never be queried")
        }
        fn begin_frame(&mut self, _: u64, _: &[&RenderFramePacket]) {}
        fn abort_frame(&mut self) {}
        fn clear_caches(&mut self) {
            self.clears.fetch_add(1, Relaxed);
        }
        fn extract(
            &mut self,
            _: &World,
            _: RenderTarget,
            _: RenderLayers,
            _: &dyn Fn(Entity, RenderLayers, Option<nara_core::BoundingSphere>) -> bool,
            _: &mut dyn Iterator<Item = (RenderLayers, DecalFrustum3d)>,
        ) {
            self.extracts.fetch_add(1, Relaxed);
        }
        fn select_target(&mut self, target: RenderTarget) {
            self.selected
                .store(1 + usize::from(target == self.lit), Relaxed);
        }
        fn has_decals(&self, _: &ViewVisibility, _: &DecalFrustum3d) -> bool {
            false
        }
        fn has_transparency(&self, _: &ViewVisibility) -> bool {
            true
        }
        fn record_decals(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: EffectView3d<'_>,
            _: DecalTargets3d<'_>,
        ) -> Result<(), WgpuRenderError> {
            unreachable!()
        }
        fn prepare_transparency(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: EffectView3d<'_>,
            _: RenderTargetView<'_>,
            _: RenderTargetView<'_>,
            _: Option<GpuAllocationId>,
        ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError> {
            unreachable!()
        }
    }
    let (a, aid) = frame();
    let (b, bid) = frame();
    let rtt = RenderImage2d::allocate_handle().unwrap();
    world.spawn((
        crate::ReflectionProbe3d::dynamic(Vec3::ONE, crate::ReflectionCapture3d::default()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
    ));
    world.spawn((crate::AreaLight3d::default(), GlobalTransform::IDENTITY));
    world.spawn(crate::AmbientCubeGrid3d {
        max: Vec3::NEG_ONE,
        ..Default::default()
    });
    if with_caster {
        // Outside both cameras, but inside the lit target's spot shadow.
        let transform = |p| GlobalTransform::from_transform(Transform::from_translation(p));
        world.spawn((
            crate::SpotLight {
                shadows_enabled: true,
                range: 12.,
                ..Default::default()
            },
            transform(Vec3::X * 5.),
        ));
        world.spawn((
            crate::Mesh3d::from_mesh(crate::geometry::quad(Vec2::ONE).unwrap()),
            transform(Vec3::new(5., 0., -4.)),
            crate::StandardMaterial::default()
                .transmission(0.7)
                .base_color_texture(nara_asset::TextureRef::render_target(rtt)),
        ));
    }
    for frames in [[&a, &b], [&b, &a]] {
        let extracts = Arc::new(AtomicUsize::new(0));
        let selected = Arc::new(AtomicUsize::new(0));
        let clears = Arc::new(AtomicUsize::new(0));
        let mut pass = Gpu3dPass {
            effects: Some(Box::new(Effects {
                clears: clears.clone(),
                lit: b.target().logical_id(),
                flip,
                extracts: extracts.clone(),
                selected: selected.clone(),
            })),
            ..Default::default()
        };
        pass.view_support.storage_compute = true;
        pass.register_feature(LightingRevision(selected));
        pass.begin_frame_extraction(&world, &frames, true);
        for frame in frames {
            let mut reads = Vec::new();
            pass.inspect_image_reads(&world, frame, &|_, _| false, &mut |read| reads.push(read))
                .unwrap();
            let lit = frame.target().logical_id() == b.target().logical_id();
            assert_eq!(
                reads,
                if with_caster && (lit ^ flip) {
                    vec![rtt]
                } else {
                    vec![]
                }
            );
        }
        pass.begin_frame(&world, &frames);
        for frame in frames {
            // Exercise both reused batches and a rebuild after outline admission changes.
            let rebuild = frames[0].target() == a.target() && flip && with_caster;
            pass.extract(&world, frame, &|_, label| {
                rebuild && label == crate::Outline3d::MASK_LABEL
            });
        }
        for (frame, id, lit) in [(&a, aid, false), (&b, bid, true)] {
            pass.begin_target(frame.target());
            assert_eq!(extracts.load(Relaxed), frames.len());
            assert_eq!(
                pass.target_captures
                    .active()
                    .draws
                    .shadow_image_reads_changed,
                flip && with_caster
            );
            if flip && with_caster {
                assert!(matches!(
                    pass.validate_shadow_image_reads(),
                    Err(WgpuRenderError::InvalidTarget(_))
                ));
                assert_eq!(
                    pass.target_captures
                        .active()
                        .draws
                        .inspected_image_reads
                        .as_ref()
                        .unwrap()
                        .contains(&rtt),
                    !lit
                );
            } else {
                pass.validate_shadow_image_reads().unwrap();
            }
            let view = &frame.views()[0];
            let settings = &pass.target_captures.active().scene.views[&id];
            assert_eq!(
                settings.lighting_cut,
                Some(scene::lighting_revision(
                    &world,
                    frame,
                    view,
                    settings.fog,
                    std::iter::once((
                        std::any::type_name::<LightingRevision>(),
                        1 + u64::from(lit)
                    ))
                ))
            );
            assert_eq!(
                pass.target_captures
                    .active()
                    .scene
                    .specialization(id, pass.target_captures.active().draws.view(id).unwrap())
                    .contains(PbrSpecialization::PROBES),
                lit
            );
            assert_eq!(
                pass.target_captures
                    .active()
                    .scene
                    .probe_specialization
                    .contains(PbrSpecialization::AREA_LIGHTS),
                lit
            );
            assert_eq!(
                pass.target_captures
                    .active()
                    .material_requests
                    .borrow()
                    .probe_specialization,
                pipeline::ResolvedLighting::new(
                    pass.specialization_policy,
                    pass.target_captures.active().scene.probe_specialization
                )
            );
            assert_eq!(
                pass.gi.pending[&id]
                    .issues
                    .contains(&gi_status::Gi3dIssue::InvalidAmbientCubeGrid),
                lit
            );
            if !with_caster {
                assert!(pass.scene.instances.draws.is_empty());
            }
            assert_eq!(
                pass.target_captures
                    .active()
                    .draws
                    .view(id)
                    .unwrap()
                    .effect_lighting,
                lit
            );
            assert_eq!(
                pass.target_captures
                    .active()
                    .draws
                    .view(id)
                    .unwrap()
                    .needs_lighting(),
                lit
            );
        }
        pass.reset_device_state();
        assert_eq!(clears.load(Relaxed), 1);
        pass.clear_caches();
        assert_eq!(clears.load(Relaxed), 2);
    }
}

#[test]
fn replay_source_changes_invalidate_the_pso_owner_fingerprint() {
    let pass = Gpu3dPass::default();
    let manifest = PsoManifest::default();
    let fingerprint = pass.pso_shader_fingerprint(&manifest);
    let sources = Gpu3dPass::replay_sources();
    for index in 0..sources.len() {
        let mut changed = sources;
        changed[index] = "// changed replay source";
        assert_ne!(
            pass.fingerprint_with_replays(&manifest, changed),
            fingerprint
        );
    }
}

#[test]
fn world_switch_forgets_submitted_motion_even_when_camera_ids_repeat() {
    let mut pass = Gpu3dPass::default();
    let mut world = World::new();
    let frame = feature_frame(&mut world);
    pass.begin_frame_extraction(&world, &[&frame], true);
    pass.begin_frame(&world, &[&frame]);
    pass.extract(&world, &frame, &|_, _| false);
    pass.motion.history.submitted_frame = Some(11);
    let mut next = World::new();
    let other = feature_frame(&mut next);
    assert_eq!(
        frame.views()[0].camera_entity,
        other.views()[0].camera_entity
    );
    pass.begin_frame_extraction(&next, &[&other], true);
    assert_eq!(pass.motion.history.submitted_frame, None);
}

#[test]
fn poisoned_planning_state_can_be_cleared_and_reused() {
    let mut plan = view_pass::PlanState::from(vec![1]);
    let failure = std::panic::catch_unwind(|| {
        let _guard = plan.borrow_mut();
        panic!("failed declaration");
    });
    assert!(failure.is_err());
    plan.get_mut().clear();
    plan.borrow_mut().push(2);
    assert_eq!(&*plan.borrow(), &[2]);
}
