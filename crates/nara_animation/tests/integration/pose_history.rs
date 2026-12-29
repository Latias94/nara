use nara_animation::{
    IkPole3d, LookAtIk3d, MotionWarp3d, NodeConstraint3d, PosePostProcessPlugin, SpringBone3d,
    TwoBoneIk3d,
};
use nara_app::{App, FixedRestoreGeneration};
use nara_core::{Quat, Vec3};
use nara_ecs::Entity;
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d,
    spatial::{ChildOf, SpatialPlugin, Transform},
};
use std::time::Duration;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    app
}
fn tick(app: &mut App) {
    app.update_with_delta(Duration::from_secs_f64(1.0 / 60.0))
        .unwrap();
}
fn rotation(app: &App, e: Entity) -> Quat {
    app.world().get::<Transform>(e).unwrap().rotation
}

#[test]
fn t11_restore_transports_both_spring_samples_but_reparent_reseeds() {
    fn run(restore: bool, reparent: bool, shift: f32) -> [Quat; 3] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::IDENTITY).id();
        let root = world.spawn((Transform::IDENTITY, ChildOf(parent))).id();
        let tip = world
            .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
            .id();
        world.spawn(SpringBone3d {
            gravity: Vec3::NEG_Y * 30.0,
            stiffness: 0.05,
            ..SpringBone3d::new([root, tip])
        });
        tick(&mut app);
        let cold = rotation(&app, root);
        let checkpoint = app.capture_fixed_timeline().unwrap();
        for _ in 0..6 {
            tick(&mut app);
        }
        assert!(rotation(&app, root).angle_between(cold) > 0.08);
        if restore {
            let before = app
                .world()
                .get_resource::<FixedRestoreGeneration>()
                .map_or(0, |g| g.get());
            app.restore_fixed_timeline(&checkpoint).unwrap();
            assert_ne!(
                app.world().resource::<FixedRestoreGeneration>().get(),
                before
            );
            let world = app.world_mut().unwrap();
            // Same local input under a corrected frame. Yaw preserves gravity.
            let corrected =
                Transform::from_xyz(shift, 0., -5.).with_rotation(Quat::from_rotation_y(1.2));
            *world.get_mut::<Transform>(root).unwrap() = Transform::IDENTITY;
            if reparent {
                let replacement = world.spawn(corrected).id();
                world.entity_mut(root).insert(ChildOf(replacement));
            } else {
                *world.get_mut::<Transform>(parent).unwrap() = corrected;
            }
        }
        tick(&mut app);
        let first = rotation(&app, root);
        tick(&mut app);
        [cold, first, rotation(&app, root)]
    }
    let [cold, a, b] = run(false, false, 0.);
    let [_, corrected, next] = run(true, false, 12.);
    assert!(corrected.angle_between(cold) > 0.1);
    assert!(corrected.angle_between(a) < 0.002, "{corrected:?} vs {a:?}");
    assert!(next.angle_between(b) < 0.002, "{next:?} vs {b:?}");
    let [_, far, next_far] = run(true, false, 100_000_000.);
    assert!(far.angle_between(a) < 0.002 && next_far.angle_between(b) < 0.002);
    let [_, fresh, _] = run(true, true, 12.);
    assert!(fresh.angle_between(cold) < 0.002, "{fresh:?} vs {cold:?}");
}

#[test]
fn traversal_preserves_local_trs_and_sub_ulp_delta_across_rebase() {
    for x in [16_777_216.0, 100_000_000.0] {
        for rotated in [false, true] {
            let mut app = app();
            let shift = Vec3::X * x;
            let mut parent = Transform::from_translation(shift);
            if rotated {
                parent.rotation = Quat::from_rotation_y(0.74);
                parent.scale = Vec3::new(1.3, 2., 0.75);
            }
            let local = Transform::from_xyz(1., 0.25, -0.5)
                .with_rotation(Quat::from_rotation_x(0.41))
                .with_scale(Vec3::new(0.7, 2., 3.));
            let warp = MotionWarp3d::traversal(
                1.,
                2.,
                Transform::from_translation(shift),
                shift + 8. * Vec3::X,
                0.,
            );
            let world = app.world_mut().unwrap();
            let p = world.spawn(parent).id();
            let child = world.spawn((ChildOf(p), local, warp)).id();
            for _ in 0..3 {
                tick(&mut app);
                assert_eq!(*app.world().get::<Transform>(child).unwrap(), local);
            }
            app.world_mut()
                .unwrap()
                .get_mut::<MotionWarp3d>(child)
                .unwrap()
                .current_time = 1.5;
            let expected =
                local.translation + parent.affine().inverse().transform_vector3(4. * Vec3::X);
            for i in 0..4 {
                if i == 2 {
                    app.world_mut()
                        .unwrap()
                        .spawn((FloatingOrigin3d, Transform::from_translation(shift)));
                }
                tick(&mut app);
                if i == 2 {
                    assert_eq!(
                        app.world().resource::<WorldOriginOffset3d>().last_delta,
                        shift
                    );
                }
                let result = app.world().get::<Transform>(child).unwrap();
                assert!(
                    result.translation.distance(expected) < 1e-5,
                    "{result:?} vs {expected:?}"
                );
                assert_eq!(result.rotation, local.rotation);
                assert_eq!(result.scale, local.scale);
            }
            app.world_mut()
                .unwrap()
                .get_mut::<MotionWarp3d>(child)
                .unwrap()
                .current_time = 1.;
            tick(&mut app);
            assert_eq!(*app.world().get::<Transform>(child).unwrap(), local);
        }
    }
}

