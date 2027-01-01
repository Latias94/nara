use nara_core::Color;
use nara_ecs::World;
use nara_reflect::Schema;
use nara_render_data::{RenderLayers, RenderQualityTier};
use nara_render_data_3d::*;

#[test]
fn visibility_3d_schemas_are_opt_in_and_round_trip() {
    fn round_trip<T: Schema + PartialEq + std::fmt::Debug>(value: T) {
        let encoded = value.encode_component().unwrap();
        assert_eq!(T::decode_component((&encoded).into()).unwrap(), value);
        assert_eq!(
            T::decode_postcard(&value.encode_postcard().unwrap()).unwrap(),
            value
        );
    }
    let schemas = render_visibility_3d_schemas().unwrap();
    let builtins = builtin_render_data_3d_schemas().unwrap();
    assert_eq!(schemas.len(), 1);
    assert!(
        schemas
            .iter()
            .all(|schema| !builtins.iter().any(|item| item.id() == schema.id()))
    );
    round_trip(NotDecalReceiver);
}

#[cfg(feature = "runtime")]
#[test]
fn visibility_3d_registration_is_repeatable() {
    let mut app = nara_app::App::new();
    app.add_plugin(nara_reflect::ComponentRegistryPlugin)
        .unwrap();
    register_render_visibility_3d_schemas(&mut app).unwrap();
    register_render_visibility_3d_schemas(&mut app).unwrap();
    let catalog = nara_reflect::component_registry(app.world()).unwrap();
    for schema in render_visibility_3d_schemas().unwrap() {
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
fn visibility_3d_registration_requires_a_registry() {
    let error = register_render_visibility_3d_schemas(&mut nara_app::App::new()).unwrap_err();
    assert!(matches!(
        *error,
        nara_scene::SceneError::Registration(
            nara_reflect::SchemaRegistrationError::MissingRegistry
        )
    ));
}

#[cfg(feature = "runtime")]
#[test]
fn visibility_3d_plugin_registers_with_a_later_scene_registry() {
    let mut app = nara_app::App::new();
    app.add_plugin(nara_asset::AssetPlugin).unwrap();
    app.add_plugin(nara_reflect::ComponentRegistryPlugin)
        .unwrap();
    app.add_plugin(RenderVisibility3dPlugin).unwrap();
    let catalog = nara_reflect::component_registry(app.world()).unwrap();
    let schemas = render_visibility_3d_schemas().unwrap();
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
        material: None,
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
        // The shared preset reserves full-resolution GTAO for Ultra.
        let half_resolution = !matches!(tier, RenderQualityTier::Ultra);
        assert_eq!(ambient.half_resolution, half_resolution);
        assert_eq!(
            GtaoSettings::for_quality_tier(tier).half_resolution,
            half_resolution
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
