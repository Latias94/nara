use nara_animation::{
    AutoSpringRuleSet, LocalWindKind::*, LocalWindVolume3d, PosePostProcessPlugin, SpringBone3d,
    SpringCollider3d, build_spring_rig_from_joints, sample_combined_wind,
};
use nara_app::App;
use nara_asset::model::SkeletonJoint;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_ecs::World;
use nara_scene::{
    WorldWind3d,
    spatial::{ChildOf, SpatialPlugin, Transform},
};
use std::time::Duration;

fn joint(name: &str, parent: Option<u32>) -> SkeletonJoint {
    SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: Affine3A::from_translation(Vec3::Y * 0.25),
        inverse_bind: Affine3A::IDENTITY,
    }
}

#[test]
fn unsorted_cape_fork_and_banner_bind_disjoint_runs_in_palette_order() {
    let mut rules = AutoSpringRuleSet::standard_tactical_defaults();
    let mut custom = rules.springs[1].clone();
    custom.prefix = "CaPe_".into();
    custom.wind_sensitivity = 7.;
    custom.max_angle = 0.7;
    rules.springs.push(custom);
    let joints = [
        joint("cape_l_end", Some(4)),
        joint("CAPE_A", None),
        joint("Cape_fork", Some(1)),
        joint("cape_r", Some(2)),
        joint("cape_l", Some(2)),
        joint("cape_r_end", Some(3)),
        joint("Rig:Banner_0", None),
        joint("BaNNER_1", Some(6)),
        joint("banner_2", Some(7)),
        joint("tassel_single", None),
    ];
    let report = build_spring_rig_from_joints(&joints, &rules);
    assert!(report.error.is_none());
    assert_eq!(
        report.rig(),
        build_spring_rig_from_joints(&joints, &rules).rig()
    );
    let bones: Vec<Vec<_>> = report
        .rig()
        .springs
        .iter()
        .map(|s| s.joints.iter().map(|j| j.bone).collect())
        .collect();
    assert_eq!(bones, [vec![1, 2], vec![3, 5], vec![4, 0], vec![6, 7, 8]]);
    assert_eq!(report.unbound_joints, [9]);
    let mut world = World::new();
    let palette: Vec<_> = joints.iter().map(|_| world.spawn_empty().id()).collect();
    assert!(report.spring(0, &palette[..2]).is_none());
    let spring = report.spring(2, &palette).unwrap();
    assert_eq!(spring.wind_sensitivity, 7.);
    assert_eq!(spring.max_angle, 0.7);
    assert_eq!(spring.joints[1].live_entity(), Some(palette[0]));
    assert_ne!(
        report.spring(3, &palette).unwrap().stiffness,
        spring.stiffness
    );
}

#[test]
fn humanoid_pairs_use_child_local_offsets_and_scope_collisions_to_the_skin() {
    let joints = [
        joint("mixamorig:Hips", None),
        joint("spine", Some(0)),
        joint("Chest", Some(1)),
        joint("head", Some(2)),
        joint("thigh.L", Some(0)),
        joint("calf.L", Some(4)),
        joint("RightUpLeg", Some(0)),
        joint("RightLeg", Some(6)),
        joint("hair_a", Some(3)),
        joint("hair_b", Some(8)),
    ];
    let mut rules = AutoSpringRuleSet::standard_tactical_defaults();
    let report = build_spring_rig_from_joints(&joints, &rules);
    assert_eq!(report.rig().colliders.len(), 5);
    assert_eq!(report.rig().springs[0].collider_groups, [0]);
    let mut world = World::new();
    let palette: Vec<_> = joints.iter().map(|_| world.spawn_empty().id()).collect();
    let spring = report.spring(0, &palette).unwrap();
    assert_eq!(spring.colliders.len(), 5);
    for (index, bone) in [0, 1, 3, 4, 6].into_iter().enumerate() {
        let (entity, shape) = report.collider(index, &palette).unwrap();
        assert_eq!(entity, palette[bone]);
        assert_eq!(spring.colliders[index].live_entity(), Some(entity));
        if bone == 3 {
            assert!(matches!(shape, SpringCollider3d::Sphere { .. }));
        } else {
            assert!(
                matches!(shape,SpringCollider3d::Capsule { start, end, .. } if start == Vec3::ZERO && end == Vec3::Y*0.25)
            );
        }
    }
    rules.colliders.clear();
    assert!(
        build_spring_rig_from_joints(&joints, &rules)
            .rig()
            .colliders
            .is_empty()
    );
}

