use nara_animation::{
    AngleLimit2d, AnimationPlayer, AnimationPlugin, BendDirection2d, Easing, FabrikIk2d,
    IkTarget2d, KeyframeValue, Pose2dPlugin, PropertyAnimationClip, PropertyKeyframe,
    PropertyPlaybackMode, PropertyTrack, SimClock, SpringBone2d, SpringBone2dState,
    SpringCollider2d, TwoBoneIk2d,
};
use nara_app::{App, CoreStage};
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Vec2, Vec3};
use nara_ecs::Entity;
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};
use std::{
    f32::consts::{FRAC_PI_2, PI},
    time::Duration,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Pose2dPlugin)).unwrap();
    app
}
fn chain(app: &mut App, bones: usize) -> Vec<Entity> {
    let w = app.world_mut().unwrap();
    let mut nodes = vec![w.spawn(Transform::IDENTITY).id()];
    for i in 0..bones {
        nodes.push(
            w.spawn((Transform::from_xy(1., 0.), ChildOf(nodes[i])))
                .id(),
        );
    }
    nodes
}
fn tick(app: &mut App) {
    app.update_with_delta(Duration::from_secs_f64(1. / 60.))
        .unwrap();
}
fn point(app: &App, e: Entity) -> Vec2 {
    app.world()
        .get::<GlobalTransform>(e)
        .unwrap()
        .translation()
        .truncate()
}
fn angle(app: &App, e: Entity) -> f32 {
    app.world().get::<Transform>(e).unwrap().z_angle()
}
fn near(a: f32, b: f32) {
    assert!((a - b).abs() < 1e-4, "{a} vs {b}");
}
fn check_lengths(app: &App, nodes: &[Entity]) {
    for pair in nodes.windows(2) {
        near(point(app, pair[0]).distance(point(app, pair[1])), 1.);
    }
}

#[test]
fn analytic_reach_preserves_world_bend_under_mirrored_parents_and_fixed_relays() {
    for scale in [-1., 1.] {
        for (bend, sign) in [
            (BendDirection2d::Clockwise, -1.),
            (BendDirection2d::CounterClockwise, 1.),
        ] {
            let mut app = app();
            let j = chain(&mut app, 2);
            let w = app.world_mut().unwrap();
            let parent = w
                .spawn(
                    Transform::from_xy(4., 2.)
                        .with_rotation_z(0.45)
                        .with_scale(Vec3::new(scale, 1., 1.)),
                )
                .id();
            w.entity_mut(j[0]).insert(ChildOf(parent));
            let relay = w.spawn(ChildOf(j[0])).id();
            w.entity_mut(j[1]).insert(ChildOf(relay));
            let target = Vec2::new(5.2, 2.);
            w.spawn(TwoBoneIk2d {
                bend,
                ..TwoBoneIk2d::new(j[0], j[1], j[2], target)
            });
            tick(&mut app);
            near(point(&app, j[2]).distance(target), 0.);
            near(point(&app, j[1]).y, 2. - 0.8 * sign);
            check_lengths(&app, &j);
        }
    }
}

#[test]
fn weights_blend_locally_without_feedback_and_limits_clamp_before_blending() {
    let mut app = app();
    let j = chain(&mut app, 2);
    let owner = app
        .world_mut()
        .unwrap()
        .spawn(TwoBoneIk2d::new(j[0], j[1], j[2], Vec2::new(-1., 1.)))
        .id();
    for weight in [0., 0.5, 0.5, 1.] {
        app.world_mut()
            .unwrap()
            .get_mut::<TwoBoneIk2d>(owner)
            .unwrap()
            .weight = weight;
        tick(&mut app);
        for &joint in &j[..2] {
            near(angle(&app, joint), weight * FRAC_PI_2);
        }
    }
    {
        let mut s = app
            .world_mut()
            .unwrap()
            .get_mut::<TwoBoneIk2d>(owner)
            .unwrap();
        s.root_limit = Some(AngleLimit2d {
            min: -0.1,
            max: 0.3,
        });
        s.mid_limit = Some(AngleLimit2d {
            min: -0.2,
            max: 0.4,
        });
    }
    tick(&mut app);
    near(angle(&app, j[0]), 0.3);
    near(angle(&app, j[1]), 0.4);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<TwoBoneIk2d>();
    tick(&mut app);
    near(angle(&app, j[0]), 0.);
    near(angle(&app, j[1]), 0.);
}

