use nara_app::{App, CoreStage};
use nara_core::Mat3;
use nara_render_core::ViewMapping2d;
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform};

use crate::camera::{ParallaxLayer2d, parallax::world_placement};

use super::*;

#[test]
fn moving_only_parallax_offset_records_a_non_degenerate_ribbon() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.add_systems(CoreStage::Extract, record_trails).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            ParallaxLayer2d {
                offset: Vec2::ZERO,
                factor: Vec2::ZERO,
            },
            Trail2d::default(),
        ))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<ParallaxLayer2d>(entity)
        .unwrap()
        .offset = Vec2::new(0.0, 5.0);
    app.update_with_delta(std::time::Duration::from_millis(16))
        .unwrap();
    let world = app.world();
    let state = world.get::<Trail2dState>(entity).unwrap();
    assert_eq!(state.point_count(), 2);
    let [start, end] = state
        .segments(world.get::<Trail2d>(entity).unwrap(), None)
        .next()
        .unwrap();
    assert_eq!(start.center, end.center);
    let (first, first_offset) = start.place(Some(Vec2::ZERO));
    let (second, second_offset) = end.place(Some(Vec2::ZERO));
    assert!((second - first).perp_dot(first_offset + second_offset) > 0.0);
}

#[test]
fn trail_segment_ends_keep_their_sampled_placement_in_each_view() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.add_systems(CoreStage::Extract, record_trails).unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform::from_xy(12.0, 8.0).with_scale(Vec2::new(-2.0, 3.0).extend(1.0)))
        .id();
    let outer = world
        .spawn((
            ChildOf(parent),
            Transform::from_xy(30.0, -20.0),
            ParallaxLayer2d {
                offset: Vec2::new(3.0, 1.0),
                factor: Vec2::new(0.5, 0.25),
            },
        ))
        .id();
    let inner = world
        .spawn((
            ChildOf(outer),
            ParallaxLayer2d {
                offset: Vec2::new(-1.0, 2.0),
                factor: Vec2::new(-0.25, 0.5),
            },
        ))
        .id();
    let entity = world
        .spawn((
            ChildOf(inner),
            Transform::from_xy(4.0, 2.0),
            Trail2d::default(),
        ))
        .id();

    let mappings = [Vec2::ZERO, Vec2::new(12.0, -8.0)].map(|center| {
        ViewMapping2d::from_orthographic_half_extents(Mat3::from_translation(center), Vec2::ONE)
            .unwrap()
    });
    let sampled_positions = |app: &App| {
        mappings.map(|mapping| {
            world_placement(app.world(), entity, mapping)
                .unwrap()
                .presented
        })
    };

    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let first = sampled_positions(&app);
    let world = app.world_mut().unwrap();
    world
        .entity_mut(parent)
        .insert(Transform::from_xy(-12.0, 16.0));
    world.entity_mut(inner).remove::<ParallaxLayer2d>();
    app.update_with_delta(std::time::Duration::from_millis(16))
        .unwrap();
    let second = sampled_positions(&app);

    let world = app.world();
    let state = world.get::<Trail2dState>(entity).unwrap();
    let trail = world.get::<Trail2d>(entity).unwrap();
    let mut segments = state.segments(trail, None);
    let [start, end] = segments.next().unwrap();
    assert!(segments.next().is_none());
    assert_ne!(first, second);
    for (index, mapping) in mappings.into_iter().enumerate() {
        let camera_center = mapping.clip_to_world(Vec2::ZERO);
        assert_eq!(
            start.parallax_anchor.place(start.center, camera_center),
            first[index]
        );
        assert_eq!(
            end.parallax_anchor.place(end.center, camera_center),
            second[index]
        );
    }
}
