use nara::{
    MinimalPlugins,
    prelude::*,
    reflect::{ComponentSchemaCatalog, component_registry},
    scene::{
        authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
        cook::cook_flattened_scene,
        cooked::{CookedRegistry, CookedScene},
    },
};

#[test]
fn unified_spatial_schemas_match_runtime_and_round_trip_ron_postcard_and_cooked() {
    fn check<T: Schema + Default>(
        catalog: &ComponentSchemaCatalog,
        runtime: &ComponentSchemaCatalog,
    ) {
        let schema = T::type_schema().unwrap();
        for installed in [catalog, runtime] {
            assert_eq!(
                installed
                    .components()
                    .iter()
                    .find(|entry| entry.id() == schema.id()),
                Some(&schema),
                "{}",
                T::COMPONENT_ID
            );
        }
        assert_eq!(schema.version().0, 1);
        let default = T::default().encode_component().unwrap();
        assert_eq!(schema.authoring_initial_value(), Some(&default));
        let bytes = schema.encode_postcard_value(&default).unwrap();
        assert_eq!(
            T::decode_postcard(&bytes)
                .unwrap()
                .encode_component()
                .unwrap(),
            default
        );
    }

    let mut app = App::new();
    app.add_plugins(MinimalPlugins).unwrap();
    let catalog =
        ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
    let runtime = component_registry(app.world()).unwrap();
    assert_eq!(Transform::COMPONENT_ID, "nara.Transform");
    assert_eq!(RenderOrder2d::COMPONENT_ID, "nara.RenderOrder2d");
    assert_eq!(OriginExempt::COMPONENT_ID, "nara.OriginExempt");
    check::<Transform>(&catalog, runtime);
    check::<RenderOrder2d>(&catalog, runtime);
    check::<OriginExempt>(&catalog, runtime);

    let transform = Transform {
        translation: Vec3::new(2.0, -3.0, 7.0),
        rotation: Quat::from_rotation_z(0.4),
        scale: Vec3::new(-2.0, 0.5, 3.0),
    };
    let order = RenderOrder2d {
        layer: -4,
        sub_order: 2.5,
        y_sort_offset: Some(-3.0),
        sort_group: Some(7),
    };
    let id = "ab700000-6231-7000-8000-000000000021".parse().unwrap();
    let mut row = SceneEntity::new(id, "Unified spatial row");
    row.set(&transform).unwrap();
    row.set(&order).unwrap();
    row.set(&OriginExempt).unwrap();
    let mut document = SceneDocument::new("ab700000-6231-7000-8000-000000000022".parse().unwrap());
    document.entities.push(row);
    let ron = document.to_ron_with(catalog.components()).unwrap();
    let decoded = SceneDocument::parse_with(&ron, catalog.components()).unwrap();
    assert_eq!(decoded.entities, document.entities);
    let bytes = cook_flattened_scene(&decoded, &catalog).unwrap().bytes;
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let entities = CookedScene::parse(&bytes)
        .unwrap()
        .instantiate(app.world_mut().unwrap(), &registry)
        .unwrap();
    let entity = entities[&id];
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<Transform>(entity), Some(&transform));
    assert_eq!(app.world().get::<RenderOrder2d>(entity), Some(&order));
    assert!(app.world().get::<OriginExempt>(entity).is_some());
    assert!(
        app.world()
            .get::<GlobalTransform>(entity)
            .unwrap()
            .affine()
            .abs_diff_eq(transform.affine(), 1e-5)
    );
    assert_eq!(
        app.world()
            .get::<GlobalRenderOrder2d>(entity)
            .unwrap()
            .sub_order,
        order.sub_order
    );
}
