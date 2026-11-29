use std::collections::BTreeMap;

use nara_core::{
    Aabb3d, Affine3A, BoundingSphere, IVec3, Mat3, Mat4, Quat, Ray3d, UVec3, Vec2, Vec3,
};
use nara_ecs::Component;
use nara_reflect::{
    ComponentFieldPath, ComponentNumericDomain, ComponentValue, ComponentValueKind,
    ComponentValueShape, Schema, validate_component_value,
};

#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[schema(
    id = "math.MotionPath",
    version = 1,
    alias = "Motion path",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
struct MotionPath {
    #[schema(id = "position", alias = "Position")]
    position: Vec2,
    #[schema(id = "speed", alias = "Speed")]
    speed: f32,
    #[schema(id = "waypoints", alias = "Waypoints")]
    waypoints: Vec<Vec2>,
}

fn motion_path() -> MotionPath {
    MotionPath {
        position: Vec2::new(1.5, -2.0),
        speed: 3.0,
        waypoints: vec![Vec2::ZERO, Vec2::new(-4.0, 5.0)],
    }
}

#[test]
fn persistent_vec2_declares_one_closed_numeric_shape_and_keeps_xy_wire_encoding() {
    let schema = MotionPath::type_schema().unwrap();
    let axis = ComponentValueShape::scalar(ComponentValueKind::F64)
        .with_numeric_domain(ComponentNumericDomain::F32);
    let vector =
        ComponentValueShape::record([("x".to_owned(), axis.clone()), ("y".to_owned(), axis)]);
    let shape = |id| {
        schema
            .fields()
            .iter()
            .find(|field| field.id().as_str() == id)
            .unwrap()
            .shape()
    };
    assert_eq!(shape("position"), &vector);
    assert_eq!(shape("waypoints"), &ComponentValueShape::list(vector));

    let expected = motion_path();
    let encoded = expected.encode_component().unwrap();
    assert_eq!(
        encoded.field("position").unwrap(),
        &ComponentValue::map([
            ("x", ComponentValue::f64(1.5).unwrap()),
            ("y", ComponentValue::f64(-2.0).unwrap()),
        ])
    );
    validate_component_value(&schema, &encoded).unwrap();
    assert_eq!(
        MotionPath::decode_component((&encoded).into()).unwrap(),
        expected
    );
}

#[test]
fn persistent_vec2_and_vector_items_reject_missing_extra_and_out_of_domain_members() {
    let schema = MotionPath::type_schema().unwrap();
    let original = motion_path().encode_component().unwrap();
    for invalid in [
        ComponentValue::map([("x", ComponentValue::f64(1.0).unwrap())]),
        ComponentValue::map([
            ("x", ComponentValue::f64(1.0).unwrap()),
            ("y", ComponentValue::f64(2.0).unwrap()),
            ("z", ComponentValue::f64(3.0).unwrap()),
        ]),
        ComponentValue::map([
            ("x", ComponentValue::f64(f64::MAX).unwrap()),
            ("y", ComponentValue::f64(0.0).unwrap()),
        ]),
        ComponentValue::map([
            ("x", ComponentValue::I64(1)),
            ("y", ComponentValue::f64(0.0).unwrap()),
        ]),
    ] {
        for field in ["position", "waypoints"] {
            let mut candidate = original.clone();
            let replacement = if field == "waypoints" {
                ComponentValue::List(vec![invalid.clone()])
            } else {
                invalid.clone()
            };
            candidate
                .replace_path(&ComponentFieldPath::from_fields([field]), replacement)
                .unwrap();
            assert!(validate_component_value(&schema, &candidate).is_err());
            assert!(MotionPath::decode_component((&candidate).into()).is_err());
        }
    }
}

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(id = "math.SpatialSample", version = 1)]
struct SpatialSample {
    cell: IVec3,
    size: UVec3,
    rotation: Quat,
    matrix3: Mat3,
    matrix4: Mat4,
    affine: Affine3A,
    ray: Ray3d,
    bounds: Aabb3d,
    probes: Vec<Option<Ray3d>>,
    regions: BTreeMap<String, Aabb3d>,
    sphere: BoundingSphere,
}

