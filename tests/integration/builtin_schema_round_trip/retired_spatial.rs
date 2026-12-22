use nara::{
    core::EntityUuid,
    prelude::*,
    reflect::ComponentSchemaCatalog,
    scene::{
        authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
        cook::{cook_flattened_scene, cook_prefab},
        cooked::{
            CookedPrefab, CookedRegistry, CookedScene, CookedSceneError, UnknownComponentPolicy,
        },
    },
};

#[derive(Schema)]
#[schema(id = "nara.Transform2d", version = 1)]
struct RetiredPlanar {
    translation: Vec2,
    rotation: f32,
    scale: Vec2,
    z: f32,
}

#[derive(Schema)]
#[schema(id = "nara.Transform3d", version = 1)]
struct RetiredVolume {
    translation: Vec3,
    rotation: Quat,
    scale: Vec3,
}

fn rejects<T: Schema>(native: T) {
    assert!(
        builtin_component_schemas()
            .unwrap()
            .iter()
            .all(|schema| schema.id().as_str() != T::COMPONENT_ID)
    );
    let entity: EntityUuid = "ab700000-6231-7000-8000-000000000011".parse().unwrap();
    let mut row = SceneEntity::new(entity, "Retired spatial column");
    row.set(&native).unwrap();
    let mut document = SceneDocument::new("ab700000-6231-7000-8000-000000000012".parse().unwrap());
    document.entities.push(row);
    let catalog = ComponentSchemaCatalog::from_components([T::type_schema().unwrap()]).unwrap();
    let scene = cook_flattened_scene(&document, &catalog).unwrap();
    let prefab = cook_prefab(
        "ab700000-6231-7000-8000-000000000013".parse().unwrap(),
        &document,
        &catalog,
        |_| Err("unexpected nested prefab"),
    )
    .unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    for policy in [UnknownComponentPolicy::Reject, UnknownComponentPolicy::Skip] {
        let scene = CookedScene::parse(&scene.bytes)
            .and_then(|scene| scene.prepare_with_policy(&registry, policy).map(|_| ()));
        let prefab = CookedPrefab::parse(&prefab.bytes).and_then(|prefab| {
            prefab
                .prepare_with_policy(&registry, entity, policy)
                .map(|_| ())
        });
        for result in [scene, prefab] {
            assert!(
                matches!(&result, Err(CookedSceneError::RetiredComponent { component })
                    if *component == T::COMPONENT_ID),
                "{result:?}"
            );
        }
    }
}

#[test]
fn retired_columns_fail_nscn_and_nprf_even_under_skip_policy() {
    rejects(RetiredPlanar {
        translation: Vec2::new(3.0, -5.0),
        rotation: 0.4,
        scale: Vec2::new(2.0, -1.0),
        z: 7.0,
    });
    rejects(RetiredVolume {
        translation: Vec3::new(3.0, -5.0, 7.0),
        rotation: Quat::from_rotation_y(0.4),
        scale: Vec3::new(2.0, -1.0, 0.5),
    });
}
