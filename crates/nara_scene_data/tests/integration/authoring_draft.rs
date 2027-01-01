use nara_core::{Vec2, Vec3};
use nara_reflect::{
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentValue, Schema, SchemaValue,
};
use nara_scene_data::{
    authoring::{SceneDocument, SceneEntity, SceneSchemaRebind, authoring_draft_catalog},
    components::{
        Collider3dSource, ColliderSource, SpotLight, SpriteSource, builtin_component_schemas,
    },
};

fn document<T: Schema>(source: T) -> SceneDocument {
    let id = uuid::Uuid::from_u128(1).to_string();
    let mut doc = SceneDocument::new(id.parse().unwrap());
    let mut row = SceneEntity::new(id.parse().unwrap(), "Subject");
    row.set(&source).unwrap();
    doc.entities.push(row);
    doc
}

fn set(doc: &mut SceneDocument, field: &str, value: ComponentValue) {
    doc.entities[0]
        .components
        .values_mut()
        .next()
        .unwrap()
        .value_mut()
        .unwrap()
        .set_path(&field.parse().unwrap(), value)
        .unwrap();
}

#[test]
fn portable_catalog_cannot_override_native_semantics_or_versions() {
    let catalog =
        ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
    let json = catalog.to_json_string().unwrap();
    let exported = ComponentSchemaCatalog::from_json_bytes(json.as_bytes()).unwrap();
    let schemas = exported.components();
    let drafts = authoring_draft_catalog(&exported).unwrap();
    for (mut doc, field, bad, replacement) in [
        (
            document(SpotLight {
                inner_angle: 0.25,
                outer_angle: 0.75,
                ..Default::default()
            }),
            "inner_angle",
            ComponentValue::f64(1.0).unwrap(),
            "1.0",
        ),
        (
            document(SpriteSource {
                size: Vec2::new(0.25, 1.0),
                ..Default::default()
            }),
            "size",
            Vec2::Y.encode().unwrap(),
            "0.0",
        ),
    ] {
        let ron = doc.to_ron().unwrap();
        let id = doc.entities[0].components.keys().next().unwrap().clone();
        assert!(!exported.get(id.as_str()).unwrap().has_value_validator());
        let mut shadow = exported.get(id.as_str()).unwrap().clone();
        shadow.version = ComponentSchemaVersion(2);
        let shadows = [shadow];
        assert_eq!(SceneDocument::parse_with(&ron, &shadows).unwrap(), doc);
        assert_eq!(doc.to_ron_with(&shadows).unwrap(), ron);
        assert!(
            SceneSchemaRebind::new(schemas, &shadows)
                .unwrap()
                .rebind_rows(&mut doc.entities, &doc.assets)
                .unwrap()
                .is_empty()
        );
        let invalid = ron.replace("0.25", replacement);
        assert_ne!(ron, invalid);
        set(&mut doc, field, bad);
        for schemas in [schemas, drafts.components(), &shadows] {
            assert!(SceneDocument::parse_with(&invalid, schemas).is_err());
            assert!(SceneDocument::parse_authoring_draft_with(&invalid, schemas).is_err());
            assert!(doc.to_ron_with(schemas).is_err());
            assert!(doc.to_ron_authoring_draft_with(schemas).is_err());
            #[cfg(any(unix, windows))]
            assert!(
                doc.to_ron_authoring_draft_for_path("test.scene.ron".as_ref(), schemas)
                    .is_err()
            );
        }
    }
}

