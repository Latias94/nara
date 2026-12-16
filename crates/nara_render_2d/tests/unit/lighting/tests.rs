use super::*;
use nara_ecs::Schedule;
use nara_scene::spatial::{ChildOf, Visibility, propagate_spatial, register_spatial};

#[test]
fn spotlight_outline_has_world_space_rays_arc_and_inner_hint() {
    let origin = Vec2::new(3.0, 4.0);
    let pose = GlobalTransform2d::from_transform(
        Transform2d::from_rotation(std::f32::consts::FRAC_PI_2)
            .with_translation(origin)
            .with_scale(Vec2::splat(2.0)),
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
            .insert(Transform2d::from_xy(4.5, 4.5));
    }
    world
        .entity_mut(last)
        .insert(Transform2d::from_xy(2.0, 0.0));
    spatial_schedule(&mut world).run(&mut world);

    let snapshot = capture_lighting_2d(&world).unwrap();
    assert_eq!(
        snapshot.occluders(),
        &[ExtractedLightOccluder2d::rect(
            Vec2::new(1.5, -0.5),
            Vec2::new(2.5, 0.5)
        )]
    );
}

#[test]
fn neutral_ambient_hidden_lights_and_invalid_inputs_skip_lighting() {
    let mut world = World::new();
    assert!(capture_lighting_2d(&world).is_none());
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(1.0, f32::INFINITY, 0.0),
    }));
    let hidden = world
        .spawn((Transform2d::default(), Visibility::Hidden))
        .id();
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
fn capture_freezes_propagated_positions_bounds_and_visibility() {
    let mut world = World::new();
    let parent = world
        .spawn(Transform2d {
            translation: Vec2::new(10.0, 20.0),
            rotation: std::f32::consts::FRAC_PI_2,
            scale: Vec2::new(-2.0, 3.0),
            ..Default::default()
        })
        .id();
    world.spawn((
        PointLight2d {
            color: Color::rgb(f32::MAX, 0.5, -1.0),
            intensity: 2.0,
            radius: 30.0,
        },
        Transform2d::from_xy(2.0, 1.0),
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
        Transform2d::from_xy(1000.0, 1000.0),
    ));
    world.spawn(LightOccluder2d {
        half_extents: Vec2::ZERO,
    });
    let hidden = world
        .spawn((Transform2d::default(), Visibility::Hidden))
        .id();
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
        let mut entity = world.spawn((PointLight2d::default(), Transform2d::from_xy(x, 0.0)));
        if index % 2 == 0 {
            entity.insert(Visibility::Visible);
        }
        lights.push((entity.id().to_bits(), x));
    }
    let mut blockers = Vec::new();
    for index in 0..2 * MAX_LIGHT_OCCLUDERS + 4 {
        let x = index as f32;
        let mut entity = world.spawn((
            LightOccluder2d::default(),
            Transform2d::from_xy(x * 0.5, 0.0),
        ));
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
            Transform2d::from_xy(200.0 + index as f32, 0.0),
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
            Transform2d::from_translation(position),
        ));
    }
    let camera = world.spawn_empty().id();
    let viewport = ViewportRect::new(0, 0, 200, 100).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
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
            Transform2d::from_translation(authored),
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
        world.get::<GlobalTransform2d>(child).unwrap().translation(),
        authored
    );
}

#[test]
fn spotlights_capture_transformed_directions_and_validate_the_cone() {
    let mut world = World::new();
    let parent = world
        .spawn(
            Transform2d::from_xy(4.0, 3.0)
                .with_rotation(std::f32::consts::FRAC_PI_2)
                .with_scale(Vec2::new(2.0, 3.0)),
        )
        .id();
    let spot = SpotLight2d {
        radius: 4.0,
        inner_angle: 0.2,
        outer_angle: 0.8,
        ..Default::default()
    };
    world.spawn((spot, ChildOf(parent), Transform2d::from_xy(1.0, 0.0)));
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
        Transform2d::from_xy(13.0, 0.0),
    ));
    let mut blockers: Vec<_> = (0..=MAX_LIGHT_OCCLUDERS)
        .map(|_| {
            world
                .spawn((
                    LightOccluder2d {
                        half_extents: Vec2::splat(0.5),
                    },
                    Transform2d::from_xy(13.0, 0.0),
                ))
                .id()
        })
        .collect();
    blockers.sort_unstable_by_key(|entity| entity.to_bits());
    world
        .entity_mut(*blockers.last().unwrap())
        .insert(Transform2d::default());
    spatial_schedule(&mut world).run(&mut world);
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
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
                .spawn((light, Transform2d::from_translation(position)))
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
            Transform2d::from_xy(2.0, 3.0)
                .with_scale(Vec2::new(-2.0, 0.5))
                .with_rotation(std::f32::consts::FRAC_PI_4),
        ))
        .id();
    world.spawn(PointLight2d::default());
    spatial_schedule(&mut world).run(&mut world);
    let snapshot = capture_lighting_2d(&world).unwrap();
    let [blocker_shape] = snapshot.occluders() else {
        panic!("expected the polygon")
    };
    let affine = world.get::<GlobalTransform2d>(blocker).unwrap().affine();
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
