use super::*;

#[test]
fn invalid_parallax_inputs_preserve_the_authored_placement() {
    let entity = Entity::from_raw_u32(1).unwrap();
    let parent = Entity::from_raw_u32(2).unwrap();
    let mapping =
        ViewMapping2d::from_orthographic_half_extents(nara_core::Mat3::IDENTITY, Vec2::ONE)
            .unwrap();
    let node = |parent_affine: Affine2, layer: ParallaxLayer2d| {
        placement(entity, mapping, 2, &mut Vec::new(), |id| {
            Some(if id == entity {
                Node {
                    parent: Some(parent),
                    global: Some(Affine2::IDENTITY),
                    local: Some(Vec2::ONE),
                    layer: Some(layer),
                }
            } else {
                Node {
                    parent: None,
                    global: Some(parent_affine),
                    local: None,
                    layer: None,
                }
            })
        })
    };
    let layer = ParallaxLayer2d {
        offset: Vec2::new(3.0, 5.0),
        factor: Vec2::ONE,
    };
    let parent_affine = Affine2::from_scale(Vec2::new(2.0, -3.0));
    assert_eq!(
        node(parent_affine, layer).unwrap().presented,
        Vec2::new(6.0, -15.0)
    );
    assert!(node(Affine2::from_scale(Vec2::X), layer).is_none());
    assert!(node(Affine2::from_translation(Vec2::NAN), layer).is_none());
    assert!(
        node(
            parent_affine,
            ParallaxLayer2d {
                factor: Vec2::splat(f32::INFINITY),
                ..layer
            }
        )
        .is_none()
    );
}