#[test]
fn only_draft_codecs_admit_incomplete_geometry() {
    let catalog =
        ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
    let drafts = authoring_draft_catalog(&catalog).unwrap();
    let mut circle = document(ColliderSource::default());
    set(&mut circle, "radius", ComponentValue::f64(0.0).unwrap());
    for shape in [
        "mesh_bounds",
        "mesh_trimesh",
        "convex_hull_set",
        "convex_hull",
        "trimesh",
        "heightfield",
    ] {
        let mut doc = document(Collider3dSource::default());
        set(&mut doc, "shape", ComponentValue::from(shape));
        doc.entities[0]
            .components
            .extend(circle.entities[0].components.clone());
        let ron = doc.to_ron_authoring_draft_with(&[]).unwrap();
        assert_eq!(
            SceneDocument::parse_authoring_draft_with(&ron, catalog.components()).unwrap(),
            doc
        );
        assert!(doc.to_ron_with(drafts.components()).is_err());
        assert!(SceneDocument::parse_with(&ron, drafts.components()).is_err());
        #[cfg(any(unix, windows))]
        {
            let path = "wip.prefab.ron".as_ref();
            let prefab = doc.to_ron_authoring_draft_for_path(path, &[]).unwrap();
            assert!(prefab.contains("Prefab("));
            assert_eq!(
                SceneDocument::parse_authoring_draft_with(&prefab, &[]).unwrap(),
                doc
            );
            assert!(doc.to_ron_for_path(path, drafts.components()).is_err());
        }
    }
}

#[test]
fn draft_geometry_still_checks_types_choices_and_ranges() {
    for (field, bad) in [
        ("shape", ComponentValue::from("unknown")),
        ("half_height", ComponentValue::f64(0.0).unwrap()),
        ("radius", ComponentValue::f64(-1.0).unwrap()),
        ("vertices", ComponentValue::from("bad")),
    ] {
        let mut doc = document(Collider3dSource::default());
        set(&mut doc, "shape", ComponentValue::from("mesh_bounds"));
        set(&mut doc, field, bad);
        assert!(doc.to_ron_authoring_draft_with(&[]).is_err());
    }
    for (field, bad) in [
        ("radius", ComponentValue::from("bad")),
        ("half_extents", ComponentValue::Bool(false)),
        ("radius", ComponentValue::f64(f64::MAX).unwrap()),
    ] {
        let mut doc = document(ColliderSource::default());
        set(&mut doc, field, bad);
        assert!(doc.to_ron_authoring_draft_with(&[]).is_err());
    }
    let mut doc = document(Collider3dSource {
        radius: 0.25,
        ..Default::default()
    });
    set(&mut doc, "shape", ComponentValue::from("mesh_bounds"));
    let ron = doc.to_ron_authoring_draft_with(&[]).unwrap();
    for bad in [
        ron.replace("0.25", "-1.0"),
        ron.replace("0.25", "false"),
        ron.replace("mesh_bounds", "unknown"),
    ] {
        assert!(SceneDocument::parse_authoring_draft_with(&bad, &[]).is_err());
    }
}

#[test]
fn strict_trimesh_rejects_duplicate_indices_collinear_and_overflowing_triangles() {
    let vertices = vec![
        Vec3::ZERO,
        Vec3::X,
        Vec3::Y,
        Vec3::X * 2.,
        Vec3::Y * f32::MAX,
    ];
    let mut doc = document(Collider3dSource {
        shape: "trimesh".into(),
        vertices: vertices.clone(),
        indices: nara_reflect::PackedU32(vec![0, 1, 2]),
        ..Default::default()
    });
    assert!(doc.to_ron().is_ok());
    for indices in [[0, 0, 0], [0, 1, 3], [0, 1, 4]] {
        let source = Collider3dSource {
            shape: "trimesh".into(),
            vertices: vertices.clone(),
            indices: nara_reflect::PackedU32(indices.to_vec()),
            ..Default::default()
        };
        assert!(source.validate().is_err());
        set(
            &mut doc,
            "indices",
            ComponentValue::PackedU32(indices.to_vec()),
        );
        assert!(doc.entities[0].typed::<Collider3dSource>().is_err());
        assert!(doc.to_ron().is_err());
        let draft = doc.to_ron_authoring_draft_with(&[]).unwrap();
        assert!(SceneDocument::parse(&draft).is_err());
    }
}