#[test]
fn look_at_resumes_limiting_from_the_unlimited_output() {
    let mut app = app();
    let owner = app
        .world_mut()
        .unwrap()
        .spawn(LookAtIk3d {
            max_angular_speed_rad_per_sec: Some(1.),
            ..LookAtIk3d::new(Vec3::X)
        })
        .id();
    tick(&mut app);
    {
        let mut c = app
            .world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(owner)
            .unwrap();
        c.max_angular_speed_rad_per_sec = None;
        c.target = Vec3::NEG_X;
    }
    tick(&mut app);
    let unlimited = rotation(&app, owner);
    assert!((unlimited * Vec3::NEG_Z).distance(Vec3::NEG_X) < 1e-4);
    {
        let mut c = app
            .world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(owner)
            .unwrap();
        c.max_angular_speed_rad_per_sec = Some(1.);
        c.target = Vec3::NEG_Z;
    }
    for i in 1..=3 {
        tick(&mut app);
        assert!((rotation(&app, owner).angle_between(unlimited) - i as f32 / 60.).abs() < 0.001);
    }
}

#[test]
fn node_constraint_recaptures_reinserted_transforms_but_keeps_rest_across_weight_edits() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let source = world.spawn(Transform::IDENTITY).id();
    let destination = world.spawn(Transform::IDENTITY).id();
    let c = world
        .spawn(NodeConstraint3d::rotation(source, destination, 1.))
        .id();
    tick(&mut app);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .rotation = Quat::from_rotation_y(0.8);
    tick(&mut app);
    assert!(rotation(&app, destination).angle_between(Quat::from_rotation_y(0.8)) < 0.001);
    app.world_mut()
        .unwrap()
        .get_mut::<NodeConstraint3d>(c)
        .unwrap()
        .weight = 0.5;
    tick(&mut app);
    assert!(rotation(&app, destination).angle_between(Quat::from_rotation_y(0.4)) < 0.001);
    app.world_mut()
        .unwrap()
        .entity_mut(source)
        .remove::<Transform>()
        .insert(Transform::from_rotation(Quat::from_rotation_x(0.72)));
    tick(&mut app);
    assert!(rotation(&app, destination).angle_between(Quat::IDENTITY) < 0.001);
    let rest = Quat::from_rotation_z(0.6);
    app.world_mut()
        .unwrap()
        .entity_mut(destination)
        .remove::<Transform>()
        .insert(Transform::from_rotation(rest));
    tick(&mut app);
    assert!(rotation(&app, destination).angle_between(rest) < 0.001);
}

#[test]
fn two_bone_chain_replacement_and_reinsertion_forget_the_old_bend() {
    fn run(replace: bool, reinsert: bool) -> Quat {
        let mut app = app();
        let mut chain = || {
            let world = app.world_mut().unwrap();
            let root = world.spawn(Transform::IDENTITY).id();
            let mid = world
                .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
                .id();
            let tip = world
                .spawn((Transform::from_translation(Vec3::X), ChildOf(mid)))
                .id();
            (root, TwoBoneIk3d::new(root, mid, tip, Vec3::X))
        };
        let (first, old) = chain();
        let (root, second) = if replace { chain() } else { (first, old) };
        let owner = app
            .world_mut()
            .unwrap()
            .spawn(old.with_pole(IkPole3d::WorldPosition(Vec3::Z)))
            .id();
        tick(&mut app);
        let mut e = app.world_mut().unwrap().entity_mut(owner);
        if reinsert {
            e.remove::<TwoBoneIk3d>();
        }
        e.insert(second.with_pole(IkPole3d::WorldPosition(Vec3::X)));
        tick(&mut app);
        rotation(&app, root)
    }
    let previous = run(false, false);
    let rebound = run(true, false);
    let reinserted = run(false, true);
    assert!(previous.angle_between(rebound) > 0.3);
    assert!(rebound.angle_between(reinserted) < 0.001);
}

#[test]
fn traversal_returns_from_large_world_to_exact_unit_target() {
    let mut app = app();
    let start = Transform::from_xyz(100_000_000., 0., 0.);
    let mut warp = MotionWarp3d::traversal(0., 1., start, Vec3::X, 0.);
    warp.current_time = 1.;
    let entity = app.world_mut().unwrap().spawn((start, warp)).id();
    tick(&mut app);
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation,
        Vec3::X
    );
}
