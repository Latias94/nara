use super::*;
use nara_core::EntityUuid;

#[test]
fn vfx_scene_links_preserve_product_kinds_and_skip_socket_ids() {
    let product = |n| AssetProductRef::from_bytes([n; 32]).unwrap();
    let decal = Decal3dSource {
        albedo_texture: Some(product(1)),
        normal_texture: Some(product(2)),
        orm_texture: Some(product(3)),
        ..Default::default()
    };
    let effect = VfxEffect3dSource {
        effect: product(4),
        playing: true,
        seed_override: None,
        parameter_overrides: Default::default(),
    };
    let blade = BladeTrail3dSource {
        root_socket: EntityUuid::try_from_bytes([7; 16]).unwrap(),
        tip_socket: EntityUuid::try_from_bytes([8; 16]).unwrap(),
        lifetime: 0.2,
        min_distance: 0.1,
        max_angle_radians: 0.3,
        teleport_distance: 2.,
        max_points: 32,
        color: nara_core::Color::WHITE,
        emitting: true,
        soft_depth: 0.,
        blend: Default::default(),
        lit: false,
        texture: Some(product(5)),
    };
    let links = Links3d {
        decal: Some(&decal),
        vfx_effect: Some(&effect),
        blade_trail: Some(&blade),
        ..Default::default()
    };
    let mut actual = Vec::new();
    links.visit(&mut |field, reference, kind| actual.push((field, reference, kind)));
    actual.sort_by_key(|&(_, p, _)| p);
    assert_eq!(
        actual,
        [
            ("albedo_texture", product(1), Image),
            ("normal_texture", product(2), Image),
            ("orm_texture", product(3), Image),
            ("effect", product(4), NpakEntryKind::VfxEffect3d),
            ("texture", product(5), Image)
        ]
    );
    for schema in [
        VfxEffect3dSource::type_schema(),
        Decal3dSource::type_schema(),
        BladeTrail3dSource::type_schema(),
    ] {
        schema.unwrap();
    }
}