#[test]
fn shortest_arc_crosses_pi_and_reach_eases_out_without_stretching() {
    let mut app = app();
    let j = chain(&mut app, 2);
    let w = app.world_mut().unwrap();
    w.entity_mut(j[0])
        .insert(Transform::from_rotation_z(PI - 0.1));
    let owner = w
        .spawn(TwoBoneIk2d {
            weight: 0.5,
            ..TwoBoneIk2d::new(j[0], j[1], j[2], Vec2::from_angle(-PI + 0.1) * 3.)
        })
        .id();
    tick(&mut app);
    near(angle(&app, j[0]).abs(), PI);
    let mut previous = 0.;
    for distance in [1.5, 1.9, 2., 2.1, 4.] {
        {
            let mut s = app
                .world_mut()
                .unwrap()
                .get_mut::<TwoBoneIk2d>(owner)
                .unwrap();
            s.target = (Vec2::X * distance).into();
            s.weight = 1.;
            s.soften = 0.2;
        }
        tick(&mut app);
        let x = point(&app, j[2]).x;
        assert!(x > previous && x <= 2. && x <= distance + 1e-5);
        if distance == 2. {
            assert!(x > 1.8 && x < 1.99);
        }
        previous = x;
        check_lengths(&app, &j);
    }
}

#[test]
fn inner_and_outer_reach_and_invalid_inputs_are_safe() {
    let mut app = app();
    let j = chain(&mut app, 2);
    let w = app.world_mut().unwrap();
    w.entity_mut(j[2]).insert(Transform::from_xy(2., 0.));
    let owner = w.spawn(TwoBoneIk2d::new(j[0], j[1], j[2], Vec2::ZERO)).id();
    for (target, distance) in [
        (Vec2::ZERO, 1.),
        (Vec2::Y * 0.2, 1.),
        (Vec2::Y * 9., 3.),
        (Vec2::NAN, 3.),
    ] {
        app.world_mut()
            .unwrap()
            .get_mut::<TwoBoneIk2d>(owner)
            .unwrap()
            .target = target.into();
        tick(&mut app);
        near(point(&app, j[2]).length(), distance);
        if target.y > 0. {
            near(point(&app, j[2]).y, distance);
        }
    }
    let w = app.world_mut().unwrap();
    w.entity_mut(j[1]).insert(Transform::IDENTITY);
    w.get_mut::<TwoBoneIk2d>(owner).unwrap().target = Vec2::Y.into();
    w.spawn(FabrikIk2d::new(j.iter().copied(), Vec2::Y));
    tick(&mut app);
    near(angle(&app, j[0]), 0.);
    near(angle(&app, j[1]), 0.);
}

#[test]
fn fabrik_converges_reproducibly_including_collinear_targets() {
    for n in [4, 6] {
        for target in [
            Vec2::new(1.9, 1.3),
            Vec2::new(1.7, 0.),
            Vec2::new(-1., -2.),
            Vec2::Y * (n as f32 - 0.01),
            Vec2::ZERO,
        ] {
            let run = || {
                let mut app = app();
                let j = chain(&mut app, n);
                app.world_mut()
                    .unwrap()
                    .spawn(FabrikIk2d::new(j.iter().copied(), target));
                tick(&mut app);
                let actual = point(&app, j[n]);
                assert!(
                    actual.distance(target) < 1e-3,
                    "{n} {actual:?} != {target:?}"
                );
                check_lengths(&app, &j);
                j.iter()
                    .map(|&e| angle(&app, e).to_bits())
                    .collect::<Vec<_>>()
            };
            assert_eq!(run(), run());
        }
    }
}

