use std::time::Duration;

use nara_core::Vec3;
use nara_ecs::DetectChanges;
use nara_scene::spatial::SpatialPlugin;

use super::*;

#[test]
fn scene_plugin_reuses_static_topology_and_tracks_scene_membership() {
    use nara_scene::{SceneInstanceId, SceneMember, ScenePlugin};
    let mut app = App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PosePostProcessPlugin,
    ))
    .unwrap();
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, LookAtIk3d::new(Vec3::X)))
        .id();
    let step = |app: &mut App| {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        app.world().resource::<PoseState>().topology_builds
    };
    let initial = step(&mut app);
    assert!(initial > 0);
    for _ in 0..5 {
        assert_eq!(step(&mut app), initial);
    }
    for id in 1..=2 {
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .insert(SceneMember(SceneInstanceId::from_raw(id)));
        assert_eq!(step(&mut app), initial + id as usize);
    }
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<SceneMember>();
    assert_eq!(step(&mut app), initial + 3);
    assert_eq!(step(&mut app), initial + 3);
}

#[test]
fn regular_chained_sockets_report_the_published_pose() {
    use crate::BoneSocketTarget;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let bone = world.spawn(Transform::from_xyz(2.0, 1.0, 0.0)).id();
    let socket = |target: Entity| BoneSocket::new(BoneSocketTarget::Entity(target.into()));
    let first = world.spawn(socket(bone)).id();
    let second = world.spawn(socket(first)).id();
    for _ in 0..2 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        for entity in [first, second] {
            assert!(
                app.world()
                    .resource::<PoseState>()
                    .socket_poses
                    .resolved(entity)
            );
            assert_eq!(
                app.world().get::<PoseConstraintStatus>(entity),
                Some(&PoseConstraintStatus::Ready)
            );
        }
    }
    app.world_mut()
        .unwrap()
        .entity_mut(first)
        .insert(socket(second));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<PoseConstraintStatus>(second),
        Some(&PoseConstraintStatus::DependencyCycle)
    );
}

#[test]
fn ik_topology_is_reused_and_diagnostics_change_only_when_the_problem_changes() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::IDENTITY).id();
    let target = world.spawn(Transform::from_xyz(1.0, 2.0, 0.0)).id();
    let mut solver = LookAtIk3d::new(Vec3::ZERO);
    solver.target_entity = Some(target.into());
    world.entity_mut(root).insert(solver);
    let step = |app: &mut App| app.update_with_delta(Duration::from_millis(16)).unwrap();
    let status = |app: &App, owner| *app.world().get::<PoseConstraintStatus>(owner).unwrap();
    let changed = |app: &App| {
        app.world()
            .entity(root)
            .get_ref::<PoseConstraintStatus>()
            .unwrap()
            .last_changed()
    };
    let builds = |app: &App| app.world().resource::<PoseState>().topology_builds;
    step(&mut app);
    assert_eq!(status(&app, root), PoseConstraintStatus::Ready);
    let initial_builds = builds(&app);
    let initial_change = changed(&app);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(target)
        .unwrap()
        .translation = Vec3::X * 2.0;
    step(&mut app);
    assert_eq!(builds(&app), initial_builds);
    assert_eq!(changed(&app), initial_change);

    solver.target_entity = Some(root.into());
    app.world_mut().unwrap().entity_mut(target).insert(solver);
    step(&mut app);
    assert_eq!(builds(&app), initial_builds + 1);
    assert_eq!(status(&app, root), PoseConstraintStatus::DependencyCycle);
    assert_eq!(status(&app, target), PoseConstraintStatus::DependencyCycle);
    let cyclic_change = changed(&app);
    step(&mut app);
    assert_eq!(changed(&app), cyclic_change);

    app.world_mut()
        .unwrap()
        .get_mut::<LookAtIk3d>(target)
        .unwrap()
        .enabled = false;
    step(&mut app);
    assert_eq!(builds(&app), initial_builds + 2);
    assert_eq!(status(&app, target), PoseConstraintStatus::Disabled);
    assert_eq!(status(&app, root), PoseConstraintStatus::Ready);
}