#[test]
fn malformed_hierarchies_and_invalid_rules_never_emit_partial_rigs() {
    let rules = AutoSpringRuleSet::standard_tactical_defaults();
    let valid = [joint("flag_0", None), joint("flag_1", Some(0))];
    let mut bad = valid.clone();
    bad[1].local_transform.translation.y = f32::INFINITY;
    for joints in [
        bad,
        [joint("flag_0", Some(1)), joint("flag_1", Some(0))],
        [joint("flag_0", None), joint("flag_1", Some(u32::MAX))],
    ] {
        let report = build_spring_rig_from_joints(&joints, &rules);
        assert!(report.error.is_some() && report.rig().springs.is_empty());
    }
    for bad in [-0.1, f32::NAN, f32::INFINITY, 4.] {
        let mut invalid = rules.clone();
        invalid.springs[3].max_angle = bad;
        assert!(
            build_spring_rig_from_joints(&valid, &invalid)
                .error
                .is_some()
        );
    }
    let mut invalid = rules;
    invalid.colliders[0].radius = 0.;
    assert!(
        build_spring_rig_from_joints(&valid, &invalid)
            .error
            .is_some()
    );
}

fn gust() -> LocalWindVolume3d {
    LocalWindVolume3d::new(
        DirectionalGust {
            direction: Vec3::X * 2.,
            strength: 8.,
        },
        Vec3::ZERO,
        2.,
    )
}

#[test]
fn smooth_fields_add_to_global_and_vortex_has_a_stable_axis_and_height() {
    let global = WorldWind3d {
        direction: Vec2::X,
        speed: 3.,
        turbulence: 0.,
        gust_strength: 0.,
        ..Default::default()
    };
    let mut fire = LocalWindVolume3d::new(
        UpdraftVortex {
            updraft_speed: 8.,
            swirl_speed: 4.,
        },
        Vec3::ZERO,
        2.,
    );
    fire.max_height = Some(4.);
    let sample = |p| sample_combined_wind(Some(&global), &[fire, gust()], p, 0.);
    assert_eq!(sample(Vec3::ZERO), Vec3::new(11., 8., 0.));
    assert_eq!(sample(Vec3::X), Vec3::new(7., 4., -2.));
    assert_eq!(sample(Vec3::Y * 2.), Vec3::new(3., 4., 0.));
    for p in [Vec3::Y * 4., Vec3::NEG_Y * 2., Vec3::X * 2., Vec3::X * 1e6] {
        assert_eq!(sample(p), Vec3::X * 3.);
    }
    let burst = LocalWindVolume3d::new(RadialBurst { strength: 6. }, Vec3::ZERO, 2.);
    assert_eq!(
        sample_combined_wind(None, &[burst], Vec3::ZERO, 1.),
        Vec3::ZERO
    );
    assert_eq!(
        sample_combined_wind(None, &[burst], Vec3::NEG_Z, 1.),
        Vec3::NEG_Z * 3.
    );
}

#[test]
fn bad_fields_are_isolated_and_turbulence_is_repeatable() {
    let mut volume = gust();
    volume.turbulence_frequency = 1.;
    let sample = |time| sample_combined_wind(None, &[volume], Vec3::ZERO, time);
    assert_eq!(sample(0.25), sample(1.25));
    assert_ne!(sample(0.25), sample(0.75));
    for bad in [
        LocalWindVolume3d {
            enabled: false,
            ..gust()
        },
        LocalWindVolume3d {
            radius: f32::NAN,
            ..gust()
        },
        LocalWindVolume3d {
            max_height: Some(-1.),
            ..gust()
        },
        LocalWindVolume3d {
            kind: RadialBurst {
                strength: f32::INFINITY,
            },
            ..gust()
        },
    ] {
        assert_eq!(
            sample_combined_wind(None, &[bad, gust()], Vec3::ZERO, 0.),
            Vec3::X * 8.
        );
    }
    assert_eq!(sample(f32::INFINITY), Vec3::ZERO);
    assert_eq!(
        sample_combined_wind(None, &[gust()], Vec3::NAN, 0.),
        Vec3::ZERO
    );
}

#[test]
fn local_only_gust_moves_nearby_chain_and_leaves_distant_chain_at_rest() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(gust());
    let roots = [0., 10.].map(|x| {
        let root = world.spawn(Transform::from_xyz(x, 0., 0.)).id();
        let tip = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
            .id();
        world.entity_mut(root).insert(SpringBone3d {
            gravity: Vec3::ZERO,
            wind_sensitivity: 1.,
            ..SpringBone3d::new([root, tip])
        });
        root
    });
    for _ in 0..10 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
    }
    let [near, far] = roots.map(|e| app.world().get::<Transform>(e).unwrap().rotation * Vec3::Y);
    assert!(near.x > 0.001, "{near:?}");
    assert_eq!(far, Vec3::Y);
    let mut bank = nara_animation::TimeScaleBank::default();
    bank.request(nara_animation::HitStopRequest {
        channel: nara_animation::TimeScaleChannel::Actor,
        entity: Some(roots[0]),
        scale: 0.,
        duration_secs: 0.065,
        priority: 1,
    });
    app.world_mut().unwrap().insert_resource(bank);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let held = app.world().get::<Transform>(roots[0]).unwrap().rotation * Vec3::Y;
    assert!(held.distance(near) < 1e-5, "{near:?} -> {held:?}");
}

