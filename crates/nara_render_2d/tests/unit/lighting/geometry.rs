use nara_ecs::World;
use nara_scene::spatial::{InheritedVisibility, Transform};

use crate::lighting::{
    LightOccluder2d, LightOccluderShape2d, MAX_LIGHT_OCCLUDERS, PointLight2d, capture_lighting_2d,
};

use super::*;

#[test]
fn empty_arena_has_a_valid_traversal_header() {
    let arena = ShadowGeometry::build(&[]);
    assert_eq!(arena.words(), &[[1, 0, 0, 0]]);
}

#[test]
fn maximum_contours_fit_the_storage_and_raster_arena() {
    let mut world = World::new();
    world.spawn((PointLight2d::default(), InheritedVisibility::VISIBLE));
    let count = LightOccluderShape2d::MAX_VERTICES;
    let vertices = (0..count)
        .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / count as f32))
        .collect();
    let shape = LightOccluderShape2d::polygon(vertices).unwrap();
    for _ in 0..MAX_LIGHT_OCCLUDERS {
        world.spawn((
            LightOccluder2d::default(),
            shape.clone(),
            Transform::default(),
            InheritedVisibility::VISIBLE,
        ));
    }
    let snapshot = capture_lighting_2d(&world).unwrap();
    let arena = ShadowGeometry::build(snapshot.selected_occluders(false));
    let words = arena.words();
    assert_eq!(
        snapshot.selected_occluders(false).len(),
        MAX_LIGHT_OCCLUDERS
    );
    let expected_node_end = 1 + (2 * MAX_LIGHT_OCCLUDERS - 1) * NODE_WORDS;
    assert_eq!(words[0][0] as usize, expected_node_end);
    assert_eq!(words[2][0], words[0][0]);
    let mut visited = 0;
    for index in (HEADER_WORDS..expected_node_end).step_by(NODE_WORDS) {
        let [next, contour, mask, _] = words[index + 1];
        assert!(next as usize > index && next as usize <= expected_node_end);
        assert_eq!(mask, 1);
        if contour != 0 {
            assert!(contour as usize >= expected_node_end);
            let [base, length, _, _] = words[contour as usize];
            assert_eq!(length as usize, count);
            assert!(base as usize + count.div_ceil(2) <= words.len());
            visited += 1;
        }
    }
    assert_eq!(visited, MAX_LIGHT_OCCLUDERS);
    let bytes = size_of_val(words);
    assert_eq!(bytes, 638_960);
    assert!(bytes < 7 * 1024 * 1024 / 10);
}

#[test]
fn the_owner_sentinel_does_not_alias_an_entity_and_keeps_generations() {
    let mut world = World::new();
    let first = world.spawn_empty().id();
    world.despawn(first);
    let reused = world.spawn_empty().id();
    let none = owner_words(None);
    let [index, generation] = owner_words(Some(reused));
    assert_eq!(nara_ecs::Entity::try_from_bits(0), None);
    assert_ne!(owner_words(Some(first)), none);
    assert_ne!(owner_words(Some(first)), [index, generation]);
    assert_eq!(
        (u64::from(generation) << 32) | u64::from(index),
        reused.to_bits()
    );
}

#[test]
fn shadow_geometry_build_into_reuses_buffer_capacities_and_matches_build() {
    let mut world = World::new();
    world.spawn((PointLight2d::default(), InheritedVisibility::VISIBLE));
    let vertices: Vec<_> = (0..6)
        .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / 6.0))
        .collect();
    let shape = LightOccluderShape2d::polygon(vertices).unwrap();
    for i in 0..32 {
        world.spawn((
            LightOccluder2d::default(),
            shape.clone(),
            Transform::from_xy(i as f32 * 0.1, 0.0),
            InheritedVisibility::VISIBLE,
        ));
    }
    let snapshot = capture_lighting_2d(&world).unwrap();
    let casters = snapshot.selected_occluders(false);

    let mut reusable = ShadowGeometry::default();
    reusable.build_into(casters);
    let expected_full = ShadowGeometry::build(casters);
    assert_eq!(reusable.words(), expected_full.words());

    let warmed = reusable.capacities();
    let words_ptr = reusable.words().as_ptr();
    assert!(warmed.0 > 0 && warmed.1 >= casters.len());

    reusable.build_into(&casters[..16]);
    assert_eq!(
        reusable.words(),
        ShadowGeometry::build(&casters[..16]).words()
    );
    assert_eq!(reusable.capacities(), warmed);
    assert_eq!(reusable.words().as_ptr(), words_ptr);

    reusable.build_into(casters);
    assert_eq!(reusable.words(), expected_full.words());
    assert_eq!(reusable.capacities(), warmed);
    assert_eq!(reusable.words().as_ptr(), words_ptr);
}
