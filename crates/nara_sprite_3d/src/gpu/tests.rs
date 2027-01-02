use super::*;
use crate::{Sprite3dDirectionalSet, Sprite3dShadowPolicy, Sprite3dSlice};
use nara_core::{Mat4, Vec2};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    RenderLayerMask, RenderTarget, ViewportRect, build_image_render_frame_packet,
};
use nara_render_data::CameraProjection;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};
use nara_sprite_anim::TextureRegion;

#[test]
fn committed_motion_and_directional_picks_survive_inspection_rejection_and_rebase() {
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    let directions = Sprite3dDirectionalSet {
        slices: (0..4)
            .map(|i| {
                Sprite3dSlice::new(TextureRegion::new(
                    Vec2::new(i as f32 * 0.25, 0.),
                    Vec2::new(0.25, 1.),
                ))
            })
            .collect(),
        ..Default::default()
    };
    let sprite = crate::tests::sprite().with_pivot(Vec2::ZERO);
    let entity = world
        .spawn((
            sprite,
            directions,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut feature = Sprite3dFeature::default();
    let extent = Extent2d::new(128, 128).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = CameraProjection::Orthographic {
        zoom: 1.,
        height: 4.,
        near: 0.1,
        far: 20.,
    };
    let mut views = ExtractedViews::default();
    let ids = [
        RenderViewId::try_acquire().unwrap(),
        RenderViewId::try_acquire().unwrap(),
    ];
    for (i, id) in ids.into_iter().enumerate() {
        let pose = Mat4::from_rotation_y(i as f32 * std::f32::consts::PI)
            * Mat4::from_translation(Vec3::Z * 5.);
        views.push(ExtractedView::from_camera(
            id,
            world.spawn_empty().id(),
            RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            projection.view_mapping(pose, viewport).unwrap(),
            i as i32,
            (i == 0).then_some(nara_core::Color::BLACK),
        ));
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = |i| {
        build_image_render_frame_packet(generation, i, &views, image)
            .unwrap()
            .unwrap()
    };
    let first = packet(1);
    feature.inspect_demand(&world, &[&first]);
    assert!(feature.histories.is_empty());
    feature.extract_inspected(&world, &[&first]);
    feature.finish_target_publication(&first, true);
    let rejected = packet(2);
    world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(Transform::from_xyz(
            7., 0., 0.,
        )));
    feature.extract(&world, &[&rejected]);
    feature.finish_target_publication(&rejected, false);
    let rebased = packet(3).with_world_origin_offset([10000., 0., 0.]);
    world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(Transform::from_xyz(
            -10000., 0., 0.,
        )));
    feature.extract(&world, &[&rebased]);
    world.init_resource::<Sprite3dPickSnapshot>();
    let mut publish = nara_ecs::Schedule::default();
    publish.add_systems(publish_views);
    publish.run(&mut world);
    for (i, id) in ids.into_iter().enumerate() {
        let history = &feature.histories[&id];
        let origin = Vec3::X * (-10000.);
        assert_eq!(
            history
                .previous(entity, origin, false)
                .unwrap()
                .relative_center(Vec3::ZERO),
            Vec3::ZERO
        );
        assert!(history.previous(entity, origin, true).is_none());
        let quads = world
            .resource::<Sprite3dPickSnapshot>()
            .quads_for_view(Some(id));
        assert_eq!(quads[0].uv_min.x, i as f32 * 0.5);
        assert_eq!(quads[0].center, Vec3::ZERO);
    }
    world.despawn(entity);
    // Reuse is allocator-dependent. Construct the next incarnation of this exact slot.
    let replacement =
        Entity::from_index_and_generation(entity.index(), entity.generation().after_versions(1));
    assert_eq!(entity.index(), replacement.index());
    assert_ne!(entity, replacement);
    assert!(
        feature.histories[&ids[0]]
            .previous(replacement, Vec3::ZERO, false)
            .is_none()
    );
}

fn packet(camera: Entity, id: RenderViewId, image: RenderImagePacket) -> RenderFramePacket {
    let viewport = ViewportRect::from_extent(Extent2d::new(128, 128).unwrap()).unwrap();
    let mut views = ExtractedViews::default();
    let projection = CameraProjection::Orthographic {
        zoom: 1.,
        height: 4.,
        near: 0.1,
        far: 20.,
    };
    views.push(ExtractedView::from_camera(
        id,
        camera,
        RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        projection
            .view_mapping(Mat4::from_translation(Vec3::Z * 6.), viewport)
            .unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    ));
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap()
}
fn image_target() -> RenderImagePacket {
    RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(128, 128).unwrap(),
    )
    .unwrap()
}
#[test]
fn hidden_frame_commits_an_empty_sprite_version() {
    use nara_render_core::gpu::{
        DeviceLifecycle, HistoryTransactions, HistoryVersionPoolConfig, SubmissionTicket,
        TemporalViewId,
    };
    let epoch = DeviceLifecycle::default().begin_request().unwrap();
    let mut world = World::new();
    let entity = world
        .spawn((
            crate::tests::sprite(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    let key = TemporalViewId {
        epoch,
        view_id: id,
        source: frame.source_generation(),
        target: frame.temporal_target(),
        registration_generation: 0,
    };
    let mut versions = HistoryTransactions::new(epoch);
    let mut feature = Sprite3dFeature::default();
    for serial in 1..=3 {
        if serial == 2 {
            world.entity_mut(entity).insert(InheritedVisibility::HIDDEN);
        }
        if serial == 3 {
            world.entity_mut(entity).insert((
                InheritedVisibility::VISIBLE,
                GlobalTransform::from_transform(Transform::from_xyz(1., 0., 0.)),
            ));
        }
        feature.extract(&world, &[&frame]);
        assert_eq!(feature.is_active_for_view(&frame.views()[0]), serial != 2);
        let tx = versions
            .reserve(key, HistoryVersionPoolConfig { max_in_flight: 2 }, vec![])
            .unwrap();
        feature
            .stage_view_history(versions.handle(tx).unwrap())
            .unwrap();
        if serial == 3 {
            assert!(
                feature.histories[&id]
                    .previous(entity, Vec3::ZERO, false)
                    .is_none()
            );
        }
        assert!(versions.record(tx));
        assert!(versions.submit(tx, SubmissionTicket { epoch, serial }));
        assert!(versions.commit(tx, feature.history_hook().unwrap()));
        assert!(versions.retire(tx, feature.history_hook().unwrap()));
        feature.finish_target_publication(&frame, true);
    }
}

#[test]
fn empty_commits_failed_submissions_and_retained_images_keep_distinct_lifetimes() {
    use nara_render_3d::CameraEntityExclusions3d;
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    world.init_resource::<Sprite3dPickSnapshot>();
    let mut publish = nara_ecs::Schedule::default();
    publish.add_systems(publish_views);
    let entity = world
        .spawn((
            crate::tests::sprite(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let excluded = world.spawn(CameraEntityExclusions3d([entity].into())).id();
    let visible = world.spawn_empty().id();
    let [a, b] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let image = image_target();
    let first = packet(excluded, a, image_target());
    let second = packet(visible, b, image);
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&first, &second]);
    world
        .resource_mut::<Sprite3dPickSnapshot>()
        .set_fallback_quads(vec![feature.views[&b][0].quad.clone()]);
    feature.finish_target_publication(&first, true);
    feature.finish_target_publication(&second, true);
    publish.run(&mut world);
    let snapshot = world.resource::<Sprite3dPickSnapshot>();
    assert!(snapshot.has_committed_view(a));
    assert!(snapshot.quads_for_view(Some(a)).is_empty());
    assert_eq!(snapshot.quads_for_view(Some(b))[0].entity, entity);
    world
        .entity_mut(excluded)
        .remove::<CameraEntityExclusions3d>();
    feature.extract(&world, &[&first]);
    feature.finish_target_publication(&first, false);
    publish.run(&mut world);
    assert!(
        world
            .resource::<Sprite3dPickSnapshot>()
            .quads_for_view(Some(a))
            .is_empty()
    );
    let mut targets = RenderImageTargets::default();
    targets.insert(image);
    targets.retain_target(image.image());
    world.insert_resource(targets);
    feature
        .resources
        .slots
        .entry((b, Slot::Camera))
        .or_default();
    feature.begin_frame_extraction(&world, &[&first], true);
    feature.extract(&world, &[&first]);
    feature.finish_target_publication(&first, true);
    feature.finish_frame_extraction(true);
    feature.retire_targets(&|target, stamp| {
        target == second.temporal_target() && stamp == first.presentation_stamp()
    });
    publish.run(&mut world);
    assert!(feature.resources.slots.contains_key(&(b, Slot::Camera)));
    assert!(feature.histories.contains_key(&b));
    assert!(
        world
            .resource::<Sprite3dPickSnapshot>()
            .has_committed_view(b)
    );
    feature.retire_targets(&|target, stamp| {
        target == second.temporal_target() && stamp == second.presentation_stamp()
    });
    publish.run(&mut world);
    assert!(!feature.histories.contains_key(&b));
    assert!(!feature.resources.slots.contains_key(&(b, Slot::Camera)));
    assert!(
        !world
            .resource::<Sprite3dPickSnapshot>()
            .has_committed_view(b)
    );
    assert!(
        world
            .resource::<Sprite3dPickSnapshot>()
            .has_committed_view(a)
    );
    feature.clear_caches();
    publish.run(&mut world);
    assert!(
        !world
            .resource::<Sprite3dPickSnapshot>()
            .has_committed_view(a)
    );
}

#[test]
fn rebase_only_moves_regular_history_and_domain_changes_reject_motion() {
    let mut world = World::new();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    let [regular, exempt, switch] = std::array::from_fn(|_| {
        world
            .spawn((
                crate::tests::sprite(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id()
    });
    world
        .entity_mut(exempt)
        .insert(nara_scene::spatial::OriginExempt);
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&frame]);
    feature.finish_target_publication(&frame, true);
    world
        .entity_mut(switch)
        .insert(nara_scene::spatial::OriginExempt);
    let rebased = frame.with_world_origin_offset([5000., 0., 0.]);
    feature.extract(&world, &[&rebased]);
    let history = &feature.histories[&id];
    let previous = |entity| {
        history
            .previous(entity, Vec3::ZERO, false)
            .map(|p| p.relative_center(Vec3::ZERO).x)
    };
    assert_eq!(previous(regular), Some(-5000.));
    assert_eq!(previous(exempt), Some(0.));
    assert_eq!(previous(switch), None);
}

#[test]
fn foot_y_and_explicit_order_determine_the_last_draw_and_pick_key() {
    let mut world = World::new();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    let [low, high] = [-0.25, 0.25].map(|y| {
        world
            .spawn((
                crate::tests::sprite().with_sort_mode(crate::Sprite3dSortMode::FootY { bias: 0. }),
                GlobalTransform::from_transform(Transform::from_xyz(0., y, 0.)),
                InheritedVisibility::VISIBLE,
            ))
            .id()
    });
    let mut feature = Sprite3dFeature::default();
    for (order, winner) in [(0., low), (1., high)] {
        world.get_mut::<Sprite3d>(high).unwrap().sort_order = order;
        feature.extract(&world, &[&frame]);
        let items = &feature.views[&id];
        assert!(items[0].quad.sort_key < items[1].quad.sort_key);
        assert_eq!(items[1].quad.entity, winner);
        let ray = nara_core::Ray3d::new(Vec3::new(0., 0.5, 2.), Vec3::NEG_Z).unwrap();
        let hits = items.iter().map(|i| i.quad.intersect_ray(ray, 3.).unwrap());
        assert_eq!(
            hits.max_by(|a, b| a.sort_key.total_cmp(&b.sort_key))
                .unwrap()
                .entity,
            winner
        );
    }
}

#[test]
fn non_finite_authored_values_never_reach_instances_or_picks() {
    use crate::{Sprite3dFacingMode, Sprite3dOccludedSilhouette, Sprite3dSortMode};
    use nara_core::{Color, LinearRgb};
    let mut world = World::new();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let pair = Vec2::splat(bad);
        let c = Color::rgba(bad, bad, bad, bad);
        let sprite = crate::tests::sprite()
            .with_size(pair)
            .with_pivot(pair)
            .with_trim_offset(pair)
            .with_tint(c)
            .with_outline(c, bad)
            .with_flash_white(bad)
            .with_alpha_cutoff(bad)
            .with_normal_bend(bad)
            .with_wrap_diffuse(bad)
            .with_reactive_strength(bad)
            .with_rim(LinearRgb::splat(bad), bad)
            .with_sort_order(bad)
            .with_sort_mode(Sprite3dSortMode::FootY { bias: bad })
            .with_facing_mode(Sprite3dFacingMode::TiltedCylindrical {
                pitch_compensation: bad,
            })
            .with_shadow_policy(Sprite3dShadowPolicy::ShadowProxy {
                size: pair,
                y_offset: bad,
            })
            .with_occluded_silhouette(Sprite3dOccludedSilhouette {
                color: LinearRgb::splat(bad),
                strength: bad,
                min_depth_gap: bad,
                outline_width_texels: bad,
            });
        world.spawn((
            sprite,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&frame]);
    assert_eq!(feature.views[&id].len(), 3);
    for item in &feature.views[&id] {
        for light in [None, Some(Vec3::Z.extend(0.))] {
            let gpu = item.instance(Vec3::ZERO, None, light).unwrap();
            assert!(
                bytemuck::cast_slice::<_, f32>(std::slice::from_ref(&gpu))
                    .iter()
                    .all(|v| v.is_finite())
            );
        }
        let q = &item.quad;
        assert!(q.center.is_finite() && q.right_half.is_finite() && q.up_half.is_finite());
        assert!(q.uv_min.is_finite() && q.uv_max.is_finite());
        assert!(
            [
                q.alpha_cutoff,
                q.outline_alpha,
                q.outline_width_texels,
                q.sort_key
            ]
            .into_iter()
            .all(f32::is_finite)
        );
    }
}

#[test]
fn extracted_cards_use_local_mirrors_under_a_rotated_parent() {
    let mut world = World::new();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    let parent = Transform::from_rotation_y(2.4);
    let local = Transform::from_scale(Vec3::new(-1., 1., -1.));
    let global = GlobalTransform::from_affine(parent.affine() * local.affine());
    world.spawn((
        crate::tests::sprite().with_facing_mode(crate::Sprite3dFacingMode::Fixed),
        local,
        global,
        InheritedVisibility::VISIBLE,
    ));
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&frame]);
    let quad = &feature.views[&id][0].quad;
    assert!(quad.flip_x && !quad.flip_y);
    assert!(
        quad.right_half
            .abs_diff_eq(parent.rotation * Vec3::X * 0.5, 1e-5)
    );
    assert!(quad.up_half.abs_diff_eq(Vec3::Y * 0.5, 1e-5));
}

#[test]
fn previous_center_rounds_only_after_cross_origin_and_offset() {
    let mut h = History::default();
    let id = Entity::PLACEHOLDER;
    let pose = crate::geometry::Pose {
        anchor: Vec3::X * 2.,
        local_center_offset: Vec3::X * (f32::EPSILON * 0.25),
        right: Vec3::X,
        up: Vec3::Y,
    };
    let item = (id, (pose, false));
    h.stage(
        [f64::from(f32::EPSILON) * 0.5, 0., 0.],
        std::iter::once(item),
    );
    h.finish(true);
    h.stage([0.; 3], std::iter::once(item));
    assert_eq!(
        h.previous(id, Vec3::X, false)
            .unwrap()
            .relative_center(Vec3::ZERO)
            .x,
        1. + f32::EPSILON
    );
}

#[test]
fn sprite_features_stage_a_window_until_its_exact_receipt_arrives() {
    use nara_render_core::{
        RenderFrameBuilder, WorldInputMapping2d, runtime_integration::publish_presented_world_frame,
    };
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    world.init_resource::<Sprite3dPickSnapshot>();
    let mut sync = nara_ecs::Schedule::default();
    sync.add_systems(publish_views);
    let window = Default::default();
    let routes = [
        ViewPipelineId::RENDER_3D,
        ViewPipelineId::new("right"),
        ViewPipelineId::new("empty"),
    ];
    let first = world.spawn(routes[0]).id();
    let second = world.spawn(routes[1]).id();
    let [left, right] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let image = image_target();
    let mut views = ExtractedViews::default();
    for (camera, view) in [(first, left), (second, right)] {
        let capture = packet(camera, view, image);
        let mut view = capture.views()[0];
        view.target = RenderTarget::PrimaryWindow;
        if camera == second {
            view.load = nara_render_core::ViewLoadOp::Load;
            view.order = 1;
        }
        views.push(view);
    }
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = |index| {
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_window(&window, false);
        builder.primary_window(Some(window.id));
        builder.build().unwrap().packets()[0].clone()
    };
    world.spawn(window.clone());
    let entity = world
        .spawn((
            crate::tests::sprite(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let (a, b, c) = (frame(1), frame(2), frame(3));
    let mut pipelines = [
        Sprite3dFeature::default(),
        Sprite3dFeature::default(),
        Sprite3dFeature::default(),
    ];
    let submit =
        |pipelines: &mut [Sprite3dFeature; 3], world: &World, frame: &RenderFramePacket| {
            for (pipeline, route) in pipelines.iter_mut().zip(routes) {
                let filtered = frame.for_pipeline(world, route);
                pipeline.extract(world, &[&filtered]);
                pipeline.finish_target_publication(frame, true);
            }
        };
    let target = a.presentation_target();
    let table = world.resource::<CommittedPicks>().clone();
    submit(&mut pipelines, &world, &a);
    assert!(
        table
            .snapshot(target, left, a.presentation_stamp())
            .is_none()
    );
    publish_presented_world_frame(&mut world, &a, Some(WorldInputMapping2d::identity()));
    sync.run(&mut world);
    let picks = |stamp, id| table.snapshot(target, id, stamp).unwrap().quads()[0].entity;
    assert_eq!(picks(a.presentation_stamp(), left), entity);
    assert_eq!(picks(a.presentation_stamp(), right), entity);
    let dropped = frame(4);
    submit(&mut pipelines, &world, &dropped);
    pipelines[0].retire_targets(&|t, stamp| t == target && stamp == dropped.presentation_stamp());
    sync.run(&mut world);
    assert_eq!(picks(a.presentation_stamp(), left), entity);
    assert!(
        !table
            .stamps()
            .contains(&(target, dropped.presentation_stamp()))
    );
    submit(&mut pipelines, &world, &b);
    sync.run(&mut world);
    assert_eq!(picks(a.presentation_stamp(), right), entity);
    submit(&mut pipelines, &world, &c);
    publish_presented_world_frame(&mut world, &c, Some(WorldInputMapping2d::identity()));
    sync.run(&mut world);
    assert_eq!(picks(c.presentation_stamp(), left), entity);
    publish_presented_world_frame(&mut world, &b, Some(WorldInputMapping2d::identity()));
    sync.run(&mut world);
    assert_eq!(picks(b.presentation_stamp(), right), entity);
    assert!(
        table
            .snapshot(target, left, c.presentation_stamp())
            .is_none()
    );
}

pub(super) fn extracted_items(sprites: impl IntoIterator<Item = Sprite3d>) -> Vec<Item> {
    let mut world = World::new();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    for sprite in sprites {
        world.spawn((
            sprite,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&frame]);
    feature.views.remove(&id).unwrap()
}

#[test]
fn final_pose_validation_is_shared_by_camera_sun_and_local_shadows() {
    use Sprite3dShadowPolicy::{FaceLight, FollowTransform, ShadowProxy};
    let lights = [Vec3::Z.extend(0.), Vec3::new(2., 3., 1.).extend(1.)];
    let mut item = extracted_items([crate::tests::sprite()]).pop().unwrap();
    for (policy, casts) in [
        (Sprite3dShadowPolicy::None, false),
        (FollowTransform, true),
        (FaceLight, true),
        (
            ShadowProxy {
                size: Vec2::ONE,
                y_offset: -0.5,
            },
            true,
        ),
        (
            ShadowProxy {
                size: Vec2::new(1., f32::MAX),
                y_offset: f32::MAX,
            },
            false,
        ),
        (
            ShadowProxy {
                size: Vec2::splat(1e15),
                y_offset: 0.,
            },
            false,
        ),
        (
            ShadowProxy {
                size: Vec2::ZERO,
                y_offset: 0.,
            },
            false,
        ),
    ] {
        item.sprite.shadow_policy = policy;
        assert_eq!(item.shadow_bounds().is_some(), casts);
        assert!(item.instance(Vec3::ZERO, None, None).is_some());
        for light in lights {
            let instance = item.instance(Vec3::ZERO, None, Some(light));
            assert_eq!(instance.is_some(), casts, "{policy:?} {light:?}");
            if let Some(packed) = instance {
                assert!(
                    bytemuck::cast_slice::<_, f32>(&[packed])
                        .iter()
                        .all(|v| v.is_finite())
                );
            }
        }
    }
    let pose = item.pose;
    for axis in [Vec3::Y, Vec3::ZERO, Vec3::splat(f32::MAX), Vec3::X * 1e20] {
        item.pose.right = axis;
        assert!(item.instance(Vec3::ZERO, None, None).is_none());
    }
    item.pose = pose;
    item.pose.anchor = Vec3::X * f32::MAX;
    assert!(item.instance(Vec3::NEG_X * f32::MAX, None, None).is_none());
    item.pose = pose;
    item.sprite.rim_strength = f32::INFINITY;
    assert!(item.instance(Vec3::ZERO, None, None).is_none());
}

#[test]
fn cancelled_extractions_release_two_thousand_unowned_views_and_slots() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let image = image_target();
    let mut feature = Sprite3dFeature::default();
    let counts = |f: &Sprite3dFeature| {
        (
            f.histories.len(),
            f.views.len(),
            f.targets.len(),
            f.resources.slots.len(),
        )
    };
    let baseline = counts(&feature);
    for _ in 0..2000 {
        let id = RenderViewId::try_acquire().unwrap();
        let frame = packet(camera, id, image);
        feature.begin_frame_extraction(&world, &[&frame], true);
        feature.extract(&world, &[&frame]);
        for slot in [Slot::Camera, Slot::Cascade(0), Slot::Local(1)] {
            feature.resources.slots.entry((id, slot)).or_default();
        }
        assert_eq!(counts(&feature), (1, 1, 0, 3));
        feature.finish_frame_extraction(false);
        assert_eq!(counts(&feature), baseline);
    }
}

#[test]
fn submitted_but_unpublished_and_cancelled_frames_keep_the_last_commit() {
    use nara_render_core::gpu::RenderViewPass;
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    let camera = world.spawn_empty().id();
    let entity = world
        .spawn((
            crate::tests::sprite(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let id = RenderViewId::try_acquire().unwrap();
    let image = image_target();
    let first = packet(camera, id, image);
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&first]);
    feature
        .resources
        .slots
        .entry((id, Slot::Camera))
        .or_default();
    feature.clear_caches();
    assert!(feature.resources.slots.is_empty());
    assert_eq!(feature.views[&id].len(), 1);
    assert!(feature.histories.contains_key(&id));
    feature.finish_frame_extraction(true);
    feature.finish_target(&first, true);
    feature.finish_target_publication(&first, true);
    let queue = world.resource::<CommittedPicks>().clone();
    let committed = vec![(first.presentation_target(), first.presentation_stamp())];
    assert_eq!(queue.presentations(), committed);
    world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(Transform::from_xyz(
            7., 0., 0.,
        )));
    let failed = packet(camera, id, image);
    feature.extract(&world, &[&failed]);
    feature.finish_frame_extraction(true);
    feature.finish_target(&failed, true);
    feature.finish_target_publication(&failed, false);
    assert_eq!(feature.targets[&id].stamp, first.presentation_stamp());
    assert_eq!(queue.stamps(), committed);
    feature.extract(&world, &[&failed]);
    feature.finish_frame_extraction(false);
    feature.extract(&world, &[&failed]);
    assert_eq!(
        feature.histories[&id]
            .previous(entity, Vec3::ZERO, false)
            .unwrap()
            .anchor
            .x,
        0.
    );
    // Exercise the renderer's actual outcome dispatch with an admitted GPU submission.
    let mut pass = Gpu3dPass::default();
    pass.register_feature(feature);
    pass.begin_frame_extraction(&world, &[&failed], true);
    pass.begin_frame(&world, &[&failed]);
    pass.finish_unpresented_target(&failed, true);
    pass.finish_frame_extraction(true);
    assert_eq!(queue.stamps(), committed);
}

#[test]
fn window_discards_forward_exact_stamps_without_evicting_a_pending_receipt() {
    use nara_render_core::{
        RenderFrameBuilder, WorldInputMapping2d,
        gpu::{RenderPresentationHook, RenderViewPass},
        runtime_integration::publish_presented_world_frame,
    };
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    world.init_resource::<Sprite3dPickSnapshot>();
    let window = Default::default();
    let id = RenderViewId::try_acquire().unwrap();
    let mut view = packet(world.spawn_empty().id(), id, image_target()).views()[0];
    view.target = RenderTarget::PrimaryWindow;
    let mut views = ExtractedViews::default();
    views.push(view);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = |index| {
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_window(&window, false);
        builder.primary_window(Some(window.id));
        builder.build().unwrap().packets()[0].clone()
    };
    world.spawn(window.clone());
    let entity = world
        .spawn((
            crate::tests::sprite(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut pass = Gpu3dPass::default();
    install_sprite_3d_features(&mut pass);
    let queue = world.resource::<CommittedPicks>().clone();
    let first = frame(1);
    let target = first.presentation_target();
    for index in 1..=11 {
        let current = frame(index);
        pass.begin_frame_extraction(&world, &[&current], true);
        pass.begin_frame(&world, &[&current]);
        pass.finish_frame_extraction(true);
        pass.on_window_submitted(&world, &current);
        assert!(
            queue
                .stamps()
                .contains(&(target, current.presentation_stamp()))
        );
        if index > 1 {
            pass.on_window_discarded(window.id, current.presentation_stamp());
        }
        assert_eq!(queue.stamps(), [(target, first.presentation_stamp())]);
        assert!(queue.presentations().is_empty());
    }
    publish_presented_world_frame(&mut world, &first, Some(WorldInputMapping2d::identity()));
    let mut sync = nara_ecs::Schedule::default();
    sync.add_systems(publish_views);
    sync.run(&mut world);
    assert_eq!(
        queue
            .snapshot(target, id, first.presentation_stamp())
            .unwrap()
            .quads()[0]
            .entity,
        entity
    );
}

#[test]
fn retained_image_keeps_pick_snapshot_when_view_redirects_to_new_target() {
    use nara_render_core::RenderImageTargets;
    let mut world = World::new();
    world.init_resource::<CommittedPicks>();
    let mut targets = RenderImageTargets::default();
    let img_a = image_target();
    let img_b = image_target();
    targets.insert(img_a);
    targets.retain_target(img_a.image());
    targets.insert(img_b);
    world.insert_resource(targets);
    let cam = world.spawn_empty().id();
    let view_id = RenderViewId::try_acquire().unwrap();
    let sprite_entity = world
        .spawn((
            crate::tests::sprite(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let packet_a = packet(cam, view_id, img_a);
    let packet_b = packet(cam, view_id, img_b);
    let mut feature = Sprite3dFeature::default();
    let queue = world.resource::<CommittedPicks>().clone();

    // Frame 1: publish view_id into retained Image A.
    feature.begin_frame_extraction(&world, &[&packet_a], true);
    feature.extract(&world, &[&packet_a]);
    feature.finish_frame_extraction(true);
    feature.finish_target_publication(&packet_a, true);
    assert!(
        queue
            .snapshot(
                RenderTarget::Image(img_a.image()),
                view_id,
                packet_a.presentation_stamp(),
            )
            .is_some()
    );

    // Frame 2: redirect the same view_id to Image B while Image A remains retained.
    feature.begin_frame_extraction(&world, &[&packet_b], true);
    feature.extract(&world, &[&packet_b]);
    feature.finish_frame_extraction(true);
    feature.finish_target_publication(&packet_b, true);
    assert_eq!(
        queue
            .snapshot(
                RenderTarget::Image(img_a.image()),
                view_id,
                packet_a.presentation_stamp(),
            )
            .unwrap()
            .quads()[0]
            .entity,
        sprite_entity
    );
    assert_eq!(
        queue
            .snapshot(
                RenderTarget::Image(img_b.image()),
                view_id,
                packet_b.presentation_stamp(),
            )
            .unwrap()
            .quads()[0]
            .entity,
        sprite_entity
    );

    // Explicit target retirement drops Image A's snapshot while preserving Image B.
    feature.retire_targets(&|target, stamp| {
        target == RenderTarget::Image(img_a.image()) && stamp == packet_a.presentation_stamp()
    });
    assert!(
        queue
            .snapshot(
                RenderTarget::Image(img_a.image()),
                view_id,
                packet_a.presentation_stamp(),
            )
            .is_none()
    );
    assert!(
        queue
            .snapshot(
                RenderTarget::Image(img_b.image()),
                view_id,
                packet_b.presentation_stamp(),
            )
            .is_some()
    );
}

#[test]
fn sprite_feature_requests_scene_lighting_and_shadow_flags() {
    let flags = Sprite3dFeature::default().descriptor().flags;
    assert!(flags.contains(
        FeatureFlags::SCENE_LIGHTING
            | FeatureFlags::CAST_LOCAL_SHADOWS
            | FeatureFlags::SHADOW_CASCADES
    ));
}

#[test]
fn filter_mode_batches_together_while_depth_map_and_layer_loadouts_partition_cleanly() {
    use crate::{
        Sprite3dDepthMap, Sprite3dDepthMapAxis, Sprite3dFilterMode, Sprite3dLayer, Sprite3dLayers,
    };
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
    use nara_core::Color;

    let shared_img = Arc::new(
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 64],
        )
        .unwrap(),
    );
    let depth_img = Arc::new(
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![128; 64],
        )
        .unwrap(),
    );
    let hat_img = Arc::new(
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            [0, 255, 0, 255].repeat(16),
        )
        .unwrap(),
    );

    // 1. All 3 filter modes sharing an atlas produce the exact same BatchKey (zero batch split).
    let filter_items = extracted_items([
        Sprite3d::new(Arc::clone(&shared_img)).with_filter_mode(Sprite3dFilterMode::Linear),
        Sprite3d::new(Arc::clone(&shared_img)).with_filter_mode(Sprite3dFilterMode::SharpBilinear),
        Sprite3d::new(Arc::clone(&shared_img)).with_filter_mode(Sprite3dFilterMode::Nearest),
    ]);
    assert_eq!(filter_items.len(), 3);
    assert_eq!(filter_items[0].key(), filter_items[1].key());
    assert_eq!(filter_items[1].key(), filter_items[2].key());
    assert!(!filter_items[0].has_depth_map());

    // 2. Depth map sprite splits cleanly from non-depth-map sprite.
    let dm_items = extracted_items([
        Sprite3d::new(Arc::clone(&shared_img)),
        Sprite3d::new(Arc::clone(&shared_img))
            .with_bloom_contribution(0.4)
            .with_depth_map(
                Sprite3dDepthMap::new(Arc::clone(&depth_img), 1.5, -1.5)
                    .with_axis(Sprite3dDepthMapAxis::ViewRay),
            ),
    ]);
    assert_ne!(dm_items[0].key(), dm_items[1].key());
    assert!(dm_items.iter().any(Item::has_depth_map));

    // 3. Identical Sprite3dLayers loadouts produce identical BatchKeys (instanced batching),
    // while tint changes produce distinct keys.
    let mut world = World::new();
    let id = RenderViewId::try_acquire().unwrap();
    let frame = packet(world.spawn_empty().id(), id, image_target());
    let loadout = |hat_tint: Color| {
        Sprite3dLayers::new(vec![
            Sprite3dLayer::new(Arc::clone(&shared_img)).with_tint(Color::WHITE),
            Sprite3dLayer::new(Arc::clone(&hat_img)).with_tint(hat_tint),
        ])
    };
    let npc_a = world
        .spawn((
            Sprite3d::new(Arc::clone(&shared_img)),
            loadout(Color::rgba(0.2, 0.8, 0.2, 1.0)),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let npc_b = world
        .spawn((
            Sprite3d::new(Arc::clone(&shared_img)),
            loadout(Color::rgba(0.2, 0.8, 0.2, 1.0)),
            GlobalTransform::from_transform(Transform::from_xyz(1.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let npc_c = world
        .spawn((
            Sprite3d::new(Arc::clone(&shared_img)),
            loadout(Color::rgba(0.8, 0.2, 0.2, 1.0)),
            GlobalTransform::from_transform(Transform::from_xyz(2.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mut feature = Sprite3dFeature::default();
    feature.extract(&world, &[&frame]);
    let items = &feature.views[&id];
    let item_for = |e: Entity| items.iter().find(|i| i.quad.entity == e).unwrap();
    assert_eq!(item_for(npc_a).key(), item_for(npc_b).key());
    assert_ne!(item_for(npc_a).key(), item_for(npc_c).key());
    assert_eq!(item_for(npc_a).quad.layer_images.len(), 2);
}
