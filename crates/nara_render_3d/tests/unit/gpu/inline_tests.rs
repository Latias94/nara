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
    for frame in [&consumer, &producer] {
        let (index, reused) = pass.target_captures.capture_index(frame, false);
        assert!(!reused);
        pass.select_capture(index);
        pass.scene
            .capture(&world, frame, false, &LodViews::default());
        pass.draws.prepare(&pass.scene, frame, None, 0.0);
    }
    for (frame, id) in [(producer, producer_id), (consumer.clone(), consumer_id)] {
        assert!(pass.target_captures.capture_index(&frame, false).1);
        pass.begin_target(frame.target());
        assert_eq!(pass.scene.view_order, [id]);
        assert!(pass.draws.view(id).is_ok());
    }
    assert!(!pass.target_captures.capture_index(&consumer, true).1);
    pass.target_captures.clear();
    assert!(!pass.target_captures.capture_index(&consumer, false).1);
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

    use crate::{Camera, CameraProjection};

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
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap();

    pass.begin_frame(&world, &[&frame]);
    pass.extract(&world, &frame, &|_, _| false);
    assert_eq!(after_opaque.load(Ordering::SeqCst), 18);
    assert_eq!(after_transparent.load(Ordering::SeqCst), 42);
}

#[test]
fn zero_mesh_effect_lighting_is_frozen_per_target_in_either_order() {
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
    use nara_scene::spatial::Frustum;
    use nara_scene::spatial::{GlobalTransform, Transform};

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

    struct Effects(RenderTarget);
    impl RenderEffects3d for Effects {
        fn inspect_lighting_demand(&self, _: &World, target: RenderTarget) -> bool {
            target == self.0
        }
        fn needs_scene_lighting_for_target(&self, target: RenderTarget) -> bool {
            target == self.0
        }
        fn needs_scene_lighting(&self) -> bool {
            panic!("global demand must never be queried")
        }
        fn begin_frame(&mut self, _: u64, _: &[&RenderFramePacket]) {}
        fn abort_frame(&mut self) {}
        fn clear_caches(&mut self) {}
        fn extract(
            &mut self,
            _: &World,
            _: RenderTarget,
            _: RenderLayers,
            _: &dyn Fn(Entity, RenderLayers, Option<nara_core::BoundingSphere>) -> bool,
            _: &mut dyn Iterator<Item = (RenderLayers, Frustum)>,
        ) {
        }
        fn select_target(&mut self, _: RenderTarget) {}
        fn has_decals(&self, _: &ViewVisibility, _: &Frustum) -> bool {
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
    for with_caster in [false, true] {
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
            let mut pass = Gpu3dPass {
                effects: Some(Box::new(Effects(b.target().logical_id()))),
                ..Default::default()
            };
            pass.begin_frame_extraction(&world, &frames, true);
            for frame in frames {
                let mut reads = Vec::new();
                pass.inspect_image_reads(&world, frame, &|_, _| false, &mut |read| {
                    reads.push(read)
                })
                .unwrap();
                let lit = frame.target().logical_id() == b.target().logical_id();
                assert_eq!(
                    reads,
                    if with_caster && lit {
                        vec![rtt]
                    } else {
                        vec![]
                    }
                );
            }
            pass.begin_frame(&world, &frames);
            for frame in frames {
                pass.extract(&world, frame, &|_, _| false);
            }
            for (frame, id, lit) in [(&a, aid, false), (&b, bid, true)] {
                pass.begin_target(frame.target());
                assert!(!pass.draws.shadow_image_reads_changed);
                if !with_caster {
                    assert!(pass.scene.instances.draws.is_empty());
                }
                assert_eq!(pass.draws.effect_lighting, lit);
                assert_eq!(pass.draws.view(id).unwrap().needs_lighting(), lit);
            }
        }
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