#[test]
fn pose_post_process_is_presentation_only_and_never_corrupts_rollback_transforms() {
    assert_eq!(
        PosePostProcessPlugin::declaration().rollback_compatibility,
        nara_app::RollbackCompatibility::PresentationOnly
    );

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let base_rot = Quat::IDENTITY;
    let base_pos = Vec3::new(0.0, 0.0, 0.0);
    let warp = MotionWarp3d {
        window_start: 0.0,
        window_end: 1.0,
        current_time: 0.5,
        authored_end_translation: Vec3::new(1.0, 0.0, 0.0),
        authored_end_rotation: Quat::IDENTITY,
        target_position: Vec3::new(5.0, 0.0, 0.0),
        target_yaw_rad: 0.0,
        warp_root: true,
        ..MotionWarp3d::default()
    };
    let look_entity = world
        .spawn((
            Transform::from_translation(base_pos).with_rotation(base_rot),
            LookAtIk3d::new(Vec3::new(3.0, 1.0, -2.0)),
        ))
        .id();
    let warp_entity = world
        .spawn((
            Transform::from_translation(base_pos).with_rotation(base_rot),
            warp,
        ))
        .id();

    // 1. Presentation frame populates PoseState::{rotations, translations} with PostUpdate outputs.
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let post_look_tf = *app.world().get::<Transform>(look_entity).unwrap();
    let post_warp_tf = *app.world().get::<Transform>(warp_entity).unwrap();
    assert_ne!(post_look_tf.rotation, base_rot);
    assert_ne!(post_warp_tf.translation, base_pos);
    assert!(!app.world().resource::<PoseState>().rotations.is_empty());
    assert!(!app.world().resource::<PoseState>().translations.is_empty());

    // 2. A forward `step_fixed_simulation` tick (NO checkpoint restore) MUST restore `base`
    // so gameplay and forward checkpoints never leak presentation `post` transforms!
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    assert_eq!(
        app.world().get::<Transform>(look_entity).unwrap().rotation,
        base_rot
    );
    assert_eq!(
        app.world()
            .get::<Transform>(warp_entity)
            .unwrap()
            .translation,
        base_pos
    );

    // 3. Re-run presentation to repopulate PoseState, capture a timeline snapshot whose
    // restored Transform happens to match old PostUpdate output, restore the timeline
    // (bumping FixedRestoreGeneration), and step replay: restored gameplay Transforms survive!
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(!app.world().resource::<PoseState>().rotations.is_empty());
    assert!(!app.world().resource::<PoseState>().translations.is_empty());
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.restore_fixed_timeline(&snapshot).unwrap();
    {
        let world = app.world_mut().unwrap();
        *world.get_mut::<Transform>(look_entity).unwrap() = post_look_tf;
        *world.get_mut::<Transform>(warp_entity).unwrap() = post_warp_tf;
    }
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    assert_eq!(
        *app.world().get::<Transform>(look_entity).unwrap(),
        post_look_tf
    );
    assert_eq!(
        *app.world().get::<Transform>(warp_entity).unwrap(),
        post_warp_tf
    );
    assert!(app.world().resource::<PoseState>().rotations.is_empty());
    assert!(app.world().resource::<PoseState>().translations.is_empty());

    // Disable procedural constraints before the next presentation frame so we observe PreUpdate
    // directly without re-solving IK/MotionWarp.
    let world = app.world_mut().unwrap();
    world.get_mut::<LookAtIk3d>(look_entity).unwrap().enabled = false;
    world.get_mut::<MotionWarp3d>(warp_entity).unwrap().enabled = false;
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        *app.world().get::<Transform>(look_entity).unwrap(),
        post_look_tf
    );
    assert_eq!(
        *app.world().get::<Transform>(warp_entity).unwrap(),
        post_warp_tf
    );
}