fn spatial_sample() -> SpatialSample {
    let matrix3 = Mat3::from_cols(
        Vec3::new(1.0, 2.0, 3.0),
        Vec3::new(4.0, 5.0, 6.0),
        Vec3::new(7.0, 8.0, 9.0),
    );
    let ray = Ray3d::new(Vec3::ONE, Vec3::new(2.0, 3.0, 5.0)).unwrap();
    let bounds = Aabb3d::new(Vec3::new(-1.0, -2.0, -3.0), Vec3::new(4.0, 5.0, 6.0)).unwrap();
    SpatialSample {
        cell: IVec3::new(i32::MIN, -3, i32::MAX),
        size: UVec3::new(0, u32::MAX, 1),
        rotation: Quat::from_xyzw(0.25, -0.5, 0.75, 1.0),
        matrix3,
        matrix4: Mat4::from_cols_array(&[
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0,
        ]),
        affine: Affine3A::from_mat3_translation(matrix3, Vec3::new(-3.0, 7.0, 9.0)),
        ray,
        bounds,
        probes: vec![None, Some(ray)],
        regions: BTreeMap::from([("main".into(), bounds)]),
        sphere: BoundingSphere::new(Vec3::new(3.0, 2.0, 1.0), 2.5).unwrap(),
    }
}

#[test]
fn spatial_schema_round_trips_closed_records() {
    let schema = SpatialSample::type_schema().unwrap();
    let records: &[(&str, &[&str])] = &[
        ("cell", &["x", "y", "z"]),
        ("size", &["x", "y", "z"]),
        ("rotation", &["x", "y", "z", "w"]),
        ("matrix3", &["x_axis", "y_axis", "z_axis"]),
        ("matrix4", &["x_axis", "y_axis", "z_axis", "w_axis"]),
        ("affine", &["linear", "translation"]),
        ("ray", &["origin", "direction"]),
        ("bounds", &["min", "max"]),
        ("sphere", &["center", "radius"]),
    ];
    for &(id, names) in records {
        let field = schema
            .fields()
            .iter()
            .find(|field| field.id().as_str() == id)
            .unwrap();
        let ComponentValueShape::Record { members } = field.shape() else {
            panic!("expected a record for {id}");
        };
        let member_names: Vec<_> = members.iter().map(|member| member.name.as_str()).collect();
        assert_eq!(member_names.as_slice(), names, "{id}");
    }

    let sample = spatial_sample();
    let encoded = sample.encode_component().unwrap();
    validate_component_value(&schema, &encoded).unwrap();
    assert_eq!(
        SpatialSample::decode_component((&encoded).into()).unwrap(),
        sample
    );

    #[cfg(feature = "serde")]
    {
        let ron = ron::to_string(&encoded).unwrap();
        let parsed: ComponentValue = ron::from_str(&ron).unwrap();
        assert_eq!(parsed, encoded);
        assert_eq!(
            SpatialSample::decode_component((&parsed).into()).unwrap(),
            sample
        );
    }
}

#[test]
fn spatial_schema_rejects_invalid_records_and_edits() {
    let mut sample = spatial_sample();
    let schema = SpatialSample::type_schema().unwrap();
    let original = sample.encode_component().unwrap();
    let ComponentValue::Map(mut axes) = original.field("rotation").unwrap().clone() else {
        panic!("expected quaternion coordinates");
    };
    axes.remove("w");
    let missing_axis = ComponentValue::Map(axes.clone());
    axes.insert("q".into(), ComponentValue::f64(1.0).unwrap());
    let unknown_axis = ComponentValue::Map(axes);

    let zero_direction =
        ComponentValue::map(["x", "y", "z"].map(|axis| (axis, ComponentValue::f64(0.0).unwrap())));
    for (path, replacement) in [
        ("rotation", missing_axis),
        ("rotation", unknown_axis),
        ("cell.x", ComponentValue::I64(i64::from(i32::MAX) + 1)),
        ("size.y", ComponentValue::U64(u64::from(u32::MAX) + 1)),
        ("size.z", ComponentValue::I64(-1)),
        ("matrix3.y_axis.x", ComponentValue::f64(f64::MAX).unwrap()),
        ("bounds.min.x", ComponentValue::f64(10.0).unwrap()),
        ("regions.main.max.y", ComponentValue::f64(-3.0).unwrap()),
        ("sphere.radius", ComponentValue::f64(-1.0).unwrap()),
        ("ray.direction", zero_direction.clone()),
        ("probes[1].direction", zero_direction),
        ("ray.origin.z", ComponentValue::f64(f64::MAX).unwrap()),
    ] {
        let path: ComponentFieldPath = path.parse().unwrap();
        let mut invalid = original.clone();
        invalid.replace_path(&path, replacement.clone()).unwrap();
        assert!(
            validate_component_value(&schema, &invalid).is_err(),
            "{path}"
        );
        #[cfg(feature = "postcard")]
        assert!(schema.encode_postcard_value(&invalid).is_err(), "{path}");
        assert!(
            SpatialSample::decode_component((&invalid).into()).is_err(),
            "{path}"
        );
        assert!(sample.set_field(&path, replacement).is_err(), "{path}");
        assert_eq!(sample, spatial_sample());
    }
}

