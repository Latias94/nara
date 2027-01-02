use super::*;
use nara_ecs::Schedule;
use nara_scene::spatial::{ChildOf, Visibility, propagate_spatial, register_spatial};

#[test]
fn spotlight_outline_has_world_space_rays_arc_and_inner_hint() {
    let origin = Vec2::new(3.0, 4.0);
    let pose = GlobalTransform::from_transform(
        Transform::from_rotation_z(std::f32::consts::FRAC_PI_2)
            .with_translation(origin.extend(0.0))
            .with_scale(Vec2::splat(2.0).extend(1.0)),
    );
    let light = SpotLight2d {
        radius: 2.0,
        ..Default::default()
    };
    let mut lines = Vec::new();
    light.outline(&pose, |from, to| lines.push((from, to)));
    assert_eq!(lines.len(), 28);
    assert_eq!(lines[0].0, origin);
    assert_eq!(lines[1].0, lines[0].1);
    assert!(lines[12].1.abs_diff_eq(origin + Vec2::Y * 2.0, 1e-5));
    assert_eq!(lines[25], (origin, lines[24].1));
    assert!((lines[26].1.distance(origin) - 1.2).abs() < 1e-5);
    SpotLight2d {
        enabled: false,
        ..light
    }
    .outline(&pose, |_, _| panic!("disabled cone"));
}

#[test]
fn lighting_capture_sees_new_archetypes_and_worlds() {
    let mut first = World::new();
    first.spawn((PointLight2d::default(), InheritedVisibility::VISIBLE));
    let before = capture_lighting_2d(&first).unwrap();
    assert_eq!(before.point_lights().len(), 1);
    first.spawn((
        PointLight2d::default(),
        InheritedVisibility::VISIBLE,
        LightOccluder2d::default(),
    ));
    let after = capture_lighting_2d(&first).unwrap();
    assert_eq!(after.point_lights().len(), 2);
    assert_eq!(after.occluders().len(), 1);
    assert_eq!(before.point_lights().len(), 1);

    let mut second = World::new();
    assert!(capture_lighting_2d(&second).is_none());
    second.spawn((SpotLight2d::default(), InheritedVisibility::VISIBLE));
    let after_switch = capture_lighting_2d(&second).unwrap();
    assert_eq!(after_switch.spot_lights().len(), 1);
    assert!(after_switch.point_lights().is_empty());
    assert_eq!(capture_lighting_2d(&first).unwrap().point_lights().len(), 2);
}

fn spatial_schedule(world: &mut World) -> Schedule {
    register_spatial(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule
}

#[test]
fn overlap_uses_distance_to_the_nearest_point_including_tangency() {
    let blocker = ExtractedLightOccluder2d::rect(Vec2::new(3.0, 4.0), Vec2::new(5.0, 6.0));
    for (position, radius, overlaps) in [
        (Vec2::new(4.0, 5.0), 0.5, true),
        (Vec2::new(2.0, 5.0), 1.0, true),
        (Vec2::ZERO, 5.0, true),
        (Vec2::ZERO, f32::from_bits(5.0_f32.to_bits() - 1), false),
    ] {
        assert_eq!(
            blocker.overlaps_light(ExtractedPointLight2d {
                position,
                radius,
                radiance: Vec3::ONE,
                shadow: LightShadow2d::default(),
            }),
            overlaps,
            "position {position:?}, radius {radius}"
        );
    }
}

#[test]
fn overlap_handles_extreme_finite_distances() {
    for (radius, corner) in [
        (f32::from_bits(1), f32::from_bits(1)),
        (f32::MAX, f32::MAX * 0.75),
    ] {
        let blocker =
            ExtractedLightOccluder2d::rect(Vec2::splat(corner), Vec2::splat(corner.next_up()));
        assert!(!blocker.overlaps_light(ExtractedPointLight2d {
            position: Vec2::ZERO,
            radius,
            radiance: Vec3::ONE,
            shadow: LightShadow2d::default(),
        }));
    }
}

#[test]
fn diagonal_misses_leave_room_for_a_blocker_later_in_entity_order() {
    let mut world = World::new();
    world.spawn(PointLight2d {
        radius: 5.0,
        ..Default::default()
    });
    let mut blockers: Vec<_> = (0..=MAX_LIGHT_OCCLUDERS)
        .map(|_| {
            world
                .spawn(LightOccluder2d {
                    half_extents: Vec2::splat(0.5),
                })
                .id()
        })
        .collect();
    blockers.sort_unstable_by_key(|id| id.to_bits());
    let last = blockers.pop().unwrap();
    for blocker in blockers {
        world
            .entity_mut(blocker)
            .insert(Transform::from_xy(4.5, 4.5));
    }
    world.entity_mut(last).insert(Transform::from_xy(2.0, 0.0));
    spatial_schedule(&mut world).run(&mut world);

    let snapshot = capture_lighting_2d(&world).unwrap();
    assert_eq!(
        snapshot.occluders(),
        &[
            ExtractedLightOccluder2d::rect(Vec2::new(1.5, -0.5), Vec2::new(2.5, 0.5))
                .with_metadata(CasterMetadata2d {
                    owner: Some(last),
                    ..Default::default()
                })
        ]
    );
}

#[test]
fn neutral_ambient_hidden_lights_and_invalid_inputs_skip_lighting() {
    let mut world = World::new();
    assert!(capture_lighting_2d(&world).is_none());
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(1.0, f32::INFINITY, 0.0),
    }));
    let hidden = world.spawn((Transform::default(), Visibility::Hidden)).id();
    world.spawn((PointLight2d::default(), ChildOf(hidden)));
    world.spawn(PointLight2d {
        radius: f32::NAN,
        ..Default::default()
    });
    world.spawn(PointLight2d {
        color: Color::BLACK,
        ..Default::default()
    });
    world.spawn(LightOccluder2d::default());
    spatial_schedule(&mut world).run(&mut world);
    assert!(capture_lighting_2d(&world).is_none());

    world.resource_mut::<LightingDefaults2d>().0.ambient = Color::rgba(-1.0, 0.25, 2.0, f32::NAN);
    let ambient_only = capture_lighting_2d(&world).unwrap();
    assert_eq!(ambient_only.ambient(), Vec3::new(0.0, 0.25, 2.0));
    assert!(ambient_only.point_lights().is_empty());
    assert!(ambient_only.occluders().is_empty());
}

#[test]
fn black_mix_remains_an_active_light_for_all_light_kinds() {
    let mut world = World::new();
    let mix = LightInfluence2d {
        blend_mode: LightBlendMode2d::Mix,
        ..Default::default()
    };
    world.spawn((PointLight2d::default().with_color(Color::BLACK), mix));
    world.spawn((SpotLight2d::default().with_color(Color::BLACK), mix));
    world.spawn((DirectionalLight2d::default().with_color(Color::BLACK), mix));
    world.spawn((PointLight2d::default().with_intensity(0.0), mix));
    world.spawn((SpotLight2d::default().with_intensity(0.0), mix));
    world.spawn((DirectionalLight2d::default().with_intensity(0.0), mix));
    spatial_schedule(&mut world).run(&mut world);

    let snapshot = capture_lighting_2d(&world).unwrap();
    let selected = snapshot.selected_lights(2, 1);
    assert_eq!(selected.locals.len(), 2);
    assert_eq!(selected.directionals.len(), 1);
    assert_eq!(snapshot.point_lights()[0].radiance, Vec3::ZERO);
    assert_eq!(snapshot.spot_lights()[0].light.radiance, Vec3::ZERO);
    assert_eq!(snapshot.directional_lights()[0].radiance, Vec3::ZERO);
    assert_eq!(snapshot.stats().point_lights.submitted, 1);
    assert_eq!(snapshot.stats().spot_lights.submitted, 1);
    assert_eq!(snapshot.stats().directional_lights.submitted, 1);
}

