use nara_core::{Color, Vec3};
use nara_reflect::{ComponentValue, Schema};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    DdgiVolume3d, GiDirtyRegion3d, GiDirtyRegionShape3d, GiEmissiveProxy3d, GiEmissiveProxyShape3d,
};
use nara_scene::spatial::Transform;

fn round_trip<T: Schema + PartialEq + std::fmt::Debug>(value: &T) {
    let schema = T::type_schema().unwrap();
    assert_eq!(schema.version.0, 1);
    let encoded = value.encode_component().unwrap();
    assert_eq!(&T::decode_component((&encoded).into()).unwrap(), value);
    let bytes = value.encode_postcard().unwrap();
    assert_eq!(&T::decode_postcard(&bytes).unwrap(), value);
    assert_eq!(schema.encode_postcard_value(&encoded).unwrap(), bytes);
}

#[test]
fn ddgi_influences_round_trip_v1_and_require_transforms() {
    let dirty = GiDirtyRegion3d {
        shape: GiDirtyRegionShape3d::Box {
            half_extents: Vec3::new(1.0, 2.0, 3.0),
        },
        render_layers: RenderLayers::layer(61),
        ..Default::default()
    };
    let proxy = GiEmissiveProxy3d {
        shape: GiEmissiveProxyShape3d::Box {
            half_extents: Vec3::new(0.5, 1.0, 2.0),
        },
        color: Color::rgb(1.4, 0.7, 0.11),
        intensity: 16.0,
        render_layers: RenderLayers::layer(45),
        ..Default::default()
    };
    round_trip(&dirty);
    round_trip(&proxy);
    round_trip(&GiDirtyRegion3d::default());
    round_trip(&GiEmissiveProxy3d::default());
    let mut world = nara_ecs::World::new();
    assert!(world.spawn(dirty).contains::<Transform>());
    assert!(world.spawn(proxy).contains::<Transform>());
}

#[test]
fn ddgi_influence_schemas_reject_invalid_parameters() {
    for value in [
        GiDirtyRegion3d {
            shape: GiDirtyRegionShape3d::Sphere {
                radius: f32::INFINITY,
            },
            ..Default::default()
        },
        GiDirtyRegion3d {
            shape: GiDirtyRegionShape3d::Box {
                half_extents: Vec3::new(1.0, 0.0, 2.0),
            },
            ..Default::default()
        },
        GiDirtyRegion3d {
            urgency: -0.1,
            ..Default::default()
        },
        GiDirtyRegion3d {
            min_hysteresis: 0.99,
            ..Default::default()
        },
    ] {
        assert!(value.encode_component().is_err());
    }
    for value in [
        GiEmissiveProxy3d {
            shape: GiEmissiveProxyShape3d::Sphere { radius: -0.25 },
            ..Default::default()
        },
        GiEmissiveProxy3d {
            shape: GiEmissiveProxyShape3d::Box {
                half_extents: Vec3::splat(f32::NAN),
            },
            ..Default::default()
        },
        GiEmissiveProxy3d {
            intensity: -1.0,
            ..Default::default()
        },
        GiEmissiveProxy3d {
            range: 0.0,
            ..Default::default()
        },
        GiEmissiveProxy3d {
            color: Color::rgb(1.0, -0.5, 0.0),
            ..Default::default()
        },
    ] {
        assert!(value.encode_component().is_err());
    }
}

#[test]
fn ddgi_settings_default_the_optional_adaptive_strength() {
    let defaults = DdgiVolume3d::default();
    round_trip(&defaults);
    let ComponentValue::Map(mut fields) = defaults.encode_component().unwrap() else {
        panic!("expected a structured component");
    };
    fields.remove("adaptive_hysteresis_strength").unwrap();
    assert_eq!(
        DdgiVolume3d::decode_component((&ComponentValue::Map(fields)).into()).unwrap(),
        defaults
    );
    assert!(
        DdgiVolume3d {
            adaptive_hysteresis_strength: 1.1,
            ..defaults
        }
        .encode_component()
        .is_err()
    );
}