#[test]
fn origin_exempt_ik_motion_warp_and_springs_are_not_corrupted_by_origin_rebase() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt};

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(FloatingOriginSettings3d {
        enabled: true,
        rebase_threshold: 100.0,
        ..FloatingOriginSettings3d::default()
    });
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(0.0, 0.0, 0.0)))
        .id();

    let exempt_root = world
        .spawn((OriginExempt, Transform::from_xyz(1.0, 0.0, 0.0)))
        .id();
    let exempt_mid = world
        .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(exempt_root)))
        .id();
    let exempt_tip = world
        .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(exempt_mid)))
        .id();
    let exempt_two_bone_target = Vec3::new(2.0, 1.5, 0.0);
    let exempt_pole = IkPole3d::WorldPosition(Vec3::new(0.0, 1.0, 2.0));
    let exempt_look_target = Vec3::new(5.0, 2.0, -3.0);
    let exempt_warp_target = Vec3::new(6.0, 0.0, 0.0);
    let exempt_warp_end = Vec3::new(2.0, 0.0, 0.0);
    let exempt_ik_owner = world
        .spawn((
            OriginExempt,
            Transform::from_xyz(0.5, 0.0, 0.0),
            TwoBoneIk3d::new(exempt_root, exempt_mid, exempt_tip, exempt_two_bone_target)
                .with_pole(exempt_pole),
            FabrikIk3d {
                pole: Some(exempt_pole),
                ..FabrikIk3d::new(
                    [exempt_root, exempt_mid, exempt_tip],
                    exempt_two_bone_target,
                )
            },
            LookAtIk3d::new(exempt_look_target),
            MotionWarp3d {
                window_start: 0.0,
                window_end: 1.0,
                current_time: 0.5,
                authored_end_translation: exempt_warp_end,
                authored_end_rotation: Quat::IDENTITY,
                target_position: exempt_warp_target,
                target_yaw_rad: 0.0,
                warp_root: true,
                ..MotionWarp3d::default()
            },
        ))
        .id();

    // Exempt spring chain driven by gravity.
    let spring_root = world
        .spawn((OriginExempt, Transform::from_xyz(0.0, 2.0, 0.0)))
        .id();
    let spring_tip = world
        .spawn((Transform::from_xyz(0.0, 0.0, 1.0), ChildOf(spring_root)))
        .id();
    let mut spring = SpringBone3d::new([spring_root, spring_tip]);
    spring.gravity = Vec3::new(0.0, -9.81, 0.0);
    spring.stiffness = 1.0;
    spring.drag = 0.05;
    spring.teleport_distance = 5.0;
    world.entity_mut(spring_root).insert(spring);

    // Non-exempt LookAt control to verify normal entities still shift by -delta.
    let shifted_look = world
        .spawn((
            Transform::from_xyz(50.0, 0.0, 0.0),
            LookAtIk3d::new(Vec3::new(60.0, 0.0, 0.0)),
        ))
        .id();

    // Step several frames so the spring builds noticeable droop/momentum and motion warp caches translation.
    for _ in 0..8 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
    }
    let spring_rot_before = app.world().get::<Transform>(spring_root).unwrap().rotation;
    assert!(
        spring_rot_before.angle_between(Quat::IDENTITY) > 0.02,
        "spring should have non-trivial gravity droop before rebase"
    );

    // Trigger a large world origin rebase (+1000 X).
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation = Vec3::new(1000.0, 0.0, 0.0);
    app.update_with_delta(Duration::from_millis(16)).unwrap();

    let world = app.world();
    let tb = world.get::<TwoBoneIk3d>(exempt_ik_owner).unwrap();
    assert_eq!(tb.target, exempt_two_bone_target);
    assert_eq!(tb.pole, Some(exempt_pole));
    let fk = world.get::<FabrikIk3d>(exempt_ik_owner).unwrap();
    assert_eq!(fk.target, exempt_two_bone_target);
    assert_eq!(fk.pole, Some(exempt_pole));
    assert_eq!(
        world.get::<LookAtIk3d>(exempt_ik_owner).unwrap().target,
        exempt_look_target
    );
    let mw = world.get::<MotionWarp3d>(exempt_ik_owner).unwrap();
    assert_eq!(mw.target_position, exempt_warp_target);
    assert_eq!(mw.authored_end_translation, exempt_warp_end);

    // Shifted entity's world target must still rebase by -delta.
    assert!(
        (world.get::<LookAtIk3d>(shifted_look).unwrap().target.x - (60.0 - 1000.0)).abs() < 1e-3
    );

    // Exempt spring must NOT have teleport-reset back to Quat::IDENTITY on rebase.
    let spring_rot_after = world.get::<Transform>(spring_root).unwrap().rotation;
    assert!(
        spring_rot_after.angle_between(Quat::IDENTITY) > 0.02,
        "exempt spring momentum should survive WorldOriginRebase without false teleport reset"
    );

    // Disabling exempt MotionWarp next frame must cleanly restore base translation (0.5, 0, 0).
    app.world_mut()
        .unwrap()
        .get_mut::<MotionWarp3d>(exempt_ik_owner)
        .unwrap()
        .enabled = false;
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        (app.world()
            .get::<Transform>(exempt_ik_owner)
            .unwrap()
            .translation
            - Vec3::new(0.5, 0.0, 0.0))
        .length()
            < 1e-4
    );
}