#[test]
fn sockets_and_tassels_do_not_split_a_continuous_cape() {
    let joints = [
        joint("cape_0", None),
        joint("emblem_socket", Some(0)),
        joint("tassel_0", Some(0)),
        joint("cape_1", Some(0)),
        joint("cape_2", Some(3)),
        joint("tassel_1", Some(2)),
    ];
    let report =
        build_spring_rig_from_joints(&joints, &AutoSpringRuleSet::standard_tactical_defaults());
    let chains: Vec<Vec<_>> = report
        .rig()
        .springs
        .iter()
        .map(|s| s.joints.iter().map(|j| j.bone).collect())
        .collect();
    assert_eq!(chains, [vec![0, 3, 4], vec![2, 5]]);
    assert!(report.unbound_joints.is_empty());
}

#[test]
fn leg_aliases_keep_asymmetric_radii_and_reject_crossed_pairs() {
    use nara_asset::model::SpringColliderShape;
    let mut rules = AutoSpringRuleSet::standard_tactical_defaults();
    for rule in &mut rules.colliders {
        match rule.start.as_str() {
            "thigh_l" => rule.radius = 0.07,
            "thigh_r" => rule.radius = 0.11,
            _ => {}
        }
    }
    let joints = [
        joint("hips", None),
        joint("spine_01", Some(0)),
        joint("thigh_l", None),
        joint("calf_r", Some(2)),
        joint("calf_l", Some(2)),
        joint("r_thigh", None),
        joint("r_calf", Some(5)),
        joint("J_Bip_L_UpperLeg", None),
        joint("J_Bip_L_LowerLeg", Some(7)),
        joint("J_Bip_R_UpperLeg", None),
        joint("J_Bip_R_LowerLeg", Some(9)),
        joint("thigh_r", None),
        joint("l_calf", Some(11)),
        joint("l_thigh", None),
        joint("LeftLeg", Some(13)),
    ];
    let report = build_spring_rig_from_joints(&joints, &rules);
    let pairs: Vec<_> = report
        .rig()
        .colliders
        .iter()
        .map(|c| {
            let SpringColliderShape::Capsule { radius, .. } = c.shape else {
                panic!("expected a capsule")
            };
            (c.bone, radius)
        })
        .collect();
    assert_eq!(
        pairs,
        [
            (0, 0.16),
            (2, 0.07),
            (5, 0.11),
            (7, 0.07),
            (9, 0.11),
            (13, 0.07)
        ]
    );
}

#[test]
fn exported_stiffness_uses_vrm_units_and_runtime_retains_the_original_rate() {
    let mut rules = AutoSpringRuleSet::standard_tactical_defaults();
    let rate = 31.75;
    rules.springs[0].stiffness = rate;
    let report =
        build_spring_rig_from_joints(&[joint("cloth_a", None), joint("cloth_b", Some(0))], &rules);
    let mut world = World::new();
    let palette = [world.spawn_empty().id(), world.spawn_empty().id()];
    assert_eq!(report.spring(0, &palette).unwrap().stiffness, rate);
    for joint in &report.rig().springs[0].joints {
        assert_eq!(joint.stiffness, rate / 60.);
    }
}

#[test]
fn spring_prefix_is_a_local_name_without_namespace_separators() {
    let mut rules = AutoSpringRuleSet::standard_tactical_defaults();
    let joints = [
        joint("Rig|Mix:cloth_a", None),
        joint("Rig|Mix:cloth_b", Some(0)),
    ];
    assert_eq!(
        build_spring_rig_from_joints(&joints, &rules)
            .rig()
            .springs
            .len(),
        1
    );
    for prefix in ["Mix:cloth_", "Rig|cloth_"] {
        rules.springs[0].prefix = prefix.into();
        assert!(matches!(
            build_spring_rig_from_joints(&joints, &rules).error,
            Some(nara_animation::AutoSpringBindError::SpringRule(0))
        ));
    }
}

fn spring_app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    app
}

fn chain(world: &mut World, parent: nara_ecs::Entity, x: f32) -> nara_ecs::Entity {
    let root = world
        .spawn((Transform::from_xyz(x, 0., 0.), ChildOf(parent)))
        .id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
        .id();
    world.entity_mut(root).insert(SpringBone3d {
        gravity: Vec3::ZERO,
        wind_sensitivity: 1.,
        ..SpringBone3d::new([root, tip])
    });
    root
}

fn bend(app: &App, root: nara_ecs::Entity) -> Vec3 {
    app.world().get::<Transform>(root).unwrap().rotation * Vec3::Y
}

