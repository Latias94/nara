use nara_core::{Color, Vec3, Vec4};
use nara_reflect::Schema;
use nara_render_data::{
    MaterialAnimationTarget as Target, MaterialParameterOverrides as Overrides,
    MaterialParameterValue as Value, builtin_render_data_schemas,
};

#[test]
fn overrides_are_registered_and_round_trip_deterministically() {
    assert!(
        builtin_render_data_schemas()
            .unwrap()
            .contains(&Overrides::type_schema().unwrap())
    );
    assert_eq!(Overrides::COMPONENT_ID, "nara.MaterialParameterOverrides");
    let entries = [
        (
            Target::ShaderParameter("surface.tint".into()),
            Value::Vec4(Vec4::ONE),
        ),
        (Target::Roughness, Value::F32(1.2)),
        (Target::Metallic, Value::F32(-0.5)),
        (Target::BaseColor, Value::Color(Color::WHITE)),
        (
            Target::Emissive,
            Value::Color(Color::rgba(2.0, 0.5, 0.0, 0.25)),
        ),
    ];
    let mut first = Overrides::default();
    let mut second = Overrides::default();
    for (target, value) in entries.clone() {
        assert_eq!(
            Target::from_path(&target.field_path()),
            Some(target.clone())
        );
        first.set(target, value).unwrap();
    }
    for (target, value) in entries.into_iter().rev() {
        second.set(target, value).unwrap();
    }
    assert_eq!(
        first.encode_component().unwrap(),
        second.encode_component().unwrap()
    );
    assert_eq!(
        Overrides::decode_component((&first.encode_component().unwrap()).into()).unwrap(),
        first
    );
    let base = nara_asset::model::Material3dDescriptor::default();
    let surface = first.surface().apply(&base);
    assert_eq!(surface.metallic, 0.0);
    assert_eq!(surface.roughness, 1.0);
    assert_eq!(surface.emissive.to_vec3(), Vec3::new(2.0, 0.5, 0.0));
    assert_eq!(first.remove(&Target::Roughness), Some(Value::F32(1.0)));
    first.clear();
    assert!(first.is_empty());
}

#[test]
fn invalid_values_and_ids_are_rejected_before_insertion() {
    let mut overrides = Overrides::default();
    for (target, value) in [
        (Target::Roughness, Value::F32(f32::NAN)),
        (Target::BaseColor, Value::F32(1.0)),
        (Target::Emissive, Value::Vec4(Vec4::splat(f32::INFINITY))),
        (Target::ShaderParameter("".into()), Value::U32(0)),
        (Target::ShaderParameter("bad name".into()), Value::I32(0)),
    ] {
        assert!(overrides.set(target, value).is_err());
    }
    assert!(overrides.is_empty());
}

#[test]
fn material_paths_reject_empty_segments_and_preserve_dotted_ids() {
    use nara_reflect::ComponentFieldPath as Path;
    for path in [
        Path::from_fields(["shader", "", "flash"]),
        Path::from_fields(["shader", "flash", ""]),
        Path::from_fields(["shader", "surface..flash"]),
    ] {
        assert_eq!(Target::from_path(&path), None);
    }
    let dotted = Target::ShaderParameter("surface.flash".into());
    assert_eq!(
        Target::from_path(&dotted.field_path()),
        Some(dotted.clone())
    );
    assert_eq!(
        Target::from_path(&"shader.surface.flash".parse().unwrap()),
        Some(dotted)
    );
}

#[test]
fn material_surface_bounds_leave_linear_sprite_tint_and_hdr_emission_intact() {
    let tint = Color::rgba(-1.0, 0.5, 3.5, 1.5);
    let mut fields = Overrides::default();
    fields.set(Target::BaseColor, Value::Color(tint)).unwrap();
    fields
        .set(Target::Emissive, Value::Vec3(Vec3::new(-1.0, 0.5, 4.0)))
        .unwrap();
    assert_eq!(fields.base_color(), Some(tint));
    let base = nara_asset::model::Material3dDescriptor::default();
    let surface = fields.surface().apply(&base);
    assert_eq!(surface.base_color, Color::rgba(0.0, 0.5, 1.0, 1.0));
    assert_eq!(surface.emissive.to_vec3(), Vec3::new(0.0, 0.5, 4.0));
    nara_asset::model::Material3dAsset::new(surface.into_owned()).unwrap();
}

#[test]
fn material_shader_snapshots_preserve_negative_zero_for_every_float_shape() {
    use nara_core::Vec2;
    for (zero, negative) in [
        (Value::F32(0.0), Value::F32(-0.0)),
        (Value::Vec2(Vec2::ZERO), Value::Vec2(Vec2::new(0.0, -0.0))),
        (
            Value::Vec3(Vec3::ZERO),
            Value::Vec3(Vec3::new(0.0, -0.0, 0.0)),
        ),
        (
            Value::Vec4(Vec4::ZERO),
            Value::Vec4(Vec4::new(0.0, 0.0, 0.0, -0.0)),
        ),
    ] {
        let mut fields = Overrides::default();
        let id = Target::ShaderParameter("x".into());
        fields.set(id.clone(), zero).unwrap();
        let before = fields.shader_overrides();
        fields.set(id, negative).unwrap();
        let after = fields.shader_overrides();
        assert_ne!(before, after);
        let base = std::collections::BTreeMap::from([("x".into(), zero)]);
        let updated = after.shader_values(&base, |v| *v, |v, _| Some(v)).unwrap();
        assert!(
            after
                .shader_values(&updated, |v| *v, |v, _| Some(v))
                .is_none()
        );
    }
}