#[cfg(feature = "serde")]
#[test]
fn exported_schema_catalog_preserves_geometry_constraints() {
    use nara_reflect::{__macro_support::PersistentFieldCodec, ComponentSchemaCatalog};

    let catalog =
        ComponentSchemaCatalog::from_components([SpatialSample::type_schema().unwrap()]).unwrap();
    let json = catalog.to_json_string().unwrap();
    let imported = ComponentSchemaCatalog::from_json_bytes(json.as_bytes()).unwrap();
    assert_eq!(imported, catalog);

    let schema = &imported.components()[0];
    let mut legacy = schema.clone();
    let vector_pair = |names: [&str; 2]| {
        ComponentValueShape::record(names.map(|name| (name.to_owned(), Vec3::value_shape())))
    };
    let ray = vector_pair(["origin", "direction"]);
    let bounds = vector_pair(["min", "max"]);
    for field in &mut legacy.fields {
        field.shape = match field.id().as_str() {
            "ray" => ray.clone(),
            "bounds" => bounds.clone(),
            "probes" => ComponentValueShape::list(ComponentValueShape::optional(ray.clone())),
            "regions" => ComponentValueShape::map(bounds.clone()),
            _ => continue,
        };
    }
    assert_ne!(schema.schema_hash(), legacy.schema_hash());
    #[cfg(feature = "postcard")]
    assert_eq!(schema.postcard_schema_hash(), legacy.postcard_schema_hash());

    let mut reversed = spatial_sample().encode_component().unwrap();
    reversed
        .replace_path(
            &"bounds.min.x".parse().unwrap(),
            ComponentValue::f64(10.0).unwrap(),
        )
        .unwrap();
    assert!(validate_component_value(schema, &reversed).is_err());
    validate_component_value(&legacy, &reversed).unwrap();
}

#[cfg(feature = "postcard")]
#[test]
fn spatial_schema_writes_the_same_postcard_as_native_fields() {
    use nara_reflect::__macro_support::PersistentFieldCodec;

    let schema = SpatialSample::type_schema().unwrap();
    let mut sample = spatial_sample();
    for direction in [
        Vec3::new(2.0, 3.0, 5.0),
        Vec3::splat(f32::MAX),
        Vec3::new(f32::from_bits(1), f32::from_bits(2), -0.0),
    ] {
        sample.ray = Ray3d::new(sample.ray.origin(), direction).unwrap();
        sample.probes[1] = Some(sample.ray);
        let mut authored = sample.encode_component().unwrap();
        let native = sample.encode_postcard().unwrap();
        assert_eq!(schema.encode_postcard_value(&authored).unwrap(), native);

        for path in ["ray.direction", "probes[1].direction"] {
            authored
                .replace_path(&path.parse().unwrap(), direction.encode().unwrap())
                .unwrap();
        }
        validate_component_value(&schema, &authored).unwrap();
        assert_eq!(
            SpatialSample::decode_component((&authored).into()).unwrap(),
            sample
        );
        let encoded = schema.encode_postcard_value(&authored).unwrap();
        assert_eq!(encoded, native);
        assert_eq!(
            SpatialSample::decode_postcard(&encoded)
                .unwrap()
                .encode_postcard()
                .unwrap(),
            native
        );
    }
}

#[cfg(feature = "postcard")]
#[test]
fn spatial_postcard_rejects_invalid_geometry_and_nonfinite_floats() {
    use nara_reflect::__macro_support::read_postcard_field;

    let ray = postcard::to_stdvec(&[0.0_f32; 6]).unwrap();
    assert!(read_postcard_field::<Ray3d>(&mut ray.as_slice(), "ray").is_err());
    let ray = postcard::to_stdvec(&[f32::INFINITY, 0.0, 0.0, 1.0, 0.0, 0.0]).unwrap();
    assert!(read_postcard_field::<Ray3d>(&mut ray.as_slice(), "ray").is_err());
    let bounds = postcard::to_stdvec(&[1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0]).unwrap();
    assert!(read_postcard_field::<Aabb3d>(&mut bounds.as_slice(), "bounds").is_err());
    let sphere = postcard::to_stdvec(&[0.0_f32, 0.0, 0.0, -1.0]).unwrap();
    assert!(read_postcard_field::<BoundingSphere>(&mut sphere.as_slice(), "sphere").is_err());
    let rotation = postcard::to_stdvec(&[f32::NAN, 0.0, 0.0, 1.0]).unwrap();
    assert!(read_postcard_field::<Quat>(&mut rotation.as_slice(), "rotation").is_err());
    let affine = postcard::to_stdvec(&[f32::INFINITY; 12]).unwrap();
    assert!(read_postcard_field::<Affine3A>(&mut affine.as_slice(), "affine").is_err());

    let invalid = SpatialSample {
        matrix4: Mat4::NAN,
        ..spatial_sample()
    };
    assert!(invalid.encode_component().is_err());
    assert!(invalid.encode_postcard().is_err());
}