fn advance(app: &mut App) {
    for _ in 0..8 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
    }
}

#[test]
fn rebase_shifts_disabled_and_live_volumes_and_keeps_submeter_local_precision() {
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d};
    let mut app = spring_app();
    let world = app.world_mut().unwrap();
    let shift = Vec3::X * 1e8;
    world.spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    let volume = LocalWindVolume3d {
        position: shift,
        ..gust()
    };
    let live = world.spawn(volume).id();
    let disabled = world.spawn((nara_ecs::Disabled, volume)).id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta, shift);
    for e in [live, disabled] {
        assert_eq!(
            world.get::<LocalWindVolume3d>(e).unwrap().position,
            Vec3::ZERO
        );
    }
    world.get_mut::<LocalWindVolume3d>(live).unwrap().position.x = 0.75;
    world.get_mut::<LocalWindVolume3d>(live).unwrap().radius = 0.25;
    let parent = world.spawn(Transform::IDENTITY).id();
    let near = chain(world, parent, 0.75);
    let far = chain(world, parent, 0.25);
    advance(&mut app);
    assert!(bend(&app, near).x > 0.001);
    assert_eq!(bend(&app, far), Vec3::Y);
}

#[test]
fn exempt_and_world_wind_domains_are_isolated_even_through_relays() {
    use nara_scene::{FloatingOrigin3d, spatial::OriginExempt};
    let mut app = spring_app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::IDENTITY).id();
    let exempt = world.spawn((OriginExempt, Transform::IDENTITY)).id();
    let relay = world.spawn(ChildOf(exempt)).id();
    let a = chain(world, parent, 0.);
    let b = chain(world, relay, 0.);
    world.spawn(gust());
    let exempt_volume = world
        .spawn((
            LocalWindVolume3d::new(
                DirectionalGust {
                    direction: Vec3::Z,
                    strength: 8.,
                },
                Vec3::ZERO,
                2.,
            ),
            ChildOf(relay),
        ))
        .id();
    advance(&mut app);
    let (a, b) = (bend(&app, a), bend(&app, b));
    assert!(a.x > 0.001 && a.z.abs() < 1e-6, "{a:?}");
    assert!(b.z > 0.001 && b.x.abs() < 1e-6, "{b:?}");
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(1e8, 0., 0.)));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<LocalWindVolume3d>(exempt_volume)
            .unwrap()
            .position,
        Vec3::ZERO
    );
}

#[test]
fn actor_stop_holds_two_descendant_chains_and_leaves_other_characters_running() {
    use nara_animation::{HitStopRequest, TimeScaleBank, TimeScaleChannel};
    let mut app = spring_app();
    let world = app.world_mut().unwrap();
    world.spawn(gust());
    let actor = world.spawn(Transform::IDENTITY).id();
    let other = world.spawn(Transform::IDENTITY).id();
    let relay = world.spawn(ChildOf(actor)).id();
    let roots = [
        chain(world, actor, 0.),
        chain(world, relay, 0.5),
        chain(world, other, 0.),
    ];
    advance(&mut app);
    let before = roots.map(|e| bend(&app, e));
    let mut bank = TimeScaleBank::default();
    bank.request(HitStopRequest {
        channel: TimeScaleChannel::Actor,
        entity: Some(actor),
        scale: 0.,
        duration_secs: 0.065,
        priority: 2,
    });
    app.world_mut().unwrap().insert_resource(bank);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let after = roots.map(|e| bend(&app, e));
    for i in 0..2 {
        assert!(before[i].x > 0.001 && after[i].distance(before[i]) < 1e-5);
    }
    assert!(after[2].distance(before[2]) > 0.001);
}

#[test]
fn world_scale_drives_wind_phase_independently_of_chain_integration() {
    use nara_animation::{HitStopRequest, TimeScaleBank, TimeScaleChannel};
    let sample = |scale, frequency| {
        let mut app = spring_app();
        let world = app.world_mut().unwrap();
        let mut bank = TimeScaleBank::default();
        bank.request(HitStopRequest {
            channel: TimeScaleChannel::World,
            entity: None,
            scale,
            duration_secs: 1.,
            priority: 0,
        });
        world.insert_resource(bank);
        world.spawn(LocalWindVolume3d {
            turbulence_frequency: frequency,
            ..gust()
        });
        let parent = world.spawn(Transform::IDENTITY).id();
        let root = chain(world, parent, 0.);
        advance(&mut app);
        bend(&app, root)
    };
    let steady = sample(1., 0.);
    assert!(steady.x > 0.001);
    assert_eq!(sample(0., 2.), steady);
    assert_eq!(sample(0.5, 2.), sample(1., 1.));
    assert_ne!(sample(1., 2.), steady);
}