#[test]
fn sideways_pose_keeps_valid_light_ranges_and_axes_but_rejects_collapsed_geometry() {
    use nara_core::Quat;

    let pose = Transform::from_xy(2.0, -3.0).with_rotation(Quat::from_xyzw(0.5, 0.5, 0.5, 0.5));
    let spot = SpotLight2d::default().with_direction(Vec2::X);
    let sun = DirectionalLight2d {
        direction: Vec2::X,
        ..Default::default()
    };
    let mut world = World::new();
    world.spawn((
        PointLight2d::default(),
        spot,
        sun,
        LightOccluder2d::rect(Vec2::ONE),
        pose,
    ));
    world.spawn((
        PointLight2d::default().with_radius(0.0),
        spot.with_direction(Vec2::Y),
        DirectionalLight2d {
            direction: Vec2::Y,
            ..sun
        },
        pose,
    ));
    spatial_schedule(&mut world).run(&mut world);

    let snapshot = capture_lighting_2d(&world).unwrap();
    let [point] = snapshot.point_lights() else {
        panic!("one finite positive range")
    };
    let [spot] = snapshot.spot_lights() else {
        panic!("one finite projected spot axis")
    };
    let [sun] = snapshot.directional_lights() else {
        panic!("one finite projected sun axis")
    };
    assert_eq!(point.position, pose.xy());
    assert_eq!(point.radius, PointLight2d::default().radius);
    assert_eq!(spot.direction, Vec2::Y);
    assert_eq!(sun.direction, Vec2::Y);
    assert!(snapshot.occluders().is_empty());

    #[cfg(feature = "debug-draw")]
    {
        use nara_render_core::DebugDraw2d;
        let mut overlay = DebugDraw2d::default();
        crate::debug_draw::lights_2d(&mut overlay, &world, Color::WHITE);
        let mut expected = DebugDraw2d::default();
        expected.circle(pose.xy(), point.radius, Color::WHITE);
        SpotLight2d::default()
            .with_direction(Vec2::X)
            .outline(&GlobalTransform::from(pose), |from, to| {
                expected.line(from, to, Color::WHITE)
            });
        assert_eq!(overlay.lines(), expected.lines());
    }
}

#[test]
fn capture_freezes_propagated_positions_bounds_and_visibility() {
    let mut world = World::new();
    let parent = world
        .spawn(Transform {
            translation: Vec2::new(10.0, 20.0).extend(0.0),
            rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            scale: Vec2::new(-2.0, 3.0).extend(1.0),
        })
        .id();
    world.spawn((
        PointLight2d {
            color: Color::rgb(f32::MAX, 0.5, -1.0),
            intensity: 2.0,
            radius: 30.0,
        },
        Transform::from_xy(2.0, 1.0),
        ChildOf(parent),
    ));
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(2.0, 1.0),
        },
        ChildOf(parent),
    ));
    world.spawn((
        LightOccluder2d::default(),
        Transform::from_xy(1000.0, 1000.0),
    ));
    world.spawn(LightOccluder2d {
        half_extents: Vec2::ZERO,
    });
    let hidden = world.spawn((Transform::default(), Visibility::Hidden)).id();
    world.spawn((LightOccluder2d::default(), ChildOf(hidden)));

    let mut schedule = spatial_schedule(&mut world);
    schedule.run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [light] = snapshot.point_lights() else {
        panic!("one visible light")
    };
    assert!(light.position.abs_diff_eq(Vec2::new(7.0, 16.0), 1e-5));
    assert_eq!(light.radius, 30.0);
    assert_eq!(light.radiance, Vec3::new(MAX_HDR_CHANNEL, 1.0, 0.0));
    let [occluder] = snapshot.occluders() else {
        panic!("one visible, relevant blocker")
    };
    assert!(occluder.min.abs_diff_eq(Vec2::new(7.0, 16.0), 1e-5));
    assert!(occluder.max.abs_diff_eq(Vec2::new(13.0, 24.0), 1e-5));

    world.entity_mut(parent).insert(Visibility::Hidden);
    schedule.run(&mut world);
    assert!(capture_lighting_2d(&world).is_none());
    assert_eq!(snapshot.point_lights().len(), 1);
    assert_eq!(snapshot.occluders().len(), 1);
}

#[test]
fn occluder_and_light_caps_follow_entity_order_across_archetypes() {
    assert_eq!((MAX_LIGHTS_2D, MAX_LIGHT_OCCLUDERS), (1024, 1024));
    let mut world = World::new();
    let mut lights = Vec::new();
    for index in 0..MAX_LIGHTS_2D + 4 {
        let x = index as f32;
        let mut entity = world.spawn((PointLight2d::default(), Transform::from_xy(x, 0.0)));
        if index % 2 == 0 {
            entity.insert(Visibility::Visible);
        }
        lights.push((entity.id().to_bits(), x));
    }
    let mut blockers = Vec::new();
    for index in 0..2 * MAX_LIGHT_OCCLUDERS + 4 {
        let x = index as f32;
        let mut entity =
            world.spawn((LightOccluder2d::default(), Transform::from_xy(x * 0.5, 0.0)));
        if index % 2 == 0 {
            entity.insert(Visibility::Visible);
        }
        blockers.push((entity.id().to_bits(), x));
    }
    spatial_schedule(&mut world).run(&mut world);
    lights.sort_unstable_by_key(|(id, _)| *id);
    blockers.sort_unstable_by_key(|(id, _)| *id);

    let snapshot = capture_lighting_2d(&world).unwrap();
    assert_eq!(snapshot.point_lights().len(), MAX_LIGHTS_2D);
    let stats = snapshot.stats();
    assert_eq!(stats.point_lights.submitted, MAX_LIGHTS_2D + 4);
    assert_eq!(stats.point_lights.applied, MAX_LIGHTS_2D);
    assert_eq!(stats.point_lights.dropped(), 4);
    assert_eq!(stats.occluders.submitted, 2 * MAX_LIGHT_OCCLUDERS + 4);
    assert_eq!(stats.occluders.applied, MAX_LIGHT_OCCLUDERS);
    assert_eq!(stats.occluders.dropped(), MAX_LIGHT_OCCLUDERS + 4);
    for (light, (_, x)) in snapshot.point_lights().iter().zip(lights) {
        assert_eq!(light.position.x, x);
    }
    assert_eq!(snapshot.occluders().len(), MAX_LIGHT_OCCLUDERS);
    for (blocker, (_, x)) in snapshot.occluders().iter().zip(blockers) {
        assert_eq!(blocker.min.x, x * 0.5 - 16.0);
    }
}

