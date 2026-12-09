use super::*;

#[test]
fn sprite_rest_uses_the_source_until_the_runtime_sprite_exists() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let tint = SpriteField::Tint(Color::WHITE);
    assert!(matches!(
        read_sprite_rest(&world, entity, tint),
        Err(PropertyAnimationError::MissingComponent(
            SPRITE_COMPONENT_ID
        ))
    ));

    let source_tint = Color::rgba(0.25, 0.5, 0.75, 1.0);
    world.entity_mut(entity).insert(SpriteSource {
        tint: source_tint,
        ..SpriteSource::default()
    });
    let read_tint =
        |world: &World| read_sprite_rest(world, entity, SpriteField::Tint(Color::BLACK)).unwrap();
    assert_eq!(read_tint(&world), KeyframeValue::Color(source_tint));

    world
        .entity_mut(entity)
        .insert(Sprite::from_color(Vec2::ONE, Color::BLACK));
    assert_eq!(read_tint(&world), KeyframeValue::Color(Color::BLACK));
}
