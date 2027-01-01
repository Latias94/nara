//! Compile with rustc --edition=2024 --test and --extern nara_render_frame with material enabled.
#![deny(unused_qualifications)]

use nara_render_frame::material::{
    MaterialBindings, MaterialDeclarationError as Error, MaterialParameterValue as Value,
    MaterialParameters,
};

#[derive(Debug, PartialEq, MaterialParameters)]
#[material(crate = ::nara_render_frame::material)]
struct Params {
    enabled: bool,
    #[material(id = "surface.gain")]
    gain: f32,
}

#[derive(MaterialBindings)]
#[material(crate = ::nara_render_frame::material)]
struct Bindings {
    #[material(parameters)]
    params: Params,
}

#[test]
fn layout_and_codecs_agree_on_mixed_errors() {
    let layout = Params::parameter_layout().unwrap();
    let bindings = Bindings {
        params: Params {
            enabled: true,
            gain: 1.0,
        },
    };
    let params = bindings.parameters();
    let valid = params.parameter_values().unwrap();
    assert_eq!(Params::from_parameter_values(&valid).unwrap(), *params);
    for flag in [1, 2] {
        for gain in [
            None,
            Some(Value::F32(1.0)),
            Some(Value::F32(f32::NAN)),
            Some(Value::F32(f32::INFINITY)),
            Some(Value::F32(f32::NEG_INFINITY)),
            Some(Value::I32(1)),
        ] {
            for extras in [0, 1, 2] {
                let mut values = valid.clone();
                values.insert("enabled".into(), Value::U32(flag));
                values.remove("surface.gain");
                if let Some(gain) = gain {
                    values.insert("surface.gain".into(), gain);
                }
                for key in ["z", "a"].into_iter().take(extras) {
                    values.insert(key.into(), Value::I32(0));
                }
                let expected = layout.validate_values(&values).and_then(|()| match flag {
                    1 => Ok(()),
                    _ => Err(Error::InvalidBooleanParameter("enabled".into())),
                });
                assert_eq!(
                    Params::from_parameter_values(&values).map(|_| ()),
                    expected,
                    "{values:?}"
                );
            }
        }
    }
}