#[test]
fn view_selection_prefers_viewport_overlap_then_center_distance_minus_radius() {
    use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

    let mut world = World::new();
    for index in 0..MAX_LIGHTS_2D + 4 {
        world.spawn((
            PointLight2d {
                radius: 1.0,
                ..Default::default()
            },
            Transform::from_xy(200.0 + index as f32, 0.0),
        ));
    }
    let edge = Vec2::new(4.5, 0.0);
    let center = Vec2::new(0.0, 1.0);
    let large = Vec2::new(6.0, 0.0);
    for (position, radius) in [
        (edge, 1.0),
        (center, 0.5),
        (large, 8.0),
        (Vec2::new(0.0, 2.5), 0.1),
    ] {
        world.spawn((
            PointLight2d {
                radius,
                ..Default::default()
            },
            Transform::from_translation(position.extend(0.0)),
        ));
    }
    let camera = world.spawn_empty().id();
    let viewport = ViewportRect::new(0, 0, 200, 100).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap(),
        0,
        None,
    );
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
    assert_eq!(snapshot.point_lights().len(), MAX_LIGHTS_2D);
    let nearest: Vec<_> = snapshot.point_lights()[..3]
        .iter()
        .map(|light| light.position)
        .collect();
    assert_eq!(nearest, [large, center, edge]);

    let far_view = ExtractedView {
        mapping: ViewMapping2d::orthographic(
            nara_core::Mat3::from_translation(Vec2::new(210.0, 0.0)),
            4.0,
            viewport,
        )
        .unwrap()
        .into(),
        ..view
    };
    let far = capture_view_lighting_2d(&world, &far_view).unwrap();
    assert_eq!(far.point_lights()[0].position, Vec2::new(210.0, 0.0));
}

#[test]
fn view_lighting_follows_parallax_emitters_and_blockers() {
    use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

    let mut world = World::new();
    let authored = Vec2::new(50.0, 60.0);
    let layer = world
        .spawn((
            Transform::from_translation(authored.extend(0.0)),
            ParallaxLayer2d {
                factor: Vec2::splat(0.5),
                offset: Vec2::ONE,
            },
        ))
        .id();
    let child = world
        .spawn((
            ChildOf(layer),
            PointLight2d::default(),
            SpotLight2d::default(),
            LightOccluder2d {
                half_extents: Vec2::splat(0.5),
            },
        ))
        .id();
    spatial_schedule(&mut world).run(&mut world);

    let camera = world.spawn_empty().id();
    let viewport = ViewportRect::new(0, 0, 16, 16).unwrap();
    let sources = LightingSources::capture(&world);
    for center in [Vec2::ZERO, Vec2::new(8.0, -4.0)] {
        let mapping =
            ViewMapping2d::orthographic(nara_core::Mat3::from_translation(center), 16.0, viewport)
                .unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_core::RenderLayerMask::DEFAULT,
            RenderTarget::PrimaryWindow,
            viewport,
            mapping,
            0,
            None,
        );
        let snapshot = sources.for_view(&world, &view).unwrap();
        let expected = Vec2::ONE + center * 0.5;
        assert_eq!(snapshot.point_lights()[0].position, expected);
        assert_eq!(snapshot.spot_lights()[0].light.position, expected);
        assert_eq!(snapshot.occluders()[0].min, expected - Vec2::splat(0.5));
        assert_eq!(snapshot.occluders()[0].max, expected + Vec2::splat(0.5));
    }
    assert_eq!(
        world
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation()
            .truncate(),
        authored
    );
}

#[test]
fn spotlights_capture_transformed_directions_and_validate_the_cone() {
    let mut world = World::new();
    let parent = world
        .spawn(
            Transform::from_xy(4.0, 3.0)
                .with_rotation_z(std::f32::consts::FRAC_PI_2)
                .with_scale(Vec2::new(2.0, 3.0).extend(1.0)),
        )
        .id();
    let spot = SpotLight2d {
        radius: 4.0,
        inner_angle: 0.2,
        outer_angle: 0.8,
        ..Default::default()
    };
    world.spawn((spot, ChildOf(parent), Transform::from_xy(1.0, 0.0)));
    world.spawn(SpotLight2d {
        enabled: false,
        ..spot
    });
    world.spawn(SpotLight2d {
        direction: Vec2::ZERO,
        ..spot
    });
    world.spawn(SpotLight2d {
        inner_angle: 0.9,
        ..spot
    });
    world.spawn(SpotLight2d {
        outer_angle: f32::NAN,
        ..spot
    });
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [captured] = snapshot.spot_lights() else {
        panic!("one valid spotlight")
    };
    assert!(captured.direction.abs_diff_eq(Vec2::Y, 1e-5));
    assert!(
        captured
            .light
            .position
            .abs_diff_eq(Vec2::new(4.0, 5.0), 1e-5)
    );
    assert_eq!(captured.light.radius, spot.radius);
    assert_eq!(captured.inner_cos, spot.inner_angle.cos());
    assert_eq!(captured.outer_cos, spot.outer_angle.cos());
}
#[test]
fn eligible_offscreen_blockers_cannot_starve_the_visible_blocker() {
    use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn(PointLight2d {
        radius: 2.0,
        ..Default::default()
    });
    world.spawn((
        PointLight2d {
            radius: 0.65,
            ..Default::default()
        },
        Transform::from_xy(13.0, 0.0),
    ));
    let mut blockers: Vec<_> = (0..=MAX_LIGHT_OCCLUDERS)
        .map(|_| {
            world
                .spawn((
                    LightOccluder2d {
                        half_extents: Vec2::splat(0.5),
                    },
                    Transform::from_xy(13.0, 0.0),
                ))
                .id()
        })
        .collect();
    blockers.sort_unstable_by_key(|entity| entity.to_bits());
    world
        .entity_mut(*blockers.last().unwrap())
        .insert(Transform::default());
    spatial_schedule(&mut world).run(&mut world);
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 20.0, viewport).unwrap(),
        0,
        None,
    );
    let capture = capture_view_lighting_2d(&world, &view).unwrap();
    assert_eq!(capture.stats().occluders.dropped(), 1);
    assert_eq!(capture.occluders()[0].min, Vec2::splat(-0.5));
    assert_eq!(capture.occluders()[1].min, Vec2::new(12.5, -0.5));
}

#[test]
fn equal_distance_lights_sort_by_strength_then_entity_id() {
    use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn(PointLight2d {
        radius: 1.0,
        intensity: 0.1,
        ..Default::default()
    });
    let mut equally_bright = [Vec2::X, Vec2::NEG_X].map(|position| {
        let light = PointLight2d {
            radius: 2.0,
            intensity: 0.8,
            ..Default::default()
        };
        (
            world
                .spawn((light, Transform::from_translation(position.extend(0.0))))
                .id(),
            position,
        )
    });
    equally_bright.sort_unstable_by_key(|(entity, _)| entity.to_bits());
    spatial_schedule(&mut world).run(&mut world);
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap(),
        0,
        None,
    );
    let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
    let ordered: Vec<_> = snapshot
        .point_lights()
        .iter()
        .map(|light| light.position)
        .collect();
    assert_eq!(
        ordered,
        [equally_bright[0].1, equally_bright[1].1, Vec2::ZERO]
    );
}
#[test]
fn polygon_capture_preserves_a_concave_outline_under_affine_transform() {
    let points = [
        Vec2::ZERO,
        Vec2::new(4.0, 0.0),
        Vec2::ONE,
        Vec2::new(0.0, 4.0),
    ];
    let closed = points.into_iter().chain([points[0]]).collect();
    let polygon = LightOccluderShape2d::polygon(closed).unwrap();
    let mut world = World::new();
    let blocker = world
        .spawn((
            polygon,
            Transform::from_xy(2.0, 3.0)
                .with_scale(Vec2::new(-2.0, 0.5).extend(1.0))
                .with_rotation_z(std::f32::consts::FRAC_PI_4),
        ))
        .id();
    world.spawn(PointLight2d::default());
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [blocker_shape] = snapshot.occluders() else {
        panic!("expected the polygon")
    };
    let affine = crate::projected_affine(world.get::<GlobalTransform>(blocker).unwrap()).unwrap();
    let transformed = points.map(|point| affine.transform_point2(point));
    assert_eq!(blocker_shape.vertices().collect::<Vec<_>>(), transformed);
    for point in transformed {
        assert!(point.cmpge(blocker_shape.min).all() && point.cmple(blocker_shape.max).all());
    }
}

