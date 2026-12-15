use nara_core::{Color, Vec2};
use nara_ecs::World;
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
    assert_eq!(schemas.len(), 3);
    assert!(
        schemas
            .iter()
            .all(|schema| !builtins.iter().any(|item| item.id() == schema.id()))
    );
    round_trip(NotDecalReceiver);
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

#[test]
fn mesh_builders_use_renderer_markers_and_preserve_lod_validation() {
    let product = nara_asset::AssetProductRef::primary(
        "7eccb479-9efa-4285-a831-b0e980e6bac8".parse().unwrap(),
    );
    let layers = RenderLayers::layer(5);
    let mut world = World::new();
    let entity = Mesh3d::product(product)
        .with_layers(layers)
        .with_receive_shadows(false)
        .with_cast_shadows(false)
        .with_cast_shadows(true)
        .spawn(&mut world);
    assert_eq!(entity.get::<RenderLayers>(), Some(&layers));
    assert!(entity.contains::<NotShadowReceiver>());
    assert!(!entity.contains::<NotShadowCaster>());
    let lod = MultiMeshLod3d {
        mesh: product.into(),
        min_distance: 12.,
        max_screen_fraction: None,
    };
    let batch = MultiMesh3d::new(product, Default::default())
        .with_lods([lod])
        .with_layer_mask(layers)
        .with_cast_shadows(false)
        .with_receive_shadows(true)
        .with_displacement_margin(0.5)
        .with_visible_count(1);
    assert_eq!(batch.layers, layers.mask());
    assert!(!batch.cast_shadows && batch.receive_shadows);
    assert_eq!(batch.lods.len(), 1);
    assert_eq!(batch.visible_count, Some(1));
    batch.validate().unwrap();
    assert!(batch.with_displacement_margin(f32::NAN).validate().is_err());
}

#[test]
fn quality_toggles_only_the_requested_gi_and_occlusion_flags() {
    for (index, tier) in RenderQualityTier::ALL.into_iter().enumerate() {
        let ambient = GtaoSettings::default()
            .with_intensity(0.3)
            .with_radius(2.)
            .with_half_resolution(false)
            .with_quality_tier(tier);
        assert_eq!(ambient.half_resolution, index < 2);
        assert_eq!(
            GtaoSettings::for_quality_tier(tier).half_resolution,
            index < 2
        );
        assert_eq!((ambient.radius, ambient.intensity), (2., 0.3));
        assert_eq!(SscsSettings::for_quality_tier(tier).enabled, index > 0);
        assert_eq!(SsilSettings::for_quality_tier(tier).enabled, index >= 2);
        assert_eq!(
            DdgiVolume3d::default().with_quality_tier(tier).enabled,
            index >= 2
        );
    }
}

#[test]
fn post_process_builders_preserve_validation() {
    let painterly = PainterlySettings3d::default()
        .with_strength(0.4)
        .with_brush_radius(4.)
        .with_distance_fade(5., 15.);
    assert_eq!(painterly.strength, 0.4);
    painterly.validate().unwrap();
    let ink = InkCreaseSettings3d::default()
        .with_ink_color(Color::BLUE)
        .with_thickness(1.5)
        .with_opacity(0.6);
    assert_eq!(ink.ink_color, Color::BLUE);
    ink.validate().unwrap();
    assert!(ink.with_distance_fade(15., 5.).validate().is_err());
    assert_eq!(
        TaaSettings::default().with_blend_factor(0.2).blend_factor,
        0.2
    );
    assert_eq!(
        DepthOfFieldSettings::default()
            .with_focus_distance(12.)
            .focus_distance,
        12.
    );
    assert_eq!(
        MotionBlurSettings::default()
            .with_sample_count(12)
            .sample_count,
        12
    );
    assert!(!SsrSettings::default().with_intensity(0.).is_active());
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