#[test]
fn afterpose_caches_evict_disabled_same_frame_reinserts_and_invalid_hit_chains() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();

    // 1. NodeConstraint3d same-frame remove + reinsert refreshes captured rest pose.
    let src = world
        .spawn(Transform::from_rotation(Quat::from_rotation_y(0.4)))
        .id();
    let dst = world.spawn(Transform::IDENTITY).id();
    let constraint_owner = world.spawn(NodeConstraint3d::rotation(src, dst, 1.0)).id();

    // 2. HitReaction3d Disabled eviction + same-frame remove/reinsert + invalid chain eviction.
    let hit_bone = world.spawn(Transform::IDENTITY).id();
    let hit_owner = world.spawn(HitReaction3d::new([hit_bone])).id();

    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<PoseState>()
            .node_constraint_rests
            .contains_key(&constraint_owner)
    );

    // Disable constraint_owner -> cache entry must be evicted!
    app.world_mut()
        .unwrap()
        .entity_mut(constraint_owner)
        .insert(Disabled);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        !app.world()
            .resource::<PoseState>()
            .node_constraint_rests
            .contains_key(&constraint_owner)
    );

    // Re-enable, rotate src, and perform same-frame remove + reinsert of NodeConstraint3d.
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(constraint_owner).remove::<Disabled>();
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let new_src_rot = Quat::from_rotation_y(1.1);
    {
        let world = app.world_mut().unwrap();
        world.get_mut::<Transform>(src).unwrap().rotation = new_src_rot;
        let mut e = world.entity_mut(constraint_owner);
        e.remove::<NodeConstraint3d>();
        e.insert(NodeConstraint3d::rotation(src, dst, 1.0));
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    // Because src_rest was recaptured at new_src_rot, delta rotation is ~0 so dst stays near IDENTITY.
    assert!(
        app.world()
            .get::<Transform>(dst)
            .unwrap()
            .rotation
            .angle_between(Quat::IDENTITY)
            < 1e-3
    );

    // Apply impulse to hit_owner, verify cache populated, then disable -> evicted.
    app.world_mut()
        .unwrap()
        .get_mut::<HitReaction3d>(hit_owner)
        .unwrap()
        .apply_impulse(hit_bone, Vec3::new(0.0, 8.0, 0.0));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<PoseState>()
            .hit_reactions
            .contains_key(&hit_owner)
    );
    app.world_mut()
        .unwrap()
        .entity_mut(hit_owner)
        .insert(Disabled);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        !app.world()
            .resource::<PoseState>()
            .hit_reactions
            .contains_key(&hit_owner)
    );

    // Re-enable, trigger impulse, then same-frame remove+reinsert -> stale angular velocity cleared!
    app.world_mut()
        .unwrap()
        .entity_mut(hit_owner)
        .remove::<Disabled>();
    app.world_mut()
        .unwrap()
        .get_mut::<HitReaction3d>(hit_owner)
        .unwrap()
        .apply_impulse(hit_bone, Vec3::new(0.0, 8.0, 0.0));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .get::<Transform>(hit_bone)
            .unwrap()
            .rotation
            .angle_between(Quat::IDENTITY)
            > 1e-2
    );
    {
        let world = app.world_mut().unwrap();
        let mut e = world.entity_mut(hit_owner);
        e.remove::<HitReaction3d>();
        e.insert(HitReaction3d::new([hit_bone]));
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .get::<Transform>(hit_bone)
            .unwrap()
            .rotation
            .angle_between(Quat::IDENTITY)
            < 1e-4
    );

    // Trigger impulse again, then break the chain with an invalid joint -> cache entry evicted!
    app.world_mut()
        .unwrap()
        .get_mut::<HitReaction3d>(hit_owner)
        .unwrap()
        .apply_impulse(hit_bone, Vec3::new(0.0, 8.0, 0.0));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        app.world()
            .resource::<PoseState>()
            .hit_reactions
            .contains_key(&hit_owner)
    );
    app.world_mut()
        .unwrap()
        .get_mut::<HitReaction3d>(hit_owner)
        .unwrap()
        .joints = vec![crate::PoseEntity3d::default()];
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(
        !app.world()
            .resource::<PoseState>()
            .hit_reactions
            .contains_key(&hit_owner)
    );
}

#[test]
fn hit_reaction_uses_socket_ancestors_without_rebuilding_ik_topology() {
    use crate::BoneSocketTarget;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let bone = world.spawn(Transform::IDENTITY).id();
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(bone.into())))
        .id();
    let child = world.spawn((Transform::IDENTITY, ChildOf(socket))).id();
    let owner = world.spawn(HitReaction3d::new([child])).id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let state = app.world().resource::<PoseState>();
    assert!(state.early_sockets.contains(&socket));
    let builds = state.topology_builds;
    let world = app.world_mut().unwrap();
    world
        .get_mut::<HitReaction3d>(owner)
        .unwrap()
        .apply_impulse(child, Vec3::X * 8.);
    let written = world
        .entity(owner)
        .get_ref::<HitReaction3d>()
        .unwrap()
        .last_changed();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let state = app.world().resource::<PoseState>();
    assert!(state.secondary_motion_changed);
    assert_eq!(state.topology_builds, builds);
    assert_eq!(
        app.world()
            .entity(owner)
            .get_ref::<HitReaction3d>()
            .unwrap()
            .last_changed(),
        written
    );
}

#[test]
fn restore_generation_releases_only_the_socket_writes_it_still_owns() {
    use crate::BoneSocketTarget;
    use nara_scene::spatial::{SpatialAffineOverride, Visibility};
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let joint = world.spawn(Transform::IDENTITY).id();
    let missing = world.spawn_empty().id();
    let [visible, kept, hidden, external] = [joint, joint, missing, missing].map(|e| {
        world
            .spawn(BoneSocket::new(BoneSocketTarget::Entity(e.into())))
            .id()
    });
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let world = app.world_mut().unwrap();
    let exact = *world.get::<SpatialAffineOverride>(kept).unwrap();
    world.entity_mut(kept).insert(exact);
    world.entity_mut(external).insert(Visibility::Hidden);
    assert_eq!(world.get::<Visibility>(hidden), Some(&Visibility::Hidden));
    assert!(world.get::<SpatialAffineOverride>(visible).is_some());
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        assert!(state.sync_restore_generation(world, 1));
    });
    assert_ne!(world.get::<Visibility>(hidden), Some(&Visibility::Hidden));
    assert_eq!(world.get::<Visibility>(external), Some(&Visibility::Hidden));
    assert!(world.get::<SpatialAffineOverride>(visible).is_none());
    assert_eq!(world.get::<SpatialAffineOverride>(kept), Some(&exact));
}

