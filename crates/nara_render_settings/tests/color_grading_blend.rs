use nara_core::source::AssetProductRef;
use nara_reflect::{ComponentSchemaVersion, ComponentValue, Schema};
use nara_render_settings::{ColorGradingLut, ColorGradingSettings, LutDomain};

fn luts() -> (ColorGradingLut, ColorGradingLut) {
    let spring = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let summer = AssetProductRef::primary("0193a100-1111-7000-8000-000000000002".parse().unwrap());
    let first = ColorGradingLut::try_from_image(16, spring).unwrap();
    let mut second = ColorGradingLut::try_from_image(16, summer).unwrap();
    second.domain = LutDomain::Linear;
    (first, second)
}

#[test]
fn lut_blend_has_v1_schema_defaults_and_round_trips_both_domains() {
    let (primary, secondary) = luts();
    let settings = ColorGradingSettings::with_lut_blend(primary.clone(), secondary, 0.625);
    assert_eq!(
        ColorGradingSettings::type_schema().unwrap().version,
        ComponentSchemaVersion(1)
    );
    let encoded = settings.encode_component().unwrap();
    assert_eq!(
        ColorGradingSettings::decode_component((&encoded).into()).unwrap(),
        settings
    );

    let ComponentValue::Map(mut fields) = encoded else {
        panic!("expected camera component fields")
    };
    fields.remove("secondary_lut");
    fields.remove("lut_blend");
    let original = ComponentValue::Map(fields);
    assert_eq!(
        ColorGradingSettings::decode_component((&original).into()).unwrap(),
        ColorGradingSettings {
            lut: Some(primary),
            ..Default::default()
        }
    );
}

#[test]
fn lut_blend_clamps_constructor_and_direct_edits() {
    let (primary, secondary) = luts();
    for (input, expected) in [
        (-1.0, 0.0),
        (2.0, 1.0),
        (0.375, 0.375),
        (f32::NAN, 0.0),
        (f32::INFINITY, 1.0),
    ] {
        let mut settings =
            ColorGradingSettings::with_lut_blend(primary.clone(), secondary.clone(), input);
        assert_eq!(settings.lut_blend, expected);
        settings.lut_blend = input;
        assert_eq!(settings.lut_blend_weight(), expected);
    }
}

#[cfg(feature = "serde")]
#[test]
fn lut_blend_serde_round_trips_and_defaults_missing_fields() {
    let (primary, secondary) = luts();
    let settings = ColorGradingSettings::with_lut_blend(primary.clone(), secondary, 0.25);
    let mut value = serde_json::to_value(&settings).unwrap();
    assert_eq!(
        serde_json::from_value::<ColorGradingSettings>(value.clone()).unwrap(),
        settings
    );
    value.as_object_mut().unwrap().remove("lut_blend");
    value.as_object_mut().unwrap().remove("secondary_lut");
    assert_eq!(
        serde_json::from_value::<ColorGradingSettings>(value).unwrap(),
        ColorGradingSettings {
            lut: Some(primary),
            ..Default::default()
        }
    );
}
