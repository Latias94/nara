use super::*;

pub(super) fn classify_field(
    shape: &ComponentValueShape,
    color_seed: Option<ColorSeed>,
    shared: Option<&ComponentValue>,
    workspace: &Workspace,
) -> (FieldWidgetKind, String, bool, Color, Vec<String>) {
    if let Some(seed) = color_seed {
        return (
            FieldWidgetKind::Color,
            seed.format_hex_srgb(),
            false,
            seed.display_color(),
            Vec::new(),
        );
    }
    if let Some(size) = controls::vector_size(shape) {
        return (
            FieldWidgetKind::Vector(size),
            String::new(),
            false,
            Color::TRANSPARENT,
            Vec::new(),
        );
    }
    match shape {
        ComponentValueShape::Scalar {
            kind: ComponentValueKind::Bool,
            ..
        } => {
            let b = shared.and_then(ComponentValue::as_bool).unwrap_or(false);
            (
                FieldWidgetKind::Bool,
                if b { "true".into() } else { "false".into() },
                b,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::Scalar {
            kind: ComponentValueKind::I64 | ComponentValueKind::U64 | ComponentValueKind::F64,
            ..
        } => {
            let text = shared
                .map(|v| format_field_text(shape, v))
                .unwrap_or_default();
            (
                FieldWidgetKind::Number,
                text,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::EntityRef => {
            let name = match shared {
                Some(ComponentValue::EntityReference(id)) => workspace
                    .session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|row| row.id == *id)
                    .map(|row| row.name.clone())
                    .unwrap_or_else(|| id.to_string()),
                _ => "None".to_owned(),
            };
            (
                FieldWidgetKind::Entity,
                name,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::AssetRef { .. }
        | ComponentValueShape::AssetProductRef { .. }
        | ComponentValueShape::StableAssetRef { .. } => {
            let text = match shared {
                Some(ComponentValue::AssetReference(id)) => workspace
                    .project
                    .asset_hint(*id)
                    .map(|p| p.as_str().to_owned())
                    .unwrap_or_else(|| id.to_string()),
                None | Some(ComponentValue::Null) => "None".to_owned(),
                Some(other) => nara_asset::AssetProductRef::decode(other.into(), "asset")
                    .ok()
                    .and_then(|product| {
                        let id = product.source_id();
                        let path = workspace.project.asset_hint(id)?;
                        if product.is_primary() {
                            return Some(path.as_str().to_owned());
                        }
                        let name = nara_editor_viewport_wgpu::assets::editor_products(
                            &workspace.project,
                            id,
                        )
                        .ok()
                        .and_then(|p| p.names.get(&product).cloned())
                        .unwrap_or_else(|| product.product().to_string());
                        Some(format!("{path}#{name}"))
                    })
                    .unwrap_or_else(|| format_field_text(shape, other)),
            };
            (
                FieldWidgetKind::Asset,
                text,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::Enum { .. } if upscaler::kind(shape).is_some() => (
            FieldWidgetKind::Text,
            shared
                .map(|v| format_field_text(shape, v))
                .unwrap_or_default(),
            false,
            Color::TRANSPARENT,
            Vec::new(),
        ),
        ComponentValueShape::Enum { variants } => {
            let options: Vec<String> = variants.iter().map(|v| v.name.clone()).collect();
            let text = shared
                .and_then(ComponentValue::as_map)
                .and_then(|m| m.keys().next())
                .cloned()
                .unwrap_or_default();
            (
                FieldWidgetKind::Enum,
                text,
                false,
                Color::TRANSPARENT,
                options,
            )
        }
        _ => {
            let text = shared
                .map(|v| format_field_text(shape, v))
                .unwrap_or_default();
            (
                FieldWidgetKind::Text,
                text,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
    }
}

pub(super) fn format_field_text(shape: &ComponentValueShape, value: &ComponentValue) -> String {
    if let Some(kind) = upscaler::kind(shape) {
        return kind.format(value);
    }
    if let Some(kind) = stops::kind(shape) {
        return kind.format(value);
    }
    match value {
        ComponentValue::Null => String::new(),
        ComponentValue::String(s) => s.clone(),
        ComponentValue::Bool(b) => b.to_string(),
        ComponentValue::I64(v) => v.to_string(),
        ComponentValue::U64(v) => v.to_string(),
        ComponentValue::F64(v) => v.get().to_string(),
        ComponentValue::List(values) if matches!(shape, ComponentValueShape::Set { .. }) => {
            let mut labels: Vec<_> = values.iter().map(format_compact).collect();
            labels.sort_unstable();
            format!("[{}]", labels.join(", "))
        }
        _ if !value_draft::supported(shape) => format_compact(value),
        _ => value_draft::ValueDraft::from_value(shape, Some(value)).copy_text(),
    }
}

pub(super) fn parse_field_text(
    shape: &ComponentValueShape,
    text: &str,
) -> Result<ComponentValue, String> {
    if let Some(kind) = stops::kind(shape) {
        return kind.parse(text);
    }
    if let Some(kind) = upscaler::kind(shape) {
        return kind.parse(text);
    }
    if let ComponentValueShape::Enum { variants } = shape {
        if let Some(variant) = variants.iter().find(|v| v.name == text.trim()) {
            let payload = match &variant.payload {
                None => ComponentValue::Null,
                Some(shape) => {
                    let mut value = ComponentValue::Map(Default::default());
                    shape.materialize_defaults(&mut value);
                    shape
                        .validate_value(&value)
                        .map_err(|_| "This variant requires a payload".to_owned())?;
                    value
                }
            };
            return Ok(ComponentValue::Map(
                [(variant.name.clone(), payload)].into(),
            ));
        }
        return Err(format!("Unknown enum variant '{text}'"));
    }
    value_draft::parse_scalar(shape, text)
}

pub(crate) fn format_compact(value: &ComponentValue) -> String {
    match value {
        ComponentValue::Bool(v) => v.to_string(),
        ComponentValue::I64(v) => v.to_string(),
        ComponentValue::U64(v) => v.to_string(),
        ComponentValue::F64(v) => format!("{:.3}", v.get()),
        ComponentValue::String(s) => format!("\"{s}\""),
        ComponentValue::Null => "None".into(),
        ComponentValue::List(v) => format!("{} items", v.len()),
        ComponentValue::Map(v) => v
            .iter()
            .map(|(k, v)| format!("{} {}", controls::label(k), format_compact(v)))
            .collect::<Vec<_>>()
            .join(" · "),
        ComponentValue::AssetReference(_) => "Asset".into(),
        ComponentValue::EntityReference(_) => "Entity".into(),
        ComponentValue::PackedU16(v) => format!("{} values", v.len()),
        ComponentValue::PackedU32(v) => format!("{} values", v.len()),
        ComponentValue::PackedF32(v) => format!("{} values", v.len()),
        ComponentValue::PackedI32(v) => format!("{} values", v.len()),
        ComponentValue::Bytes(v) => format!("{} bytes", v.len()),
    }
}