#[test]
fn restore_after_origin_shift_under_a_transformless_relay() {
    use nara_scene::spatial::FloatingOrigin3d;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let relay = world.spawn_empty().id();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(4096., 0., 0.)));
    let entity = world
        .spawn((
            ChildOf(relay),
            Transform::from_xyz(4100., 0., 0.),
            MotionWarp3d {
                window_start: 0.,
                window_end: 1.,
                current_time: 0.5,
                warp_root: true,
                authored_end_translation: Vec3::X * 4100.,
                target_position: Vec3::X * 4108.,
                ..Default::default()
            },
        ))
        .id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(world.get::<Transform>(entity).unwrap().translation.x, 8.);
    assert_eq!(
        world.resource::<PoseState>().translations[&entity].base.x,
        4.
    );
    world.entity_mut(entity).remove::<MotionWarp3d>();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation.x,
        4.
    );
}

#[test]
fn invalid_hit_inputs_are_consumed_without_poisoning_a_joint() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let joint = world.spawn(Transform::IDENTITY).id();
    let mut hit = HitReaction3d::new([joint]);
    hit.apply_impulse(joint, Vec3::splat(f32::NAN));
    let owner = world.spawn(hit).id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(joint).unwrap().rotation,
        Quat::IDENTITY
    );
    for (angle, half) in [(f32::NAN, 1.), (1., 0.), (1., -1.), (1., f32::INFINITY)] {
        let mut hit = HitReaction3d::new([joint]);
        hit.max_angle_rad = angle;
        hit.halflife = half;
        hit.apply_impulse(joint, Vec3::X);
        app.world_mut().unwrap().entity_mut(owner).insert(hit);
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            !app.world()
                .resource::<PoseState>()
                .hit_reactions
                .contains_key(&owner)
        );
        assert!(
            app.world()
                .get::<HitReaction3d>(owner)
                .unwrap()
                .pending_impulses
                .is_empty()
        );
    }
}

#[test]
fn overlapping_hit_owners_follow_authored_identity_order() {
    fn sample(reverse: bool) -> Quat {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let joint = world.spawn(Transform::IDENTITY).id();
        let mut owners = [
            ("00000000-0000-4000-8000-000000000001", Vec3::X),
            ("00000000-0000-4000-8000-000000000002", Vec3::Y),
        ];
        if reverse {
            owners.reverse();
        }
        for (id, axis) in owners {
            let mut hit = HitReaction3d::new([joint]);
            hit.apply_impulse(joint, axis * 12.);
            world.spawn((nara_scene::EntityIdentity(id.parse().unwrap()), hit));
        }
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        app.world().get::<Transform>(joint).unwrap().rotation
    }
    let forward = sample(false);
    assert_ne!(forward, Quat::IDENTITY);
    assert_eq!(forward, sample(true));
}

