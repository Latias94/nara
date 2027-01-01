use nara_ecs::World;
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderImage2d, ViewportRect, gpu::RenderViewPass,
};

use super::*;
use crate::RenderFeature3dStage;

#[test]
fn producer_retains_inflight_versions_without_publishing_aborted_samples() {
    use nara_render_core::{
        RenderFrameSourceGeneration, RenderTarget, RenderViewId,
        gpu::{
            DeviceLifecycle, HistoryHook, HistoryTransactions, HistoryVersionPoolConfig,
            SubmissionTicket, TemporalViewId,
        },
    };
    let epoch = DeviceLifecycle::default().begin_request().unwrap();
    let view = TemporalViewId {
        epoch,
        source: RenderFrameSourceGeneration::try_acquire().unwrap(),
        view_id: RenderViewId::try_acquire().unwrap(),
        target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        registration_generation: 1,
    };
    let config = HistoryVersionPoolConfig { max_in_flight: 2 };
    let mut tx = HistoryTransactions::new(epoch);
    let mut producer = history::Producer::default();
    let committed = tx.reserve(view, config, vec![]).unwrap();
    producer
        .stage_version(tx.handle(committed).unwrap(), 1)
        .unwrap();
    assert!(tx.record(committed));
    assert!(tx.submit(committed, SubmissionTicket { epoch, serial: 1 }));
    assert!(tx.commit(committed, &mut producer));
    assert!(tx.retire(committed, &mut producer));
    let parent = tx.reserve(view, config, vec![]).unwrap();
    let handle = tx.handle(parent).unwrap();
    assert_eq!(producer.parent(handle), Some(&1));
    producer.stage_version(handle, 2).unwrap();
    let child = tx.reserve(view, config, vec![]).unwrap();
    let next = tx.handle(child).unwrap();
    assert_eq!(producer.parent(next), Some(&2));
    producer.stage_version(next, 3).unwrap();
    assert!(tx.abort(parent, &mut producer));
    assert_eq!(producer.staged(view.view_id), None);
    assert_eq!(producer.submitted(view.view_id), Some(&1));
    producer.retire_views(&|v| v.target == view.target);
    assert!(tx.retire(child, &mut producer));
    assert_eq!(producer.parent(handle), Some(&1));
    assert!(tx.retire(parent, &mut producer));
    assert_eq!(producer.parent(handle), None);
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

include!("../../common/feature_frame.rs");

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
