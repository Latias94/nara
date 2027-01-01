//! Compile with rustc --test against the workspace nara_reflect with Postcard enabled.
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

#[derive(Debug, PartialEq, SchemaValue)]
#[schema(crate = "nara_reflect")]
struct Payload {
    value: u32,
    #[schema(skip, default = Self::init())]
    cache: u32,
}

impl Payload {
    fn init() -> u32 {
        17
    }
}

#[derive(Schema)]
#[schema(crate = "nara_reflect", id = "test.PayloadHolder", version = 1, validate = Self::validate)]
struct Holder {
    payload: Payload,
}

impl Holder {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        if self.payload.value <= self.payload.cache {
            Ok(())
        } else {
            Err(ComponentCodecError::invalid_field(
                "payload",
                "value within cached limit",
            ))
        }
    }
}

#[test]
fn nested_skipped_state_cannot_mask_an_invalid_payload() {
    let original = Holder {
        payload: Payload {
            value: 18,
            cache: 99,
        },
    };
    assert!(original.encode_component().is_err());
    assert!(original.encode_postcard().is_err());
}

#[test]
fn nested_self_default_round_trips_in_the_postcard_visitor() {
    let original = Holder {
        payload: Payload { value: 5, cache: 0 },
    };
    let bytes = original.encode_postcard().unwrap();
    let decoded = Holder::decode_postcard(&bytes).unwrap();
    assert_eq!(
        decoded.payload,
        Payload {
            value: 5,
            cache: 17
        }
    );
}

#[derive(Schema)]
#[schema(crate = "nara_reflect", id = "test.Validated", version = 1, validate = component)]
struct Validated {
    value: u32,
    #[schema(skip, default = 7)]
    cache: u32,
}

fn component(value: &Validated) -> Result<(), ComponentCodecError> {
    if value.value == value.cache {
        Ok(())
    } else {
        Err(ComponentCodecError::invalid_field(
            "value",
            "equal to the default cache",
        ))
    }
}

#[test]
fn free_component_validator_reads_defaulted_cache_in_both_codecs() {
    let valid = Validated {
        value: 7,
        cache: 99,
    };
    let fields = valid.encode_component().unwrap();
    let bytes = valid.encode_postcard().unwrap();
    for decoded in [
        Validated::decode_component((&fields).into()).unwrap(),
        Validated::decode_postcard(&bytes).unwrap(),
    ] {
        assert_eq!((decoded.value, decoded.cache), (7, 7));
    }
    let invalid = Validated {
        value: 99,
        cache: 99,
    };
    assert!(invalid.encode_component().is_err());
    assert!(invalid.encode_postcard().is_err());
}