#[test]
fn o20_9a4_numeric_mutations_reuse_topology_while_structural_changes_rebuild() {
    use crate::{BoneSocketTarget, NodeConstraintKind3d};

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();

    // 1. TwoBoneIk3d arm (with align_tip_rotation = Some so we test numeric quat mutation too).
    let tb_root = world.spawn(Transform::IDENTITY).id();
    let tb_mid = world
        .spawn((Transform::from_xyz(1.0, 0.0, 0.0), ChildOf(tb_root)))
        .id();
    let tb_tip = world
        .spawn((Transform::from_xyz(1.0, 0.0, 0.0), ChildOf(tb_mid)))
        .id();
    let mut tb = TwoBoneIk3d::new(tb_root, tb_mid, tb_tip, Vec3::new(1.2, 0.8, 0.0))
        .with_pole(IkPole3d::WorldPosition(Vec3::new(0.0, 0.0, 2.0)));
    tb.align_tip_rotation = Some(Quat::from_rotation_y(0.2));
    let tb_owner = world.spawn(tb).id();

    // 2. FabrikIk3d chain.
    let f0 = world.spawn(Transform::from_xyz(5.0, 0.0, 0.0)).id();
    let f1 = world
        .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(f0)))
        .id();
    let f2 = world
        .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(f1)))
        .id();
    let f3 = world
        .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(f2)))
        .id();
    let fk_owner = world
        .spawn(FabrikIk3d::new([f0, f1, f2, f3], Vec3::new(6.0, 2.0, 0.0)))
        .id();

    // 3. LookAtIk3d head.
    let look_owner = world
        .spawn((
            Transform::from_xyz(-5.0, 0.0, 0.0),
            LookAtIk3d::new(Vec3::new(-4.0, 0.5, -2.0)),
        ))
        .id();

    // 4. NodeConstraint3d.
    let nc_src = world
        .spawn(Transform::from_rotation(Quat::from_rotation_y(0.5)))
        .id();
    let nc_dst = world.spawn(Transform::IDENTITY).id();
    let nc_owner = world
        .spawn(NodeConstraint3d::rotation(nc_src, nc_dst, 0.5))
        .id();

    // 5. MotionWarp3d (both root traversal AND orientation warp).
    let mw_pelvis = world.spawn(Transform::from_xyz(0.0, 1.0, 0.0)).id();
    let mw_spine = world
        .spawn((Transform::from_xyz(0.0, 0.5, 0.0), ChildOf(mw_pelvis)))
        .id();
    let mut mw = MotionWarp3d::orientation(mw_pelvis, [mw_spine], 1.0);
    mw.warp_root = true;
    mw.window_start = 0.0;
    mw.window_end = 1.0;
    mw.current_time = 0.1;
    mw.authored_end_translation = Vec3::new(1.0, 0.0, 0.0);
    mw.target_position = Vec3::new(3.0, 0.0, 0.0);
    mw.velocity_ws = Vec3::new(0.5, 0.0, -1.0);
    let mw_owner = world.spawn((Transform::IDENTITY, mw)).id();

    // 6. BoneSocket.
    let sock_target = world.spawn(Transform::from_xyz(0.0, 4.0, 0.0)).id();
    let sock_owner = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(
            sock_target.into(),
        )))
        .id();

    let step = |app: &mut App| app.update_with_delta(Duration::from_millis(16)).unwrap();
    let builds = |app: &App| app.world().resource::<PoseState>().topology_builds;

    // Frame 1 builds topology once.
    step(&mut app);
    assert_eq!(builds(&app), 1);
    let initial_tb_root_rot = app.world().get::<Transform>(tb_root).unwrap().rotation;
    let initial_fk_root_rot = app.world().get::<Transform>(f0).unwrap().rotation;
    let initial_mw_x = app
        .world()
        .get::<Transform>(mw_owner)
        .unwrap()
        .translation
        .x;

    // Frames 2..=11: mutate ONLY numeric parameters across all 6 constraint types every frame.
    // Topology builds MUST stay == 1 while live solved transforms track the new values!
    for frame in 1..=10 {
        let t = frame as f32 * 0.08;
        let world = app.world_mut().unwrap();
        {
            let mut s = world.get_mut::<TwoBoneIk3d>(tb_owner).unwrap();
            s.target = Vec3::new(1.2 - t * 0.4, 0.8 + t * 0.5, 0.2 * t);
            s.pole = Some(IkPole3d::WorldPosition(Vec3::new(0.0, 0.2 * t, 2.0)));
            s.weight = 0.5 + 0.05 * frame as f32;
            s.align_tip_rotation = Some(Quat::from_rotation_y(0.2 + t));
        }
        {
            let mut s = world.get_mut::<FabrikIk3d>(fk_owner).unwrap();
            s.target = Vec3::new(6.0 + t * 0.6, 2.0 - t * 0.3, 0.1 * t);
            s.weight = 0.6 + 0.04 * frame as f32;
            s.max_iterations = 16 + frame;
        }
        {
            let mut s = world.get_mut::<LookAtIk3d>(look_owner).unwrap();
            s.target = Vec3::new(-4.0 + t, 0.5 + t * 0.3, -2.0);
            s.weight = 0.7 + 0.03 * frame as f32;
        }
        {
            let mut s = world.get_mut::<NodeConstraint3d>(nc_owner).unwrap();
            s.weight = 0.2 + 0.08 * frame as f32;
            s.kind = if frame.is_multiple_of(2) {
                NodeConstraintKind3d::Rotation
            } else {
                NodeConstraintKind3d::Roll { axis: Vec3::Y }
            };
        }
        {
            let mut s = world.get_mut::<MotionWarp3d>(mw_owner).unwrap();
            s.current_time = 0.1 + t;
            s.target_position = Vec3::new(3.0 + t, 0.0, 0.0);
            s.velocity_ws = Vec3::new(0.5 + t, 0.0, -1.0);
            s.orientation_alpha = 0.4 + 0.05 * frame as f32;
        }
        {
            let mut s = world.get_mut::<BoneSocket>(sock_owner).unwrap();
            s.local_offset.translation.x = t;
        }
        step(&mut app);
        assert_eq!(
            builds(&app),
            1,
            "numeric mutation on frame {frame} must NOT rebuild pose topology"
        );
    }

    // Confirm solvers read live mutated numeric values rather than stale prepared snapshots.
    assert_ne!(
        app.world().get::<Transform>(tb_root).unwrap().rotation,
        initial_tb_root_rot
    );
    assert_ne!(
        app.world().get::<Transform>(f0).unwrap().rotation,
        initial_fk_root_rot
    );
    assert!(
        app.world()
            .get::<Transform>(mw_owner)
            .unwrap()
            .translation
            .x
            > initial_mw_x + 0.5,
        "MotionWarp3d must advance with live current_time without topology rebuild"
    );
    assert!(
        (app.world()
            .get::<Transform>(sock_owner)
            .unwrap()
            .translation
            .x
            - 0.8)
            .abs()
            < 1e-4
    );

    // Structural mutations MUST trigger clean topology rebuilds and status updates:
    let mut expected_builds = 1usize;

    // (a) weight crossing 0.0 -> Disabled
    app.world_mut()
        .unwrap()
        .get_mut::<TwoBoneIk3d>(tb_owner)
        .unwrap()
        .weight = 0.0;
    step(&mut app);
    expected_builds += 1;
    assert_eq!(builds(&app), expected_builds);
    assert_eq!(
        app.world().get::<PoseConstraintStatus>(tb_owner),
        Some(&PoseConstraintStatus::Disabled)
    );

    // (b) weight returning > 0.0 + align_tip_rotation toggling Some -> None
    {
        let mut s = app
            .world_mut()
            .unwrap()
            .get_mut::<TwoBoneIk3d>(tb_owner)
            .unwrap();
        s.weight = 1.0;
        s.align_tip_rotation = None;
    }
    step(&mut app);
    expected_builds += 1;
    assert_eq!(builds(&app), expected_builds);
    assert_eq!(
        app.world().get::<PoseConstraintStatus>(tb_owner),
        Some(&PoseConstraintStatus::Ready)
    );

    // (c) target_entity change
    let new_target = app
        .world_mut()
        .unwrap()
        .spawn(Transform::from_xyz(1.0, 1.0, 0.0))
        .id();
    step(&mut app); // AddEvent for new_target's Transform/GlobalTransform
    expected_builds = builds(&app);
    app.world_mut()
        .unwrap()
        .get_mut::<TwoBoneIk3d>(tb_owner)
        .unwrap()
        .target_entity = Some(new_target.into());
    step(&mut app);
    expected_builds += 1;
    assert_eq!(builds(&app), expected_builds);

    // (d) MotionWarp3d orientation_alpha crossing 0.0
    app.world_mut()
        .unwrap()
        .get_mut::<MotionWarp3d>(mw_owner)
        .unwrap()
        .orientation_alpha = 0.0;
    step(&mut app);
    expected_builds += 1;
    assert_eq!(builds(&app), expected_builds);

    // (e) FabrikIk3d enabled toggle
    app.world_mut()
        .unwrap()
        .get_mut::<FabrikIk3d>(fk_owner)
        .unwrap()
        .enabled = false;
    step(&mut app);
    expected_builds += 1;
    assert_eq!(builds(&app), expected_builds);
    assert_eq!(
        app.world().get::<PoseConstraintStatus>(fk_owner),
        Some(&PoseConstraintStatus::Disabled)
    );

    // (f) Reparenting via ChildOf
    let relay = app.world_mut().unwrap().spawn(Transform::IDENTITY).id();
    step(&mut app);
    expected_builds = builds(&app);
    app.world_mut()
        .unwrap()
        .entity_mut(tb_root)
        .insert(ChildOf(relay));
    step(&mut app);
    expected_builds += 1;
    assert_eq!(builds(&app), expected_builds);
}