#[test]
fn spatial_primitives_validate_their_inputs() {
    let origin = Vec3::new(2.0, 3.0, 4.0);
    let ray = Ray3d::new(origin, Vec3::new(0.0, -8.0, 0.0)).unwrap();
    assert_eq!(ray.origin(), origin);
    assert_eq!(ray.direction(), Vec3::NEG_Y);
    assert_eq!(ray.point_at(2.0), Vec3::new(2.0, 1.0, 4.0));
    assert!(Ray3d::new(origin, Vec3::ZERO).is_none());
    assert!(Ray3d::new(Vec3::NAN, Vec3::X).is_none());
    assert!(Ray3d::new(origin, Vec3::splat(f32::INFINITY)).is_none());
    let subnormal = Vec3::new(f32::from_bits(1), 0.0, 0.0);
    assert_eq!(Ray3d::new(origin, subnormal).unwrap().direction(), Vec3::X);
    let huge = Ray3d::new(origin, Vec3::splat(f32::MAX)).unwrap();
    assert!(huge.direction().is_normalized());

    let bounds = spatial_sample().bounds;
    assert_eq!(bounds.center(), Vec3::splat(1.5));
    assert_eq!(bounds.half_extents(), Vec3::new(2.5, 3.5, 4.5));
    assert!(bounds.contains(bounds.min()));
    assert!(bounds.contains(bounds.max()));
    assert!(!bounds.contains(Vec3::splat(7.0)));
    assert!(Aabb3d::new(Vec3::ONE, Vec3::ZERO).is_none());
    assert!(Aabb3d::new(Vec3::ZERO, Vec3::NAN).is_none());

    assert_eq!(BoundingSphere::new(origin, 0.0).unwrap().radius(), 0.0);
    assert!(BoundingSphere::new(Vec3::NAN, 1.0).is_none());
    assert!(BoundingSphere::new(origin, -1.0).is_none());
    assert!(BoundingSphere::new(origin, f32::INFINITY).is_none());
}

#[test]
fn affine_bounds_enclose_corners_and_round_outward() {
    let bounds = spatial_sample().bounds;
    let transform = Affine3A::from_mat3_translation(
        Mat3::from_cols(
            Vec3::new(-2.0, 0.3, 0.5),
            Vec3::new(0.9, 1.0, 0.4),
            Vec3::new(0.0, 1.6, 2.0),
        ),
        Vec3::new(5.0, -0.8, 9.0),
    );
    let transformed = bounds.transformed(transform).unwrap();
    let (min, max) = (bounds.min(), bounds.max());
    for x in [min.x, max.x] {
        for y in [min.y, max.y] {
            for z in [min.z, max.z] {
                assert!(transformed.contains(transform.transform_point3(Vec3::new(x, y, z))));
            }
        }
    }

    let point = Aabb3d::new(Vec3::ONE, Vec3::ONE).unwrap();
    let offset = Affine3A::from_translation(Vec3::splat(0.5 * f32::EPSILON));
    let shifted = point.transformed(offset).unwrap();
    assert_eq!(shifted.min(), Vec3::ONE);
    assert_eq!(shifted.max(), Vec3::splat(1.0_f32.next_up()));

    let wide = Aabb3d::new(Vec3::splat(-f32::MAX), Vec3::splat(f32::MAX)).unwrap();
    assert_eq!(wide.half_extents(), Vec3::splat(f32::MAX));
    assert_eq!(wide.transformed(Affine3A::IDENTITY), Some(wide));
    assert!(
        wide.transformed(Affine3A::from_scale(Vec3::splat(2.0)))
            .is_none()
    );
    assert!(
        bounds
            .transformed(Affine3A::from_translation(Vec3::NAN))
            .is_none()
    );
}
