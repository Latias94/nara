#![cfg(feature = "cook")]
use bevy_ecs::{component::Component, world::World};
use nara_core::{Vec2, Vec3};
use nara_reflect::{ComponentSchemaCatalog, Schema, validate_component_value};
use nara_scene::{
    Spline2d, Spline3d, SplineCurve2d, SplineCurve3d, SplineKind, SplineKnot2d,
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    cook::cook_scene,
    cooked::{CookedRegistry, CookedScene},
};

fn round_trip<T: Component + Schema + Default>(edited: T) {
    let schemas = builtin_component_schemas().unwrap();
    let schema = schemas
        .iter()
        .find(|schema| schema.id.as_str() == T::COMPONENT_ID)
        .unwrap();
    assert_eq!(schema.version.get(), 1);
    assert_eq!(schema.group(), Some("Spatial"));
    let mut document = SceneDocument::new("0193f990-1111-7000-8000-000000000001".parse().unwrap());
    let first = T::default().encode_component().unwrap();
    let second = edited.encode_component().unwrap();
    assert_eq!(schema.authoring_initial_value(), Some(&first));
    assert_ne!(first, second);
    for (index, value) in [(1, T::default()), (2, edited)] {
        let mut row = SceneEntity::new(
            format!("0193f990-1111-7000-8001-{index:012}")
                .parse()
                .unwrap(),
            "Spline",
        );
        row.set(&value).unwrap();
        document.entities.push(row);
    }
    let parsed = SceneDocument::parse(&document.to_ron().unwrap()).unwrap();
    let output = cook_scene(&parsed, &ComponentSchemaCatalog::default(), |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let mut world = World::new();
    let entities = CookedScene::parse(&output.bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let mut exported = parsed.clone();
    for (row, expected) in exported.entities.iter_mut().zip([&first, &second]) {
        validate_component_value(schema, expected).unwrap();
        assert_eq!(
            &row.typed::<T>()
                .unwrap()
                .unwrap()
                .encode_component()
                .unwrap(),
            expected
        );
        let live = world.get::<T>(entities[&row.id]).unwrap();
        assert_eq!(&live.encode_component().unwrap(), expected);
        row.components.clear();
        row.set(live).unwrap();
    }
    let exported = SceneDocument::parse(&exported.to_ron().unwrap()).unwrap();
    for (row, expected) in exported.entities.iter().zip([first, second]) {
        assert_eq!(
            row.typed::<T>()
                .unwrap()
                .unwrap()
                .encode_component()
                .unwrap(),
            expected
        );
    }
}

#[cfg(feature = "runtime")]
#[test]
fn scene_plugin_registers_both_splines_for_reflection() {
    let mut app = nara_app::App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        nara_scene::ScenePlugin,
    ))
    .unwrap();
    let catalog = nara_reflect::component_registry(app.world()).unwrap();
    for schema in [
        Spline2d::type_schema().unwrap(),
        Spline3d::type_schema().unwrap(),
    ] {
        assert!(catalog.components().contains(&schema));
    }
}
#[test]
fn spline2d_round_trips_bezier() {
    let spline = Spline2d {
        curve: SplineCurve2d::Bezier {
            knots: vec![
                SplineKnot2d {
                    position: Vec2::ZERO,
                    handle_in: Vec2::NEG_X,
                    handle_out: Vec2::Y,
                },
                SplineKnot2d {
                    position: Vec2::X,
                    handle_in: Vec2::ONE,
                    handle_out: Vec2::X * 2.0,
                },
            ],
        },
        closed: false,
    };
    assert!(spline.build().is_ok());
    round_trip(spline);
}
#[test]
fn spline3d_round_trips_closed_path_and_frame_hint() {
    let spline = Spline3d {
        curve: SplineCurve3d::CatmullRom {
            points: vec![Vec3::ZERO, Vec3::X, Vec3::ONE],
            kind: SplineKind::Chordal,
        },
        closed: true,
        up_hint: Some(Vec3::Z),
    };
    assert!(spline.build().is_ok());
    round_trip(spline);
}