#[test]
fn rejects_invalid_polygon_inputs() {
    let crossing = vec![
        Vec2::ZERO,
        Vec2::new(2.0, 2.0),
        Vec2::new(0.0, 3.0),
        Vec2::new(2.0, 0.0),
    ];
    for points in [
        vec![Vec2::ZERO, Vec2::X],
        vec![Vec2::ZERO, Vec2::X, Vec2::X * 2.0],
        vec![Vec2::ZERO, Vec2::X, Vec2::NAN],
        vec![Vec2::ZERO; MAX_OCCLUDER_VERTICES + 1],
        crossing,
    ] {
        assert_eq!(
            LightOccluderShape2d::polygon(points),
            Err(InvalidOccluderPolygon)
        );
    }
}

#[test]
fn disabled_shadow_casters_do_not_select_blockers() {
    let mut world = World::new();
    world.spawn((
        PointLight2d::default(),
        LightShadow2d {
            casts_shadows: false,
            source_radius: 1.0,
        },
    ));
    world.spawn(LightOccluder2d::default());
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    assert!(!snapshot.point_lights()[0].shadow.casts_shadows);
    assert!(snapshot.occluders().is_empty());
}

#[test]
fn directional_filters_invalid_hidden_and_disabled_emitters_before_selection() {
    let mut world = World::new();
    let sun = DirectionalLight2d::default();
    for invalid in [
        sun.with_direction(Vec2::ZERO),
        sun.with_direction(Vec2::splat(f32::NAN)),
        sun.with_color(Color::BLACK),
        sun.with_color(Color::rgb(0.0, f32::INFINITY, 0.0)),
        sun.with_intensity(0.0),
        sun.with_intensity(f32::NAN),
        sun.with_elevation(f32::INFINITY),
        sun.with_elevation(-0.1),
        sun.with_shadow_distance(f32::NAN),
        sun.with_shadow_distance(-1.0),
        sun.with_angular_radius(std::f32::consts::FRAC_PI_2),
        sun.with_angular_radius(f32::NAN),
        sun.with_render_layers(RenderLayers::NONE),
    ] {
        world.spawn(invalid);
    }
    world.spawn((sun, Visibility::Hidden));
    world.spawn((sun, nara_ecs::bevy_ecs::entity_disabling::Disabled));
    world.spawn((sun, RenderLayers::layer(3)));
    spatial_schedule(&mut world).run(&mut world);
    assert!(capture_lighting_2d(&world).is_none());
}

#[test]
fn directional_layers_world_axis_and_shadow_selection_are_independent_of_local_bins() {
    use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};
    let mut world = World::new();
    let layers = RenderLayers::layer(3);
    let camera = world.spawn(layers).id();
    let viewport = ViewportRect::new(0, 0, 128, 128).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        layers.mask(),
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap(),
        0,
        None,
    );
    let sun = DirectionalLight2d::default()
        .with_render_layers(layers)
        .with_direction(Vec2::X * 2.0)
        .with_color(Color::rgb(0.25, 0.5, 0.0))
        .with_intensity(2.0);
    let entity = world
        .spawn((sun, Transform::from_rotation_z(std::f32::consts::FRAC_PI_2)))
        .id();
    world.spawn((LightOccluder2d::rect(Vec2::ONE), layers));
    world.spawn(LightOccluder2d::default());
    let mut schedule = spatial_schedule(&mut world);
    schedule.run(&mut world);
    assert!(capture_lighting_2d(&world).is_none());
    let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
    assert!(snapshot.point_lights().is_empty());
    assert_eq!(snapshot.occluders().len(), 1);
    let [light] = snapshot.directional_lights() else {
        panic!("expected one sun")
    };
    assert!(light.direction.abs_diff_eq(Vec2::Y, 1e-6));
    assert_eq!(light.radiance, Vec3::new(0.5, 1.0, 0.0));
    world
        .entity_mut(entity)
        .insert(sun.with_cast_shadows(false));
    assert!(
        capture_view_lighting_2d(&world, &view)
            .unwrap()
            .occluders()
            .is_empty()
    );
    for _ in 0..MAX_LIGHTS_2D {
        world.spawn((
            PointLight2d::default(),
            layers,
            LightShadow2d::default().with_cast_shadows(false),
        ));
    }
    for _ in 0..MAX_DIRECTIONAL_LIGHTS_2D {
        world.spawn(sun.with_shadow_distance(0.0));
    }
    schedule.run(&mut world);
    let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
    assert_eq!(snapshot.point_lights().len(), 1024);
    assert_eq!(
        snapshot.directional_lights().len(),
        MAX_DIRECTIONAL_LIGHTS_2D
    );
    assert_eq!(snapshot.stats().directional_lights.dropped(), 1);
    assert_eq!(snapshot.stats().point_lights.dropped(), 0);
    assert!(snapshot.stats().has_overflow());
    assert!(snapshot.occluders().is_empty());
}

#[test]
fn directional_budget_keeps_peak_radiance_then_lowest_entity_ids() {
    let mut world = World::new();
    let mut entities: Vec<_> = (0..9)
        .map(|_| world.spawn(DirectionalLight2d::default()).id())
        .collect();
    entities.sort_unstable_by_key(|entity| entity.to_bits());
    for (index, entity) in entities.into_iter().enumerate() {
        let light = DirectionalLight2d::default()
            .with_color(Color::rgb(0.0, 1.0, 0.0))
            .with_intensity(if index == 8 { 2.0 } else { 1.0 })
            .with_shadow_distance(index as f32);
        world.entity_mut(entity).insert(light);
    }
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    assert_eq!(snapshot.stats().directional_lights.dropped(), 1);
    let order: Vec<_> = snapshot
        .directional_lights()
        .iter()
        .map(|light| light.shadow_distance as u32)
        .collect();
    assert_eq!(order, [8, 0, 1, 2, 3, 4, 5, 6]);
}

#[test]
fn directional_budget_is_independent_of_spawn_and_insertion_order() {
    let count = MAX_DIRECTIONAL_LIGHTS_2D + 5;
    let capture = |reverse: bool| {
        let mut world = World::new();
        for i in 1..=count {
            let strength = if reverse { count + 1 - i } else { i } as f32;
            let sun = DirectionalLight2d::default().with_intensity(strength);
            if reverse {
                world.spawn_empty().insert(sun);
            } else {
                world.spawn(sun);
            }
        }
        world.spawn(
            DirectionalLight2d::default()
                .with_intensity(100.)
                .with_render_layers(RenderLayers::layer(2)),
        );
        spatial_schedule(&mut world).run(&mut world);
        let snapshot = capture_lighting_2d(&world).unwrap();
        let stats = snapshot.stats().directional_lights;
        assert_eq!(stats.submitted, count);
        assert_eq!(stats.applied, MAX_DIRECTIONAL_LIGHTS_2D);
        assert_eq!(stats.dropped(), 5);
        snapshot.directional_lights().to_vec()
    };
    let selected = capture(false);
    assert_eq!(selected, capture(true));
    assert!(
        selected
            .windows(2)
            .all(|pair| pair[0].radiance.x > pair[1].radiance.x)
    );
}

