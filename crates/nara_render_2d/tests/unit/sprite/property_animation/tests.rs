use super::*;

#[test]
fn rejects_wrong_types_integer_overflow_and_invalid_uv_rectangles() {
    for (name, value) in [
        ("flip_x", KeyframeValue::I64(1)),
        ("flip_y", KeyframeValue::F32(0.0)),
        ("layer", KeyframeValue::I64(i64::MAX)),
        ("sort_key", KeyframeValue::I64(i64::MIN)),
        ("anchor", KeyframeValue::Vec2(Vec2::NAN)),
        ("texture_region", KeyframeValue::Vec4(Vec4::ONE)),
    ] {
        assert!(sprite_field(Some(name), &value).is_err());
    }
}

#[test]
fn sprite_rest_before_hydration_matches_the_authored_flip_and_layer() {
    let mut world = World::new();
    let entity = world
        .spawn(SpriteSource {
            flip_x: true,
            flip_y: true,
            layer: -8,
            ..SpriteSource::default()
        })
        .id();
    for (field, expected) in [
        (SpriteField::FlipX(false), KeyframeValue::Bool(true)),
        (SpriteField::FlipY(false), KeyframeValue::Bool(true)),
        (SpriteField::Layer(1), KeyframeValue::I64(-8)),
        (SpriteField::SortKey(1), KeyframeValue::I64(0)),
        (
            SpriteField::Anchor(Vec2::ONE),
            KeyframeValue::Vec2(Vec2::ZERO),
        ),
        (
            SpriteField::TextureRegion(None),
            KeyframeValue::Vec4(Vec4::ZERO),
        ),
    ] {
        assert_eq!(read_sprite_rest(&world, entity, field).unwrap(), expected);
    }
}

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
