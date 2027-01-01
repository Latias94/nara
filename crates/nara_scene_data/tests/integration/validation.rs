use nara_reflect::{ComponentValue, Schema, validate_component_value};
use nara_scene_data::{
    components::*,
    spatial::{StreamingVolume3d, StreamingVolumeShape3d, WorldWind3d},
};

#[test]
fn semantic_checks_reject_invalid_candidates_at_each_schema_entry() {
    let mut candidate = SpotLight::default().encode_component().unwrap();
    candidate
        .set_path(
            &"inner_angle".parse().unwrap(),
            ComponentValue::f64(1.0).unwrap(),
        )
        .unwrap();
    assert!(validate_component_value(&SpotLight::type_schema().unwrap(), &candidate).is_err());
    assert!(SpotLight::decode_component((&candidate).into()).is_err());
    #[cfg(feature = "cook")]
    assert!(validate_builtin_component(SpotLight::COMPONENT_ID, (&candidate).into()).is_err());
    #[cfg(feature = "cooked")]
    {
        let good = SpotLight {
            inner_angle: 0.25,
            outer_angle: 0.75,
            ..Default::default()
        };
        let mut bytes = good.encode_postcard().unwrap();
        assert_eq!(SpotLight::decode_postcard(&bytes).unwrap(), good);
        let start = bytes
            .windows(4)
            .position(|w| w == 0.25f32.to_le_bytes())
            .unwrap();
        bytes[start..start + 4].copy_from_slice(&1.0f32.to_le_bytes());
        assert!(SpotLight::decode_postcard(&bytes).is_err());
    }
}
#[test]
fn finite_and_geometry_contracts_are_codec_independent() {
    fn reject<T: Schema>(v: T) {
        assert!(v.encode_component().is_err(), "{}", T::COMPONENT_ID);
        #[cfg(feature = "cooked")]
        assert!(v.encode_postcard().is_err(), "{}", T::COMPONENT_ID);
    }
    reject(Transform::from_xyz(f32::INFINITY, 0., 0.));
    reject(WorldWind3d {
        noise_scale: 0.,
        ..Default::default()
    });
    reject(StreamingVolume3d {
        shape: StreamingVolumeShape3d::Sphere { radius: -1. },
        ..Default::default()
    });
    reject(SpatialAudio3d {
        min_distance: 42.,
        ..Default::default()
    });
    reject(Fog3dSource {
        mode: "linear".into(),
        start: 20.,
        end: 10.,
        ..Default::default()
    });
    reject(ColliderSource {
        radius: Some(-1.),
        ..Default::default()
    });
    reject(Collider3dSource {
        shape: "trimesh".into(),
        indices: nara_reflect::PackedU32(vec![0, 1, 3]),
        vertices: vec![nara_core::Vec3::ZERO; 3],
        ..Default::default()
    });
    reject(Collider3dSource {
        shape: "heightfield".into(),
        heightfield_columns: 2,
        heightfield_rows: 2,
        heights: nara_reflect::PackedF32(vec![0.; 3]),
        ..Default::default()
    });
    reject(SpriteSource {
        source_rect: Some(nara_core::Vec4::ONE),
        ..Default::default()
    });
    reject(Billboard3dSource {
        soft_depth: -1.,
        ..Default::default()
    });
    reject(ParticleEmitter3dSource {
        lifetime: 0.,
        ..Default::default()
    });
    reject(Decal3dSource {
        half_extents: nara_core::Vec3::ZERO,
        ..Default::default()
    });
    reject(Trail3dSource {
        max_points: 1,
        ..Default::default()
    });
}
#[cfg(feature = "authoring")]
#[test]
fn compact_ron_uses_native_angle_constraint() {
    use nara_scene_data::authoring::{SceneDocument, SceneEntity};
    let id = uuid::Uuid::from_u128(1).to_string();
    let mut doc = SceneDocument::new(id.parse().unwrap());
    let mut row = SceneEntity::new(id.parse().unwrap(), "light");
    row.set(&SpotLight {
        inner_angle: 0.25,
        outer_angle: 0.75,
        ..Default::default()
    })
    .unwrap();
    doc.entities.push(row);
    let ron = doc.to_ron().unwrap();
    assert!(SceneDocument::parse(&ron).is_ok());
    let invalid = ron.replace("0.25", "1.0");
    assert_ne!(invalid, ron);
    assert!(SceneDocument::parse(&invalid).is_err());
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_field_writes_validate_the_whole_component_before_commit() {
    use nara_reflect::{ComponentTypeId, RuntimeCapabilities, RuntimeComponentPermissions};
    let mut world = nara_ecs::World::new();
    let entity = world.spawn(SpotLight::default()).id();
    let mut runtime = RuntimeCapabilities::default();
    runtime
        .register::<SpotLight>(RuntimeComponentPermissions::full())
        .unwrap();
    let id = ComponentTypeId::new(SpotLight::COMPONENT_ID);
    let field = "inner_angle".parse().unwrap();
    runtime
        .write_field(
            &mut world,
            entity,
            &id,
            &field,
            ComponentValue::f64(0.25).unwrap(),
        )
        .unwrap();
    assert!(
        runtime
            .write_field(
                &mut world,
                entity,
                &id,
                &field,
                ComponentValue::f64(1.0).unwrap()
            )
            .is_err()
    );
    assert_eq!(world.get::<SpotLight>(entity).unwrap().inner_angle, 0.25);
}

#[test]
fn sprite_dimensions_borders_and_hull_rank_are_validated() {
    use nara_core::{Vec2, Vec3, Vec4};
    for s in [Vec2::ZERO, -Vec2::ONE, Vec2::splat(f32::INFINITY)] {
        assert!(
            SpriteSource {
                size: s,
                ..Default::default()
            }
            .encode_component()
            .is_err()
        );
    }
    assert!(
        SpriteSource {
            slice: Some(-Vec4::X),
            ..Default::default()
        }
        .encode_component()
        .is_err()
    );
    for vertices in [
        vec![Vec3::ZERO; 4],
        vec![Vec3::X, Vec3::ZERO, Vec3::X * 2., Vec3::X * 3.],
        vec![Vec3::X, Vec3::Y, Vec3::ZERO, Vec3::X + Vec3::Y],
    ] {
        assert!(
            Collider3dSource {
                shape: "convex_hull".into(),
                vertices,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        Collider3dSource {
            shape: "convex_hull".into(),
            vertices: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X + Vec3::Y, Vec3::Z],
            ..Default::default()
        }
        .validate()
        .is_ok()
    );
}

#[test]
fn tilemap_negative_hex_side_fails_on_decode() {
    use nara_asset::{AssetProductRef, tilemap::TileGridProjection2d};
    let mut map = TilemapSource {
        tileset: AssetProductRef::primary("9f3ee4cf-9ec6-4b17-b32d-daa4b8d42a5b".parse().unwrap()),
        tile_size: nara_core::Vec2::ONE,
        width: 1,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: 0,
        cells: vec![0].into(),
        projection: TileGridProjection2d::HexPointy {
            stagger_index: Default::default(),
            hex_side_length: 0.375,
        },
    };
    let mut value = map.encode_component().unwrap();
    assert_eq!(
        TilemapSource::decode_component((&value).into()).unwrap(),
        map
    );
    fn corrupt(v: &mut ComponentValue) -> bool {
        if let ComponentValue::Map(fields) = v {
            if let Some(length) = fields.get_mut("hex_side_length") {
                *length = ComponentValue::f64(-0.375).unwrap();
                return true;
            }
            return fields.values_mut().any(corrupt);
        }
        false
    }
    assert!(corrupt(&mut value));
    assert!(TilemapSource::decode_component((&value).into()).is_err());
    #[cfg(feature = "cooked")]
    {
        let mut bytes = map.encode_postcard().unwrap();
        assert_eq!(TilemapSource::decode_postcard(&bytes).unwrap(), map);
        let i = bytes
            .windows(4)
            .position(|w| w == 0.375f32.to_le_bytes())
            .unwrap();
        bytes[i..i + 4].copy_from_slice(&(-0.375f32).to_le_bytes());
        assert!(TilemapSource::decode_postcard(&bytes).is_err());
    }
    map.projection = TileGridProjection2d::HexFlat {
        stagger_index: Default::default(),
        hex_side_length: -0.375,
    };
    assert_eq!(map.validate(), Err(TilemapSourceError::HexSideLength));
}