#[test]
fn empty_light_layers_skip_occluder_extraction() {
    let mut world = World::new();
    world.spawn((
        DirectionalLight2d::default().with_render_layers(RenderLayers::layer(1)),
        RenderLayers::layer(2),
    ));
    world.spawn((PointLight2d::default(), RenderLayers::NONE));
    world.spawn((SpotLight2d::default(), RenderLayers::NONE));
    world.spawn(LightOccluder2d::default());
    spatial_schedule(&mut world).run(&mut world);
    let mut extractor = LightingExtractor2d::default();
    let sources = extractor.capture(&world);
    assert!(sources.directional.is_empty() && sources.lights.is_empty());
    assert!(sources.occluders.is_empty());
    assert!(extractor.blockers.is_none() && extractor.tilemaps.is_none());
}

#[test]
fn directional_sweep_excludes_unrelated_overscan_before_local_blocker_budget() {
    use nara_render_core::ViewportRect;
    let mut world = World::new();
    let sun = DirectionalLight2d::default()
        .with_direction(Vec2::X)
        .with_shadow_distance(0.5);
    let emitter = world.spawn(sun).id();
    world.spawn((
        PointLight2d {
            radius: 0.6,
            ..Default::default()
        },
        Transform::from_xy(1.9, 0.0),
    ));
    let blocker = LightOccluder2d::rect(Vec2::splat(0.04));
    for _ in 0..MAX_LIGHT_OCCLUDERS {
        world.spawn((blocker, Transform::from_xy(2.6, -1.5)));
    }
    // One local-only caster, one upstream, one beyond the ray, one in the soft cone.
    for (x, y) in [(2.2, 0.0), (-2.4, 0.0), (-2.7, 0.0), (-2.4, 2.08)] {
        world.spawn((blocker, Transform::from_xy(x, y)));
    }
    spatial_schedule(&mut world).run(&mut world);
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let mapping = ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap();
    let capture = |world: &World| {
        LightingSources::capture(world)
            .select(
                Some((mapping, viewport.extent())),
                RenderLayers::DEFAULT,
                Vec3::ONE,
                LightingRaster2d::default(),
                |_, position| position,
            )
            .unwrap()
    };
    let snapshot = capture(&world);
    assert_eq!(snapshot.stats().occluders.submitted, 2);
    assert!(
        snapshot
            .occluders()
            .iter()
            .any(|blocker| blocker.min.x > 2.0)
    );
    assert!(
        snapshot
            .occluders()
            .iter()
            .any(|blocker| blocker.max.x < -2.0)
    );
    world
        .entity_mut(emitter)
        .insert(sun.with_angular_radius(0.2));
    let soft = capture(&world);
    assert_eq!(soft.stats().occluders.submitted, 3);
    assert!(soft.occluders().iter().any(|blocker| blocker.min.y > 2.0));
}

#[test]
fn snapshots_freeze_cookie_images_and_oriented_light_metadata() {
    use nara_asset::AssetSlot;
    use nara_render_core::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};

    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![91, 72, 51, 128],
    )
    .unwrap();
    let mut world = World::new();
    let high = world
        .spawn((
            PointLight2d::default(),
            SpotLight2d::default().with_direction(Vec2::Y),
            Transform::from_rotation_z(std::f32::consts::FRAC_PI_2)
                .with_scale(Vec2::new(2.0, 3.0).extend(1.0)),
            LightInfluence2d {
                order: 8,
                light_mask: 2,
                z_range: Some(LightZRange2d {
                    min: -2.0,
                    max: 3.0,
                }),
                ..Default::default()
            },
            LocalLightOptics2d {
                cookie: Some(AssetSlot::inline(image.clone())),
                height: Some(3.0),
                ..Default::default()
            },
        ))
        .id();
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    world.entity_mut(high).remove::<LocalLightOptics2d>();
    let selected = snapshot.selected_lights(1, 0);
    assert!(selected.directionals.is_empty());
    assert_eq!(selected.locals.len(), 1);
    assert!(matches!(selected.locals[0].light, LocalLight::Point(_)));
    let [point, spot] = snapshot.selected_lights(2, 0).locals else {
        panic!("point and spot")
    };
    assert_eq!(point.metadata.entity, high);
    assert_eq!(point.metadata.influence.order, 8);
    assert_eq!(point.metadata.influence.light_mask, 2);
    assert_eq!(
        point.metadata.influence.z_range,
        Some(LightZRange2d {
            min: -2.0,
            max: 3.0
        })
    );
    assert_eq!(point.optics.height, Some(3.0));
    assert_eq!(point.cookie.as_ref(), Some(&image));
    for (actual, expected) in [
        (point.cookie_basis, [0.0, 1.0, 1.0, 0.0]),
        (spot.cookie_basis, [-1.0, 0.0, 0.0, 1.0]),
    ] {
        assert!(
            nara_core::Vec4::from_array(actual)
                .abs_diff_eq(nara_core::Vec4::from_array(expected), 1e-5)
        );
    }
    assert!(snapshot.requires_forward());
}

#[test]
fn fallback_casters_follow_the_ranked_light_prefix() {
    use nara_render_core::ViewportRect;

    let mut world = World::new();
    for _ in 0..MAX_RASTER_LIGHTS_2D {
        world.spawn((
            PointLight2d::default().with_radius(8.0),
            LightShadow2d {
                casts_shadows: false,
                ..Default::default()
            },
        ));
    }
    world.spawn(PointLight2d::default().with_radius(2.0));
    world.spawn(LightOccluder2d::rect(Vec2::splat(0.25)));
    spatial_schedule(&mut world).run(&mut world);
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let mapping = ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap();
    let snapshot = LightingSources::capture(&world)
        .select(
            Some((mapping, viewport.extent())),
            RenderLayers::DEFAULT,
            Vec3::ONE,
            LightingRaster2d::default(),
            |_, p| p,
        )
        .unwrap();
    assert_eq!(snapshot.selected_occluders(false).len(), 1);
    assert!(snapshot.selected_occluders(true).is_empty());
    assert_eq!(
        snapshot.selected_stats(true).point_lights.applied,
        MAX_RASTER_LIGHTS_2D
    );
}

#[test]
fn exact_shadows_keep_casters_outside_the_distance_field_and_into_snapped_cells() {
    use nara_render_core::ViewportRect;

    let mut world = World::new();
    world.spawn(
        DirectionalLight2d::default()
            .with_direction(Vec2::X)
            .with_shadow_distance(6.0),
    );
    let distant = world
        .spawn((
            LightOccluder2d::rect(Vec2::splat(0.1)),
            Transform::from_xy(-5.0, 0.0),
        ))
        .id();
    let snapped = world
        .spawn((
            LightOccluder2d::rect(Vec2::splat(0.1)),
            Transform::from_xy(-3.0, 3.0),
        ))
        .id();
    spatial_schedule(&mut world).run(&mut world);
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let mapping = ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap();
    let sources = LightingSources::capture(&world);
    let capture = |snap| {
        sources
            .select(
                Some((mapping, viewport.extent())),
                RenderLayers::DEFAULT,
                Vec3::ONE,
                LightingRaster2d {
                    snap,
                    msaa: Msaa2d::Off,
                },
                |_, p| p,
            )
            .unwrap()
    };
    let continuous = capture(LightingSnap2d::Continuous);
    assert!(continuous.occluders().is_empty());
    assert_eq!(continuous.selected_occluders(false).len(), 1);
    assert_eq!(
        continuous.selected_occluders(false)[0].metadata.owner,
        Some(distant)
    );
    let raster = LightingSnap2d::WorldTexel {
        size: 2.0,
        origin: Vec2::new(0.0, 0.1),
    };
    let snapped_view = capture(raster);
    assert_eq!(snapped_view.raster().snap, raster);
    for downlevel in [false, true] {
        assert!(
            snapped_view
                .selected_occluders(downlevel)
                .iter()
                .any(|caster| caster.metadata.owner == Some(snapped))
        );
    }
}