#[test]
fn fabrik_extends_and_clamps_each_turn_and_rejects_invalid_chains() {
    let mut app = app();
    let j = chain(&mut app, 4);
    let owner = app
        .world_mut()
        .unwrap()
        .spawn(FabrikIk2d::new(j.iter().copied(), Vec2::Y * 20.))
        .id();
    tick(&mut app);
    near(point(&app, j[4]).distance(Vec2::Y * 4.), 0.);
    {
        let mut s = app
            .world_mut()
            .unwrap()
            .get_mut::<FabrikIk2d>(owner)
            .unwrap();
        s.joint_limits = vec![
            Some(AngleLimit2d {
                min: -0.2,
                max: 0.2
            });
            4
        ];
        s.iterations = 0;
    }
    tick(&mut app);
    for &id in &j[..4] {
        near(angle(&app, id), 0.2);
    }
    check_lengths(&app, &j);
    for invalid in [vec![], vec![j[0]], vec![j[2], j[1]], vec![j[0]; 65]] {
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .insert(FabrikIk2d::new(invalid, Vec2::Y));
        tick(&mut app);
        near(point(&app, j[4]).x, 4.);
    }
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(FabrikIk2d::new(
            j.iter().copied(),
            Vec2::splat(f32::INFINITY),
        ));
    tick(&mut app);
    near(point(&app, j[4]).x, 4.);
}

#[test]
fn spring_sags_sways_recovers_and_survives_hitches() {
    let mut app = app();
    let j = chain(&mut app, 3);
    let owner = app
        .world_mut()
        .unwrap()
        .spawn(SpringBone2d {
            max_angle: Some(0.15),
            ..SpringBone2d::new(j.iter().copied())
        })
        .id();
    for _ in 0..40 {
        tick(&mut app);
    }
    assert!(point(&app, j[3]).y < -0.3);
    for &id in &j {
        assert!(angle(&app, id).abs() <= 0.15001);
    }
    {
        let mut s = app
            .world_mut()
            .unwrap()
            .get_mut::<SpringBone2d>(owner)
            .unwrap();
        s.gravity = Vec2::ZERO;
        s.wind = Vec2::Y * 50.;
    }
    app.update_with_delta(Duration::from_secs(20)).unwrap();
    for _ in 0..30 {
        tick(&mut app);
    }
    check_lengths(&app, &j);
    assert!(angle(&app, j[0]) > 0.1);
    app.world_mut()
        .unwrap()
        .get_mut::<SpringBone2d>(owner)
        .unwrap()
        .wind = Vec2::ZERO;
    for _ in 0..200 {
        tick(&mut app);
    }
    assert!(angle(&app, j[0]).abs() < 0.001, "{}", angle(&app, j[0]));
    assert!(point(&app, j[3]).y.abs() < 0.01, "{:?}", point(&app, j[3]));
}

#[test]
fn contacts_keep_length_even_at_collider_center_and_respect_explicit_selection() {
    for shape in [
        SpringCollider2d::Circle {
            offset: Vec2::ZERO,
            radius: 0.2,
        },
        SpringCollider2d::Capsule {
            a: Vec2::NEG_X * 0.3,
            b: Vec2::X * 0.3,
            radius: 0.2,
        },
    ] {
        let mut app = app();
        let j = chain(&mut app, 1);
        let w = app.world_mut().unwrap();
        let collider = w.spawn((Transform::from_xy(1., 0.), shape)).id();
        let owner = w
            .spawn(SpringBone2d {
                tip_length: 0.,
                gravity: Vec2::ZERO,
                collider_radius: 0.1,
                ..SpringBone2d::new(j.iter().copied())
            })
            .id();
        for _ in 0..10 {
            tick(&mut app);
            check_lengths(&app, &j);
            let p = point(&app, j[1]);
            let center = match shape {
                SpringCollider2d::Circle { .. } => Vec2::X,
                _ => Vec2::new(p.x.clamp(0.7, 1.3), 0.),
            };
            assert!(p.distance(center) >= 0.29999, "{shape:?} {p:?}");
        }
        let w = app.world_mut().unwrap();
        let ignored = w.spawn_empty().id();
        w.get_mut::<SpringBone2d>(owner).unwrap().colliders = vec![ignored.into()];
        w.resource_mut::<SpringBone2dState>().reset(owner);
        tick(&mut app);
        near(angle(&app, j[0]), 0.);
        app.world_mut()
            .unwrap()
            .get_mut::<SpringBone2d>(owner)
            .unwrap()
            .colliders = vec![collider.into()];
        tick(&mut app);
        assert!(angle(&app, j[0]).abs() > 0.29);
    }
}