#[test]
fn o20_9fix_fabrik_refreshes_unconstrained_rest_and_invalidates_cache_on_rollback() {
    use std::f32::consts::FRAC_PI_2;

    let quat_bits = |q: Quat| q.to_array().map(f32::to_bits);

    // Helper: spawn a collinear chain along +X with configurable joint count, swing_limits,
    // target, and initial joint rotations.
    let spawn_chain = |app: &mut App,
                       joint_count: usize,
                       swing_limits: Vec<Option<f32>>,
                       target: Vec3,
                       init_rots: &[Quat]|
     -> Vec<Entity> {
        let world = app.world_mut().unwrap();
        let mut joints = Vec::with_capacity(joint_count);
        for i in 0..joint_count {
            let tf = Transform::from_translation(if i == 0 { Vec3::ZERO } else { Vec3::X })
                .with_rotation(init_rots.get(i).copied().unwrap_or(Quat::IDENTITY));
            let entity = if i == 0 {
                world.spawn(tf).id()
            } else {
                world.spawn((tf, ChildOf(joints[i - 1]))).id()
            };
            joints.push(entity);
        }
        let mut ik = FabrikIk3d::new(joints.iter().copied(), target);
        ik.swing_limits = swing_limits;
        world.spawn(ik);
        joints
    };

    // Case 1: collinear 4-joint chain with `swing_limits = [Some(0.0), None]` (locked root so
    // `afterpose::seed_bend` picks the bend plane from unconstrained J1/J2 `rest_local.rotation`).
    // Rolling J1 & J2 by FRAC_PI_2 on Frame 2 must match a fresh solve bit-for-bit AND match
    // across `restore_fixed_timeline`.
    let roll = Quat::from_rotation_x(FRAC_PI_2);
    for (joint_count, swing_limits, target, frame2_rots) in [
        (
            4usize,
            vec![Some(0.0), None],
            Vec3::new(1.5, 0.0, 0.0),
            vec![Quat::IDENTITY, roll, roll, Quat::IDENTITY],
        ),
        (
            3usize,
            vec![Some(0.0), None],
            Vec3::new(0.5, 0.0, 0.0),
            vec![Quat::IDENTITY, roll, Quat::IDENTITY],
        ),
        (
            3usize,
            vec![None, None],
            Vec3::new(1.99995, 0.0, 0.0),
            vec![Quat::IDENTITY, roll, Quat::IDENTITY],
        ),
    ] {
        // Fresh reference solving directly from Frame 2's rolled pose.
        let mut fresh_app = App::new();
        fresh_app
            .add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let fresh_joints = spawn_chain(
            &mut fresh_app,
            joint_count,
            swing_limits.clone(),
            target,
            &frame2_rots,
        );
        fresh_app
            .update_with_delta(Duration::from_millis(16))
            .unwrap();
        let expected_bits: Vec<[u32; 4]> = fresh_joints
            .iter()
            .map(|&e| quat_bits(fresh_app.world().get::<Transform>(e).unwrap().rotation))
            .collect();

        // Cached app: Frame 1 solves at IDENTITY (populating `CompiledFabrik::skeleton`),
        // Frame 2 rolls joints to `frame2_rots` without rebuilding topology.
        let mut cached_app = App::new();
        cached_app
            .add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let cached_joints = spawn_chain(&mut cached_app, joint_count, swing_limits, target, &[]);
        cached_app
            .update_with_delta(Duration::from_millis(16))
            .unwrap();
        let builds_after_f1 = cached_app.world().resource::<PoseState>().topology_builds;
        assert_eq!(builds_after_f1, 1);

        let snapshot = cached_app.capture_fixed_timeline().unwrap();

        {
            let world = cached_app.world_mut().unwrap();
            for (&e, &rot) in cached_joints.iter().zip(&frame2_rots) {
                world.get_mut::<Transform>(e).unwrap().rotation = rot;
            }
        }
        cached_app
            .update_with_delta(Duration::from_millis(16))
            .unwrap();
        assert_eq!(
            cached_app.world().resource::<PoseState>().topology_builds,
            builds_after_f1,
            "rotating joints should not trigger a full topology rebuild"
        );
        let cached_bits: Vec<[u32; 4]> = cached_joints
            .iter()
            .map(|&e| quat_bits(cached_app.world().get::<Transform>(e).unwrap().rotation))
            .collect();
        assert_eq!(
            cached_bits, expected_bits,
            "cached FABRIK solve on {joint_count}-joint chain must match fresh solve bit-for-bit"
        );

        // Roll back to pre-Frame-2 checkpoint: `sync_restore_generation` must invalidate cached
        // solver operations so re-applying Frame 2's rolled pose matches fresh solve bit-for-bit.
        cached_app.restore_fixed_timeline(&snapshot).unwrap();
        {
            let world = cached_app.world_mut().unwrap();
            for (&e, &rot) in cached_joints.iter().zip(&frame2_rots) {
                world.get_mut::<Transform>(e).unwrap().rotation = rot;
            }
        }
        cached_app
            .update_with_delta(Duration::from_millis(16))
            .unwrap();
        assert!(
            cached_app.world().resource::<PoseState>().topology_builds > builds_after_f1,
            "rollback must invalidate cached pose operations and rebuild cleanly"
        );
        let rollback_bits: Vec<[u32; 4]> = cached_joints
            .iter()
            .map(|&e| quat_bits(cached_app.world().get::<Transform>(e).unwrap().rotation))
            .collect();
        assert_eq!(
            rollback_bits, expected_bits,
            "post-rollback FABRIK solve on {joint_count}-joint chain must match fresh solve bit-for-bit"
        );
    }
}