#[test]
fn trimmed_caster_preserves_owner_options_and_optical_properties() {
    let mut world = World::new();
    world.spawn((
        PointLight2d::default(),
        LightInfluence2d {
            shadow_cull_mask: 4,
            ..Default::default()
        },
    ));
    let options = LightOccluderOptions2d {
        trim_scale: 0.5,
        occluder_mask: 4,
        top: Some(2.0),
        self_shadow: SelfShadow2d::ExcludeOwner,
    };
    let wall = world
        .spawn((
            LightOccluder2d::default(),
            LightOccluderShape2d::polygon(vec![
                Vec2::ZERO,
                Vec2::new(4.0, 0.0),
                Vec2::new(4.0, 2.0),
                Vec2::new(0.0, 2.0),
            ])
            .unwrap(),
            Transform::from_xy(1.0, 2.0),
            options,
            LightTransmittance2d {
                opacity: 0.5,
                tint: Color::rgb(0.8, 0.1, 0.0),
                reference_thickness: 2.0,
            },
        ))
        .id();
    world.spawn(LightOccluder2d::default());
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [caster] = snapshot.selected_occluders(false) else {
        panic!("only the matching caster")
    };
    assert_eq!(caster.min, Vec2::new(2.0, 2.5));
    assert_eq!(caster.max, Vec2::new(4.0, 3.5));
    assert_eq!(caster.metadata.options, options);
    assert_eq!(caster.metadata.owner, Some(wall));
    assert!(
        caster
            .metadata
            .transmission()
            .abs_diff_eq(Vec3::new(0.9, 0.55, 0.5), 1e-6)
    );
    assert!(!snapshot.uses_shadow_field());

    let mut changed = caster.clone();
    changed.metadata.owner = None;
    assert_ne!(caster, &changed);
    let mut changed = caster.clone();
    changed.metadata.options.top = None;
    assert_ne!(caster, &changed);
    let mut changed = caster.clone();
    changed.metadata.transmittance.reference_thickness = 1.0;
    assert_ne!(caster, &changed);
}

#[test]
fn unrelated_advanced_caster_only_routes_its_own_light_to_the_bvh() {
    let mut world = World::new();
    for x in [-2.0, 2.0] {
        world.spawn((
            PointLight2d::default().with_radius(1.0),
            Transform::from_xy(x, 0.0),
        ));
    }
    let ordinary = world
        .spawn((
            LightOccluder2d::rect(Vec2::splat(0.3)),
            Transform::from_xy(-2.0, 0.0),
        ))
        .id();
    world.spawn((
        LightOccluder2d::rect(Vec2::splat(0.3)),
        Transform::from_xy(2.0, 0.0),
        LightOccluderOptions2d {
            top: Some(1.0),
            ..Default::default()
        },
    ));
    spatial_schedule(&mut world).run(&mut world);
    let viewport = nara_render_core::ViewportRect::new(0, 0, 160, 160).unwrap();
    let mapping = ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 8.0, viewport).unwrap();
    let capture = |world: &World| {
        LightingSources::capture(world)
            .select(
                Some((mapping, viewport.extent())),
                RenderLayers::DEFAULT,
                Vec3::ONE,
                LightingRaster2d::default(),
                |_, p| p,
            )
            .unwrap()
    };
    let mixed = capture(&world);
    assert!(mixed.uses_shadow_field());
    for light in mixed.selected_lights(2, 0).locals {
        assert_eq!(
            light.uses_shadow_field,
            light.light.influence().position.x < 0.0
        );
    }
    assert!(world.despawn(ordinary));
    let only_geometry = capture(&world);
    assert!(!only_geometry.uses_shadow_field());
    assert_eq!(only_geometry.selected_occluders(false).len(), 1);
}

#[test]
fn trimmed_rect_and_polygon_collapse_before_occupying_caster_slots() {
    let mut world = World::new();
    world.spawn(PointLight2d::default().with_radius(24.0));
    let polygon =
        LightOccluderShape2d::polygon(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]).unwrap();
    for shape in [LightOccluderShape2d::Rect, polygon] {
        world.spawn((
            LightOccluder2d::default(),
            shape,
            Transform::from_xy(8.0, 8.0).with_rotation_z(std::f32::consts::FRAC_PI_4),
            LightOccluderOptions2d {
                trim_scale: f32::EPSILON * 0.001,
                ..Default::default()
            },
        ));
    }
    spatial_schedule(&mut world).run(&mut world);
    let capture = capture_lighting_2d(&world).unwrap();
    assert!(capture.occluders().is_empty());
    assert!(capture.selected_occluders(false).is_empty());
    assert!(capture.selected_occluders(true).is_empty());
}

#[cfg(feature = "tilemap-source-hydration")]
#[test]
fn tilemap_source_hydrates_and_retires_only_generated_caches() {
    use crate::tilemap::{TileCell, TileCoord, TileDefinition, TileIndex, Tilemap};

    let mut world = World::new();
    let authored = world.spawn(TilemapOccluderSource2d::default()).id();
    let code_owned = world
        .spawn((
            Tilemap::new(Vec2::ONE),
            TilemapOccluder2d::default(),
            TilemapOccluderSource2d::default(),
        ))
        .id();
    let mut schedule = Schedule::default();
    schedule.add_systems(hydrate_tilemap_occluders);
    schedule.run(&mut world);
    assert!(world.get::<TilemapOccluder2d>(authored).is_none());
    let mut map = Tilemap::new(Vec2::ONE);
    map.set_tile_definitions(&[TileDefinition {
        solid: true,
        ..Default::default()
    }]);
    for x in 0..2 {
        map.set_cell(TileCoord::new(x, 0), TileCell::new(TileIndex::new(0)));
    }
    world.entity_mut(authored).insert((
        map,
        LightOccluderOptions2d {
            self_shadow: SelfShadow2d::ExcludeOwner,
            trim_scale: 0.5,
            ..Default::default()
        },
    ));
    world.spawn(PointLight2d::default());
    schedule.run(&mut world);
    assert!(world.get::<TilemapOccluder2d>(authored).is_some());
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [first, second] = snapshot.selected_occluders(false) else {
        panic!("two collision runs")
    };
    assert_eq!(first.metadata.owner, Some(authored));
    assert_eq!(second.metadata.owner, Some(authored));
    assert_eq!(first.metadata.options.trim_scale, 1.0);
    assert_eq!(first.max.x, second.min.x);
    world
        .entity_mut(authored)
        .remove::<TilemapOccluderSource2d>();
    world
        .entity_mut(code_owned)
        .remove::<TilemapOccluderSource2d>();
    schedule.run(&mut world);
    assert!(world.get::<TilemapOccluder2d>(authored).is_none());
    assert!(world.get::<TilemapOccluder2d>(code_owned).is_some());
}

