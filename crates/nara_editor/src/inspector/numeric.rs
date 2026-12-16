use nara_reflect::{ComponentValue, ComponentValueKind, ComponentValueShape};

pub(crate) fn displayed(value: &ComponentValue) -> Option<f64> {
    match value {
        ComponentValue::F64(value) => Some(value.get()),
        ComponentValue::I64(value) => i32::try_from(*value).ok().map(f64::from),
        ComponentValue::U64(value) => u32::try_from(*value).ok().map(f64::from),
        _ => None,
    }
}

pub(crate) fn draft_text(shape: &ComponentValueShape, value: f64) -> String {
    match shape.value_kind() {
        ComponentValueKind::I64 | ComponentValueKind::U64 => value.round().to_string(),
        _ => value.to_string(),
    }
}