#[test]
fn o20_9fix_custom_disabling_component_registered_after_build_invalidates_topology() {
    #[derive(Component)]
    struct CustomPause;

    #[derive(Default)]
    struct CustomPausePlugin;

    impl Plugin for CustomPausePlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECL: PluginDeclaration =
                PluginDeclaration::new(PluginId::new("test.custom-pause"), PluginCategory::Runtime);
            &DECL
        }

        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.world_mut()?
                .register_disabling_component::<CustomPause>();
            Ok(())
        }
    }

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin, CustomPausePlugin))
        .unwrap();
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            LookAtIk3d::new(Vec3::new(3.0, 0.0, 0.0)),
        ))
        .id();

    let step = |app: &mut App| app.update_with_delta(Duration::from_millis(16)).unwrap();
    let builds = |app: &App| app.world().resource::<PoseState>().topology_builds;

    // Frame 1 solves LookAtIk3d; Frame 2 reuses topology.
    step(&mut app);
    let initial_builds = builds(&app);
    assert_eq!(initial_builds, 1);
    let solved_rot = app.world().get::<Transform>(owner).unwrap().rotation;
    assert_ne!(solved_rot, Quat::IDENTITY);
    step(&mut app);
    assert_eq!(builds(&app), initial_builds);

    // Adding custom disabling component registered AFTER PosePostProcessPlugin::build must
    // trigger topology rebuild and stop LookAtIk3d from solving.
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(CustomPause);
    step(&mut app);
    assert_eq!(builds(&app), initial_builds + 1);
    assert_eq!(
        app.world().get::<Transform>(owner).unwrap().rotation,
        Quat::IDENTITY
    );

    // Removing the custom disabling component must rebuild topology and resume solving.
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<CustomPause>();
    step(&mut app);
    assert_eq!(builds(&app), initial_builds + 2);
    assert_eq!(
        app.world().get::<Transform>(owner).unwrap().rotation,
        solved_rot
    );
}