fn assert_rotated_rect(world: &World, entity: Entity, half: Vec2) {
    let blocker = ExtractedLightOccluder2d::for_entity(world, entity).unwrap();
    assert!(blocker.is_quad(), "rotated rectangle contour");
    assert!(blocker.arena_arc().is_none());
    let points: Vec<_> = blocker.vertices().collect();
    let affine = crate::projected_affine(world.get::<GlobalTransform>(entity).unwrap()).unwrap();
    let corners = [
        -half,
        Vec2::new(half.x, -half.y),
        half,
        Vec2::new(-half.x, half.y),
    ]
    .map(|p| affine.transform_point2(p));
    assert_eq!(points.len(), 4);
    for corner in corners {
        assert!(points.iter().any(|p| p.abs_diff_eq(corner, 1e-5)));
    }
    assert!((points[1] - points[0]).perp_dot(points[2] - points[1]) > 0.);
    assert_eq!(
        (blocker.min, blocker.max),
        contour_bounds(&corners).unwrap()
    );
    assert_eq!(blocker.translation, Vec2::ZERO);
}

#[test]
fn thin_occluder_keeps_its_rotated_contour_under_reflection() {
    for scale in [1., -1.] {
        let mut world = World::new();
        let half = Vec2::new(20., 0.125);
        let id = world
            .spawn((
                LightOccluder2d::rect(half * 2.),
                Transform::from_xy(3., -2.)
                    .with_rotation_z(std::f32::consts::FRAC_PI_4)
                    .with_scale(Vec3::new(scale, 1., 1.)),
            ))
            .id();
        spatial_schedule(&mut world).run(&mut world);
        assert_rotated_rect(&world, id, half);
    }
}

#[test]
fn mirrored_open_ridge_keeps_the_rotated_segment_contour() {
    use crate::{
        mesh2d::Mesh2dPlugin,
        spline_terrain::{SplineTerrain2d, SplineTerrain2dPlugin, SplineTerrainCache2d},
    };
    use nara_core::spline::BezierKnot2d;
    use nara_scene::{Spline2d, spatial::SpatialPlugin};
    let mut app = nara_app::App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        Mesh2dPlugin,
        SplineTerrain2dPlugin,
    ))
    .unwrap();
    let knots = [Vec2::ZERO, Vec2::new(12., 0.)].map(|position| BezierKnot2d {
        position,
        handle_in: position,
        handle_out: position,
    });
    let ridge = app
        .world_mut()
        .unwrap()
        .spawn((
            Spline2d::try_bezier(knots, false).unwrap(),
            SplineTerrain2d {
                generate_occluder: true,
                curve_tolerance: 0.25,
                ..Default::default()
            },
            Transform::from_xy(2., 1.)
                .with_rotation_z(std::f32::consts::FRAC_PI_4)
                .with_scale(Vec3::new(-1., 2., 1.)),
        ))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let mut segments = world
        .get::<SplineTerrainCache2d>(ridge)
        .unwrap()
        .children()
        .iter()
        .copied()
        .filter(|&child| world.get::<LightOccluder2d>(child).is_some());
    assert_rotated_rect(world, segments.next().unwrap(), Vec2::new(6., 0.125));
    assert!(segments.next().is_none());
}

#[cfg(feature = "tilemap-source-hydration")]
#[test]
fn repeated_nan_occluder_source_does_not_dirty_the_cache() {
    use nara_ecs::DetectChanges;
    let mut world = World::new();
    let entity = world
        .spawn((
            crate::tilemap::Tilemap::new(Vec2::ONE),
            TilemapOccluderSource2d {
                inset: f32::NAN,
                corner_chamfer: f32::NAN,
            },
        ))
        .id();
    let mut schedule = Schedule::default();
    schedule.add_systems(hydrate_tilemap_occluders);
    schedule.run(&mut world);
    world.clear_trackers();
    schedule.run(&mut world);
    assert!(
        !world
            .entity(entity)
            .get_ref::<TilemapOccluder2d>()
            .unwrap()
            .is_changed()
    );
    world.entity_mut(entity).insert(TilemapOccluderSource2d {
        inset: -0.0,
        corner_chamfer: -0.0,
    });
    schedule.run(&mut world);
    world.clear_trackers();
    world.entity_mut(entity).insert(TilemapOccluderSource2d {
        inset: 0.0,
        corner_chamfer: 0.0,
    });
    schedule.run(&mut world);
    assert!(
        !world
            .entity(entity)
            .get_ref::<TilemapOccluder2d>()
            .unwrap()
            .is_changed()
    );
}

#[test]
fn extreme_negative_determinant_shear_occluder_keeps_ccw_winding() {
    let mut world = World::new();
    // x = (1e20, 1e20), y = (1e20, 0.5e20) -> f32 det overflows to NaN while f64 det = -0.5e40
    let global = GlobalTransform::from_affine(nara_core::Affine3A::from_mat3_translation(
        nara_core::Mat3::from_cols(
            Vec3::new(1e20, 1e20, 0.0),
            Vec3::new(1e20, 0.5e20, 0.0),
            Vec3::Z,
        ),
        Vec3::ZERO,
    ));
    world.spawn((LightOccluder2d::rect(Vec2::splat(2e-18)), global));
    world.spawn(PointLight2d::default());
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [occluder] = snapshot.occluders() else {
        panic!("expected one sheared occluder");
    };
    assert!(occluder.is_quad(), "sheared box should use inline Quad");
    let polygon: Vec<_> = occluder.vertices().collect();
    let origin = polygon[0].as_dvec2();
    let signed_area: f64 = polygon
        .windows(2)
        .map(|pair| (pair[0].as_dvec2() - origin).perp_dot(pair[1].as_dvec2() - origin))
        .sum();
    assert!(
        signed_area > 0.0,
        "expected CCW winding, got area {signed_area}"
    );
}

