use nara_core::Vec2;
use nara_reflect::Schema;
use nara_render_data::*;

#[test]
fn visibility_schemas_are_opt_in_and_round_trip() {
    fn round_trip<T: Schema + PartialEq + std::fmt::Debug>(value: T) {
        let encoded = value.encode_component().unwrap();
        assert_eq!(T::decode_component((&encoded).into()).unwrap(), value);
        assert_eq!(
            T::decode_postcard(&value.encode_postcard().unwrap()).unwrap(),
            value
        );
    }
    let schemas = render_visibility_schemas().unwrap();
    let builtins = builtin_render_data_schemas().unwrap();
    assert_eq!(schemas.len(), 2);
    assert!(
        schemas
            .iter()
            .all(|schema| !builtins.iter().any(|item| item.id() == schema.id()))
    );
    let shadow = LightShadow2d::default()
        .with_cast_shadows(false)
        .with_source_radius(2.);
    assert_eq!(
        shadow,
        LightShadow2d {
            casts_shadows: false,
            source_radius: 2.,
        }
    );
    round_trip(shadow);
    round_trip(LightOccluderShape2d::Rect);
    round_trip(
        LightOccluderShape2d::polygon(vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO]).unwrap(),
    );
}

#[cfg(feature = "runtime")]
#[test]
fn visibility_registration_is_repeatable() {
    let mut app = nara_app::App::new();
    app.add_plugin(nara_reflect::ComponentRegistryPlugin)
        .unwrap();
    register_render_visibility_schemas(&mut app).unwrap();
    register_render_visibility_schemas(&mut app).unwrap();
    let catalog = nara_reflect::component_registry(app.world()).unwrap();
    for schema in render_visibility_schemas().unwrap() {
        assert!(
            catalog
                .components()
                .iter()
                .any(|item| item.id() == schema.id())
        );
    }
}

#[cfg(feature = "runtime")]
#[test]
fn visibility_registration_requires_a_registry() {
    let error = register_render_visibility_schemas(&mut nara_app::App::new()).unwrap_err();
    assert!(matches!(
        *error,
        nara_scene::SceneError::Registration(
            nara_reflect::SchemaRegistrationError::MissingRegistry
        )
    ));
}

#[cfg(feature = "runtime")]
#[test]
fn visibility_plugin_registers_with_a_later_scene_registry() {
    let mut app = nara_app::App::new();
    app.add_plugin(nara_asset::AssetPlugin).unwrap();
    app.add_plugin(nara_reflect::ComponentRegistryPlugin)
        .unwrap();
    app.add_plugin(RenderVisibilityPlugin).unwrap();
    let catalog = nara_reflect::component_registry(app.world()).unwrap();
    let schemas = render_visibility_schemas().unwrap();
    for schema in &schemas {
        assert!(
            catalog
                .components()
                .iter()
                .any(|item| item.id() == schema.id())
        );
    }
    app.add_plugin(nara_scene::ScenePlugin).unwrap();
    app.update().unwrap();
    let scene = app.world().resource::<nara_scene::SceneRegistry>();
    for schema in schemas {
        assert!(scene.schema_properties(schema.id()).is_some());
    }
}

#[test]
fn occluder_codecs_reject_invalid_vertices_on_the_wire() {
    use nara_reflect::SchemaValue;
    #[derive(SchemaValue)]
    enum RawShape {
        #[schema(discriminant = 1)]
        Polygon(Vec<Vec2>),
    }
    let valid = vec![Vec2::ZERO, Vec2::X, Vec2::Y];
    let shape = LightOccluderShape2d::polygon(valid.clone()).unwrap();
    let raw = RawShape::Polygon(valid);
    assert_eq!(raw.encode().unwrap(), shape.encode_component().unwrap());
    // Dynamic floats reject NaN at construction. A finite f64 outside the f32 domain
    // must also fail before it can turn into a non-finite vertex.
    use nara_reflect::{ComponentFloat, ComponentValue};
    assert!(ComponentFloat::new(f64::NAN).is_err());
    let oversized = ComponentValue::map([(
        "Polygon",
        ComponentValue::List(vec![
            Vec2::ZERO.encode().unwrap(),
            Vec2::X.encode().unwrap(),
            ComponentValue::map([
                ("x", 0.0f32.encode().unwrap()),
                ("y", f64::MAX.encode().unwrap()),
            ]),
        ]),
    )]);
    assert!(LightOccluderShape2d::decode_component((&oversized).into()).is_err());
    let mut bytes = raw.encode_value_postcard().unwrap();
    assert_eq!(bytes, shape.encode_postcard().unwrap());
    let last = bytes.len() - 4;
    bytes[last..].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(LightOccluderShape2d::decode_postcard(&bytes).is_err());
    for vertices in [
        vec![Vec2::ZERO, Vec2::X],
        (0..65)
            .map(|i| Vec2::from_angle(i as f32 * std::f32::consts::TAU / 65.))
            .collect(),
        vec![Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::X * 2.],
        vec![Vec2::ZERO, Vec2::X, Vec2::X * 2.],
    ] {
        let raw = RawShape::Polygon(vertices);
        let dynamic = raw.encode().unwrap();
        assert!(LightOccluderShape2d::decode_component((&dynamic).into()).is_err());
        assert!(
            LightOccluderShape2d::decode_postcard(&raw.encode_value_postcard().unwrap()).is_err()
        );
    }
}