#[test]
fn virtual_tip_reset_teleport_and_rollback_drop_momentum() {
    let mut app = app();
    let root = chain(&mut app, 0)[0];
    let owner = app
        .world_mut()
        .unwrap()
        .spawn(SpringBone2d::new([root]))
        .id();
    tick(&mut app);
    let first = angle(&app, root);
    assert!(first < 0.);
    let checkpoint = app.capture_fixed_timeline().unwrap();
    for _ in 0..10 {
        tick(&mut app);
    }
    assert!(angle(&app, root) < first);
    app.world_mut()
        .unwrap()
        .resource_mut::<SpringBone2dState>()
        .reset(owner);
    tick(&mut app);
    near(angle(&app, root), first);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(root)
        .unwrap()
        .translation
        .x = 100.;
    tick(&mut app);
    near(angle(&app, root), 0.);
    for _ in 0..10 {
        tick(&mut app);
    }
    app.restore_fixed_timeline(&checkpoint).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .insert(Transform::IDENTITY);
    tick(&mut app);
    near(angle(&app, root), first);
}

#[test]
fn animated_target_and_all_three_solvers_publish_in_the_first_frame() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AssetPlugin, AnimationPlugin))
        .unwrap();
    #[cfg(feature = "skeletal-3d")]
    app.add_plugins(nara_animation::PosePostProcessPlugin)
        .unwrap();
    let a = chain(&mut app, 2);
    let b = chain(&mut app, 4);
    let c = chain(&mut app, 1);
    let w = app.world_mut().unwrap();
    let track = PropertyTrack::new(
        None,
        ComponentTypeId::new(Transform::COMPONENT_ID),
        "translation.y".parse().unwrap(),
        vec![PropertyKeyframe::new(
            Duration::ZERO,
            KeyframeValue::F32(1.),
            Easing::Linear,
        )],
    )
    .unwrap();
    let clip = PropertyAnimationClip::new(
        Duration::from_secs(1),
        PropertyPlaybackMode::Once,
        vec![track],
        vec![],
    )
    .unwrap();
    let mut player = AnimationPlayer::new(add_asset(w, clip).unwrap());
    player.clock = SimClock::Virtual;
    let target = w.spawn((Transform::from_xy(1., 0.), player)).id();
    w.spawn(TwoBoneIk2d::new(
        a[0],
        a[1],
        a[2],
        IkTarget2d::Entity(target.into()),
    ));
    w.spawn(FabrikIk2d::new(b.iter().copied(), Vec2::new(2., 1.)));
    w.spawn(SpringBone2d::new([c[0]]));
    tick(&mut app);
    near(point(&app, a[2]).distance(Vec2::ONE), 0.);
    near(point(&app, b[4]).distance(Vec2::new(2., 1.)), 0.);
    assert!(point(&app, c[1]).y < 0.);
    for stage in [
        CoreStage::PreUpdate,
        CoreStage::FixedUpdate,
        CoreStage::Update,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        let report = app.inspect_schedule(stage).unwrap();
        assert!(report.ambiguities.is_empty(), "{:?}", report.ambiguities);
    }
}