#[test]
fn rotated_rect_and_iso_tile_use_inline_quads_while_polygons_share_one_frame_arena() {
    use crate::tilemap::{
        TileCell, TileCoord, TileDefinition, TileGridProjection2d, TileIndex, TileStaggerIndex,
        Tilemap,
    };

    let regular_polygon = |sides: usize| {
        let vertices = (0..sides)
            .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / sides as f32))
            .collect();
        LightOccluderShape2d::polygon(vertices).unwrap()
    };

    let mut world = World::new();
    world.spawn(PointLight2d::default().with_radius(200.0));

    let rotated_rect = world
        .spawn((
            LightOccluder2d::rect(Vec2::new(4.0, 2.0)),
            Transform::from_xy(2.0, 0.0).with_rotation_z(0.4),
        ))
        .id();

    let mut iso_map =
        Tilemap::new(Vec2::new(16.0, 8.0)).with_projection(TileGridProjection2d::IsometricDiamond);
    iso_map.set_tile_definitions(&[TileDefinition {
        solid: true,
        ..Default::default()
    }]);
    iso_map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    iso_map.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex::new(0)));
    let iso_entity = world
        .spawn((iso_map, TilemapOccluder2d::new(), Transform::default()))
        .id();

    let pentagon = world
        .spawn((
            LightOccluder2d::default(),
            regular_polygon(5),
            Transform::from_xy(-5.0, 1.0),
        ))
        .id();
    let hexagon = world
        .spawn((
            LightOccluder2d::default(),
            regular_polygon(6),
            Transform::from_xy(5.0, 1.0),
        ))
        .id();

    let mut hex_map =
        Tilemap::new(Vec2::new(16.0, 12.0)).with_projection(TileGridProjection2d::HexPointy {
            stagger_index: TileStaggerIndex::Odd,
            hex_side_length: 4.0,
        });
    hex_map.set_tile_definitions(&[TileDefinition {
        solid: true,
        ..Default::default()
    }]);
    hex_map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    hex_map.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex::new(0)));
    let hex_entity = world
        .spawn((hex_map, TilemapOccluder2d::new(), Transform::default()))
        .id();

    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();

    let by_owner = |owner: Entity| -> Vec<&ExtractedLightOccluder2d> {
        snapshot
            .occluders()
            .iter()
            .filter(|blocker| blocker.metadata.owner == Some(owner))
            .collect()
    };

    let &[rot] = by_owner(rotated_rect).as_slice() else {
        panic!("expected rotated rect occluder")
    };
    assert!(rot.is_quad());
    assert!(rot.arena_arc().is_none());

    let iso_tiles = by_owner(iso_entity);
    assert_eq!(iso_tiles.len(), 2);
    for tile in iso_tiles {
        assert!(tile.is_quad());
        assert!(tile.arena_arc().is_none());
    }

    let &[pent] = by_owner(pentagon).as_slice() else {
        panic!("expected pentagon occluder")
    };
    let &[hex] = by_owner(hexagon).as_slice() else {
        panic!("expected hexagon occluder")
    };
    let hex_tiles = by_owner(hex_entity);
    assert_eq!(hex_tiles.len(), 2);

    let shared_arc = pent.arena_arc().expect("pentagon must use shared arena");
    assert!(Arc::ptr_eq(
        shared_arc,
        hex.arena_arc().expect("hexagon must use shared arena")
    ));
    for tile in hex_tiles {
        assert!(Arc::ptr_eq(
            shared_arc,
            tile.arena_arc().expect("hex tile must use shared arena")
        ));
    }
}

#[test]
fn occluder_equality_ignores_arena_offsets_pointers_and_translation_split() {
    // Use exact integer coordinates so `(v + offset_c) + delta == v + offset_a` bit-for-bit.
    let pentagon_points = vec![
        Vec2::new(0.0, 0.0),
        Vec2::new(4.0, 0.0),
        Vec2::new(5.0, 2.0),
        Vec2::new(2.0, 4.0),
        Vec2::new(-1.0, 2.0),
    ];
    let hex_points: Vec<_> = (0..6)
        .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / 6.0))
        .collect();
    let pentagon = LightOccluderShape2d::polygon(pentagon_points).unwrap();
    let hexagon = LightOccluderShape2d::polygon(hex_points).unwrap();

    let mut world_a = World::new();
    world_a.spawn(PointLight2d::default().with_radius(100.0));
    let entity_a = world_a
        .spawn((
            LightOccluder2d::default(),
            pentagon.clone(),
            Transform::from_xy(3.0, -2.0),
        ))
        .id();
    spatial_schedule(&mut world_a).run(&mut world_a);
    let mut blocker_a = capture_lighting_2d(&world_a).unwrap().occluders()[0].clone();

    let mut world_b = World::new();
    world_b.spawn(PointLight2d::default().with_radius(100.0));
    world_b.spawn((
        LightOccluder2d::default(),
        hexagon,
        Transform::from_xy(-10.0, 4.0),
    ));
    let entity_b = world_b
        .spawn((
            LightOccluder2d::default(),
            pentagon.clone(),
            Transform::from_xy(3.0, -2.0),
        ))
        .id();
    spatial_schedule(&mut world_b).run(&mut world_b);
    let snapshot_b = capture_lighting_2d(&world_b).unwrap();
    let mut blocker_b = snapshot_b
        .occluders()
        .iter()
        .find(|blocker| blocker.metadata.owner == Some(entity_b))
        .unwrap()
        .clone();

    // Normalize owner so metadata matches while arena pointer & start offset differ.
    blocker_a.metadata.owner = Some(entity_a);
    blocker_b.metadata.owner = Some(entity_a);
    assert!(!Arc::ptr_eq(
        blocker_a.arena_arc().unwrap(),
        blocker_b.arena_arc().unwrap()
    ));
    assert_eq!(blocker_a, blocker_b);

    // Capture the same pentagon at a shifted origin and apply `translated(...)` to match.
    let mut world_c = World::new();
    world_c.spawn(PointLight2d::default().with_radius(100.0));
    world_c.spawn((
        LightOccluder2d::default(),
        pentagon,
        Transform::from_xy(-5.0, 4.0),
    ));
    spatial_schedule(&mut world_c).run(&mut world_c);
    let mut blocker_c = capture_lighting_2d(&world_c).unwrap().occluders()[0]
        .translated(blocker_a.min, blocker_a.max);
    blocker_c.metadata.owner = Some(entity_a);
    assert_ne!(blocker_c.translation, Vec2::ZERO);
    assert_eq!(blocker_a, blocker_c);

    // Moving the translated occluder changes world vertices and breaks equality.
    let moved = blocker_c.translated(blocker_a.min + Vec2::X, blocker_a.max + Vec2::X);
    assert_ne!(blocker_a, moved);
}

#[cfg(feature = "wgpu")]
#[test]
fn gi_emitter_rejects_sheared_basis_whose_2x2_inverse_overflows() {
    use crate::sprite::Sprite;
    use nara_render_data::Emissive2d;
    let mut world = World::new();
    // x = (1, 0), y = (1e20, 1e-25) -> det = 1e-25 (finite), det.recip() = 1e25 (finite),
    // but -y.x / det = -1e45 overflows to -inf in f32.
    let global = GlobalTransform::from_affine(nara_core::Affine3A::from_mat3_translation(
        nara_core::Mat3::from_cols(
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(1e20, 1e-25, 0.0),
            Vec3::Z,
        ),
        Vec3::ZERO,
    ));
    let entity = world
        .spawn((
            Sprite::default(),
            Emissive2d {
                gi_strength: 2.0,
                ..Default::default()
            },
            global,
        ))
        .id();
    let emitters = crate::sprite_render::surface::gi_emitters(
        &world,
        entity,
        world.get::<Emissive2d>(entity).unwrap(),
        world.get::<GlobalTransform>(entity).unwrap(),
    );
    assert!(emitters.is_none());
}

#[test]
fn pending_vertices_arena_guards_reject_empty_slices_and_u32_overflow() {
    let mut arena = Vec::new();
    assert!(PendingVertices::push_arena(&mut arena, &[]).is_none());
    assert!(arena.is_empty());

    let triangle = [Vec2::ZERO, Vec2::X, Vec2::Y];
    let pushed = PendingVertices::push_arena(&mut arena, &triangle);
    assert!(matches!(
        pushed,
        Some(PendingVertices::Arena { start: 0, len: 3 })
    ));
    assert_eq!(arena, triangle);

    assert_eq!(PendingVertices::arena_range(0, 0), None);
    assert_eq!(PendingVertices::arena_range(u32::MAX as usize, 1), None);
    assert_eq!(PendingVertices::arena_range(u32::MAX as usize - 2, 3), None);
    assert_eq!(
        PendingVertices::arena_range(u32::MAX as usize - 2, 2),
        Some((u32::MAX - 2, 2))
    );
    if let Some(over_max) = (u32::MAX as usize).checked_add(1) {
        assert_eq!(PendingVertices::arena_range(over_max, 1), None);
        assert_eq!(PendingVertices::arena_range(0, over_max), None);
    }
}