#[cfg(feature = "cook")]
#[test]
fn scene_targets_are_local_to_each_cooked_instance() {
    use nara_core::EntityUuid;
    use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
    use nara_scene::{
        PrefabAsset, PrefabInstantiateOptions, ScenePlugin,
        authoring::{SceneDocument, SceneEntity},
        cook::cook_prefab,
        instantiate_prefab_asset_sync,
    };
    let id = |index: u32| -> EntityUuid {
        format!("0193f990-1111-7000-8000-{index:012}")
            .parse()
            .unwrap()
    };
    let mut doc = SceneDocument::new("0193f990-1111-7000-8001-000000000001".parse().unwrap());
    for (i, parent, xy) in [
        (5, None, Vec2::ZERO),
        (1, Some(5), Vec2::ZERO),
        (2, Some(1), Vec2::X),
        (3, Some(2), Vec2::X),
        (4, Some(5), Vec2::ONE),
    ] {
        let mut row = SceneEntity::new(id(i), "node");
        row.parent = parent.map(id);
        row.set(&Transform::from_xy(xy.x, xy.y)).unwrap();
        if i == 5 {
            row.set(&TwoBoneIk2d {
                root: id(1).into(),
                mid: id(2).into(),
                tip: id(3).into(),
                target: id(4).into(),
                ..Default::default()
            })
            .unwrap();
        }
        doc.entities.push(row);
    }
    let catalog =
        ComponentSchemaCatalog::from_components(vec![TwoBoneIk2d::type_schema().unwrap()]).unwrap();
    let asset = "0193f990-1111-7000-8002-000000000001".parse().unwrap();
    let cooked = cook_prefab(asset, &doc, &catalog, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    let prefab = PrefabAsset::from_cooked(cooked.bytes).unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        AnimationPlugin,
        Pose2dPlugin,
    ))
    .unwrap();
    let instances = [-3., 10.].map(|x| {
        instantiate_prefab_asset_sync(
            app.world_mut().unwrap(),
            asset,
            &prefab,
            PrefabInstantiateOptions::default().with_transform(Transform::from_xy(x, 0.)),
        )
        .unwrap()
    });
    tick(&mut app);
    for (i, instance) in instances.iter().enumerate() {
        let w = app.world();
        let s = w.get::<TwoBoneIk2d>(instance.root).unwrap();
        let tip = s.tip.resolve(w, instance.root).unwrap();
        let IkTarget2d::Entity(target) = s.target else {
            panic!()
        };
        let target = target.resolve(w, instance.root).unwrap();
        let other = instances[1 - i].root;
        let other_tip = w
            .get::<TwoBoneIk2d>(other)
            .unwrap()
            .tip
            .resolve(w, other)
            .unwrap();
        assert_ne!(tip, other_tip);
        near(point(&app, tip).distance(point(&app, target)), 0.);
    }
}

#[test]
fn spring_fixed_substeps_match_across_frame_rates_and_reinsertions() {
    let run = |frames, ms| {
        let mut app = app();
        let j = chain(&mut app, 1);
        let owner = app
            .world_mut()
            .unwrap()
            .spawn(SpringBone2d::new([j[0]]))
            .id();
        for _ in 0..frames {
            app.update_with_delta(Duration::from_millis(ms)).unwrap();
        }
        let result = angle(&app, j[0]);
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .remove::<SpringBone2d>()
            .insert(SpringBone2d::new([j[0]]));
        app.update_with_delta(Duration::ZERO).unwrap();
        near(angle(&app, j[0]), 0.);
        result
    };
    assert_eq!(run(10, 20), run(4, 50));
}

#[test]
fn overflowing_spring_force_does_not_poison_the_next_frame() {
    let mut app = app();
    let joints = chain(&mut app, 2);
    let owner = app
        .world_mut()
        .unwrap()
        .spawn(SpringBone2d {
            gravity: Vec2::splat(f32::MAX),
            wind: Vec2::splat(f32::MAX),
            ..SpringBone2d::new(joints.iter().copied())
        })
        .id();
    tick(&mut app);
    assert_eq!(point(&app, joints[2]), Vec2::X * 2.);
    let mut spring = app
        .world_mut()
        .unwrap()
        .get_mut::<SpringBone2d>(owner)
        .unwrap();
    spring.gravity = -Vec2::Y * 40.;
    spring.wind = Vec2::ZERO;
    tick(&mut app);
    check_lengths(&app, &joints);
    assert!(point(&app, joints[2]).y < 0.);
}
