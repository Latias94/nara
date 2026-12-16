use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
};

use nara_asset::{AssetProductRef, AssetRef, ImportedProductId};
use nara_core::{AssetId, EntityUuid, Vec3};
use nara_reflect::SchemaValue;
use nara_reflect::{
    ComponentValue, ComponentValueKind, ComponentValueShape, decode_asset_reference_value,
    encode_asset_reference_value,
};

#[derive(Default, Clone, Debug, PartialEq)]
pub struct RootDraft {
    pub node: Option<ValueDraft>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ValueDraft {
    Null,
    Bool(Option<bool>),
    Text {
        text: String,
        entered: bool,
    },
    Record {
        members: Vec<(String, ValueDraft)>,
        confirmed: bool,
    },
    Optional {
        value: Option<Box<ChildDraft>>,
        pending: Option<Box<ChildDraft>>,
        chosen: bool,
    },
    List {
        items: Vec<ChildDraft>,
        pending: Option<Box<ChildDraft>>,
        confirmed: bool,
    },
    Map {
        entries: BTreeMap<String, ChildDraft>,
        pending: Option<(String, bool, Box<ChildDraft>)>,
        confirmed: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChildDraft {
    pub id: u64,
    pub node: ValueDraft,
}

impl ChildDraft {
    pub fn new(node: ValueDraft) -> Self {
        static NEXT_ROW: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ROW.fetch_add(1, Ordering::Relaxed),
            node,
        }
    }
}

impl ValueDraft {
    /// A lossless recovery view includes invalid text and unfinished child drafts.
    pub fn copy_text(&self) -> String {
        match self {
            Self::Text { text, .. } => text.clone(),
            Self::Null => "null".to_owned(),
            Self::Bool(value) => {
                value.map_or_else(|| "<unconfirmed>".to_owned(), |value| value.to_string())
            }
            Self::Record { members, .. } => members
                .iter()
                .map(|(name, value)| format!("{name}: {}", value.copy_text()))
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Optional { value, pending, .. } => {
                let mut text = value
                    .as_ref()
                    .map_or_else(|| "null".to_owned(), |value| value.node.copy_text());
                if let Some(pending) = pending {
                    text.push_str(&format!("\nUnconfirmed Some: {}", pending.node.copy_text()));
                }
                text
            }
            Self::List { items, pending, .. } => {
                let mut text = items
                    .iter()
                    .map(|child| child.node.copy_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                if let Some(pending) = pending {
                    text.push_str(&format!("\nUnconfirmed item: {}", pending.node.copy_text()));
                }
                text
            }
            Self::Map {
                entries, pending, ..
            } => {
                let mut text = entries
                    .iter()
                    .map(|(key, value)| format!("{key}: {}", value.node.copy_text()))
                    .collect::<Vec<_>>()
                    .join("\n");
                if let Some((key, _, pending)) = pending {
                    text.push_str(&format!(
                        "\nUnconfirmed entry {key}: {}",
                        pending.node.copy_text()
                    ));
                }
                text
            }
        }
    }

    pub fn new(shape: &ComponentValueShape) -> Self {
        Self::from_value(shape, None)
    }

    pub fn from_value(shape: &ComponentValueShape, source: Option<&ComponentValue>) -> Self {
        if array_text(shape) {
            return Self::Text {
                text: source.map_or_else(String::new, |v| scalar_text(shape, v)),
                entered: source.is_some(),
            };
        }
        match shape {
            ComponentValueShape::Scalar {
                kind: ComponentValueKind::Null,
                ..
            } => Self::Null,
            ComponentValueShape::Scalar {
                kind: ComponentValueKind::Bool,
                ..
            } => Self::Bool(source.and_then(ComponentValue::as_bool)),
            ComponentValueShape::EntityRef
            | ComponentValueShape::Scalar { .. }
            | ComponentValueShape::Bitmask { .. }
            | ComponentValueShape::AssetRef { .. }
            | ComponentValueShape::AssetProductRef { .. }
            | ComponentValueShape::StableAssetRef { .. } => Self::Text {
                text: source.map_or_else(String::new, |value| scalar_text(shape, value)),
                entered: source.is_some(),
            },
            ComponentValueShape::Record { members } => Self::Record {
                members: members
                    .iter()
                    .map(|member| {
                        (
                            member.name.clone(),
                            Self::from_value(
                                &member.shape,
                                source
                                    .and_then(|value| value.get(&member.name))
                                    .or(member.default_value.as_ref()),
                            ),
                        )
                    })
                    .collect(),
                confirmed: source.is_some() || !members.is_empty(),
            },
            ComponentValueShape::Optional { value: shape } => Self::Optional {
                value: source
                    .filter(|value| **value != ComponentValue::Null)
                    .map(|value| Box::new(ChildDraft::new(Self::from_value(shape, Some(value))))),
                pending: None,
                chosen: source.is_some(),
            },
            ComponentValueShape::List { item } => Self::List {
                items: match source {
                    Some(ComponentValue::List(values)) => values
                        .iter()
                        .map(|value| ChildDraft::new(Self::from_value(item, Some(value))))
                        .collect(),
                    _ => Vec::new(),
                },
                pending: None,
                confirmed: source.is_some(),
            },
            ComponentValueShape::Map { value: shape } => Self::Map {
                entries: match source {
                    Some(ComponentValue::Map(values)) => values
                        .iter()
                        .map(|(key, value)| {
                            (
                                key.clone(),
                                ChildDraft::new(Self::from_value(shape, Some(value))),
                            )
                        })
                        .collect(),
                    _ => BTreeMap::new(),
                },
                pending: None,
                confirmed: source.is_some(),
            },
            ComponentValueShape::DynamicMap { .. } => Self::Text {
                text: String::new(),
                entered: false,
            },
            ComponentValueShape::Opaque { .. }
            | ComponentValueShape::KeyedList { .. }
            | ComponentValueShape::Set { .. }
            | ComponentValueShape::Enum { .. } => {
                unreachable!("unsupported shapes never open a draft")
            }
        }
    }

    pub fn value(&self, shape: &ComponentValueShape) -> Result<ComponentValue, String> {
        let value = match (self, shape) {
            (Self::Null, _) => ComponentValue::Null,
            (Self::Bool(value), _) => ComponentValue::Bool(value.ok_or("Choose true or false")?),
            (Self::Text { text, entered, .. }, _) => {
                if !entered {
                    return Err("Enter a value explicitly".to_owned());
                }
                parse_scalar(shape, text)?
            }
            (
                Self::Record {
                    members: values,
                    confirmed,
                },
                ComponentValueShape::Record { members },
            ) => {
                if !confirmed {
                    return Err("Confirm the empty record explicitly".to_owned());
                }
                ComponentValue::Map(
                    values
                        .iter()
                        .zip(members)
                        .map(|((name, draft), member)| {
                            draft
                                .value(&member.shape)
                                .map(|value| (name.clone(), value))
                                .map_err(|error| format!("{name}: {error}"))
                        })
                        .collect::<Result<_, _>>()?,
                )
            }
            (
                Self::Optional {
                    value,
                    pending,
                    chosen,
                },
                ComponentValueShape::Optional { value: shape },
            ) => {
                if pending.is_some() {
                    return Err("Confirm or cancel the Some draft".to_owned());
                }
                if !chosen {
                    return Err("Choose Null or Some explicitly".to_owned());
                }
                value
                    .as_ref()
                    .map_or(Ok(ComponentValue::Null), |value| value.node.value(shape))?
            }
            (
                Self::List {
                    items,
                    pending,
                    confirmed,
                },
                ComponentValueShape::List { item },
            ) => {
                if pending.is_some() {
                    return Err("Confirm or cancel the new list item".to_owned());
                }
                if !confirmed {
                    return Err("Confirm the empty list or add an item".to_owned());
                }
                ComponentValue::List(
                    items
                        .iter()
                        .map(|draft| draft.node.value(item))
                        .collect::<Result<_, _>>()?,
                )
            }
            (
                Self::Map {
                    entries,
                    pending,
                    confirmed,
                },
                ComponentValueShape::Map { value: shape },
            ) => {
                if pending.is_some() {
                    return Err("Confirm or cancel the new map entry".to_owned());
                }
                if !confirmed {
                    return Err("Confirm the empty map or insert an entry".to_owned());
                }
                ComponentValue::Map(
                    entries
                        .iter()
                        .map(|(key, draft)| {
                            draft.node.value(shape).map(|value| (key.clone(), value))
                        })
                        .collect::<Result<_, _>>()?,
                )
            }
            _ => return Err("The field shape changed; reopen the draft".to_owned()),
        };
        shape
            .validate_value(&value)
            .map_err(|error| error.to_string())?;
        Ok(value)
    }
}

pub fn array_text(shape: &ComponentValueShape) -> bool {
    matches!(shape,ComponentValueShape::List{item} if Vec3::value_shape().as_ref().ok()==Some(item.as_ref()))
        || matches!(
            shape.value_kind(),
            ComponentValueKind::PackedU32 | ComponentValueKind::PackedF32
        )
}

pub fn supported(shape: &ComponentValueShape) -> bool {
    if array_text(shape) {
        return true;
    }
    match shape {
        ComponentValueShape::Scalar { .. }
        | ComponentValueShape::Bitmask { .. }
        | ComponentValueShape::EntityRef
        | ComponentValueShape::AssetRef { .. }
        | ComponentValueShape::AssetProductRef { .. }
        | ComponentValueShape::StableAssetRef { .. } => !matches!(
            shape.value_kind(),
            ComponentValueKind::PackedU16
                | ComponentValueKind::PackedI32
                | ComponentValueKind::Bytes
        ),
        ComponentValueShape::Optional { value } => supported(value),
        ComponentValueShape::Record { members } => {
            members.iter().all(|member| supported(&member.shape))
        }
        ComponentValueShape::List { item } => scalar_item(item),
        ComponentValueShape::Map { value } => scalar_item(value),
        // Collection controls currently support scalar items, not keyed Record rows.
        ComponentValueShape::DynamicMap { .. }
        | ComponentValueShape::Opaque { .. }
        | ComponentValueShape::Enum { .. }
        | ComponentValueShape::Set { .. }
        | ComponentValueShape::KeyedList { .. } => false,
    }
}

fn scalar_item(shape: &ComponentValueShape) -> bool {
    match shape {
        ComponentValueShape::Scalar { .. }
        | ComponentValueShape::Bitmask { .. }
        | ComponentValueShape::EntityRef
        | ComponentValueShape::AssetRef { .. }
        | ComponentValueShape::AssetProductRef { .. }
        | ComponentValueShape::StableAssetRef { .. } => supported(shape),
        ComponentValueShape::Optional { value } => scalar_item(value),
        _ => false,
    }
}

fn scalar_text(shape: &ComponentValueShape, value: &ComponentValue) -> String {
    if let ComponentValue::AssetReference(id) = value {
        return id.to_string();
    }
    if matches!(
        shape,
        ComponentValueShape::AssetRef { .. } | ComponentValueShape::AssetProductRef { .. }
    ) {
        return decode_asset_reference_value(value)
            .map(|reference| reference.to_string())
            .unwrap_or_default();
    }
    if matches!(shape, ComponentValueShape::EntityRef) {
        return value
            .as_entity_reference()
            .map(ToString::to_string)
            .unwrap_or_default();
    }
    match value {
        ComponentValue::PackedU32(values) => values
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" "),
        ComponentValue::PackedF32(values) => values
            .iter()
            .map(f32::to_string)
            .collect::<Vec<_>>()
            .join(" "),
        ComponentValue::List(values) if array_text(shape) => values
            .iter()
            .map(|v| {
                ["x", "y", "z"]
                    .map(|axis| {
                        v.get(axis)
                            .and_then(ComponentValue::as_f64)
                            .map_or_else(String::new, |n| (n as f32).to_string())
                    })
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("; "),
        ComponentValue::I64(value) => value.to_string(),
        ComponentValue::U64(value) => value.to_string(),
        ComponentValue::F64(value) => value.get().to_string(),
        ComponentValue::String(value) => value.clone(),
        _ => String::new(),
    }
}

pub fn parse_scalar(shape: &ComponentValueShape, text: &str) -> Result<ComponentValue, String> {
    if matches!(
        shape,
        ComponentValueShape::AssetRef { .. } | ComponentValueShape::AssetProductRef { .. }
    ) && let Some(reference) = text.trim().strip_prefix("product:")
    {
        let invalid = || "Expected product:<source UUID>/<product UUID or primary>".to_owned();
        let (source, product) = reference.split_once('/').ok_or_else(invalid)?;
        let source = source.parse::<AssetId>().map_err(|_| invalid())?;
        let product = if product == "primary" {
            ImportedProductId::PRIMARY
        } else {
            ImportedProductId::parse_subproduct(product).map_err(|_| invalid())?
        };
        return encode_asset_reference_value(&AssetRef::product(AssetProductRef::new(
            source, product,
        )))
        .map_err(|error| error.to_string());
    }
    if matches!(
        shape,
        ComponentValueShape::AssetRef { .. }
            | ComponentValueShape::AssetProductRef { .. }
            | ComponentValueShape::StableAssetRef { .. }
    ) {
        return text
            .trim()
            .parse::<AssetId>()
            .map(ComponentValue::AssetReference)
            .map_err(|_| "Expected a non-nil asset UUID".to_owned());
    }
    if matches!(shape, ComponentValueShape::EntityRef) {
        return text
            .trim()
            .parse::<EntityUuid>()
            .map(ComponentValue::EntityReference)
            .map_err(|_| "Expected a non-nil entity UUID".to_owned());
    }
    fn tokens(text: &str) -> impl Iterator<Item = &str> {
        text.split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
    }
    fn finite(s: &str) -> Result<f32, String> {
        s.parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .ok_or_else(|| format!("Expected a finite f32, found {s}"))
    }
    if matches!(shape, ComponentValueShape::List { .. }) && array_text(shape) {
        let vertices = text
            .split([';', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|row| {
                let mut xyz = tokens(row);
                let (Some(x), Some(y), Some(z), None) =
                    (xyz.next(), xyz.next(), xyz.next(), xyz.next())
                else {
                    return Err("Enter vertices as x y z; x y z".to_owned());
                };
                Vec3::new(finite(x)?, finite(y)?, finite(z)?)
                    .encode()
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
        return Ok(ComponentValue::List(vertices));
    }
    match shape.value_kind() {
        ComponentValueKind::PackedU32 => tokens(text)
            .map(|s| {
                s.parse::<u32>()
                    .map_err(|_| format!("Expected a u32 index, found {s}"))
            })
            .collect::<Result<_, _>>()
            .map(ComponentValue::PackedU32),
        ComponentValueKind::PackedF32 => tokens(text)
            .map(finite)
            .collect::<Result<_, _>>()
            .map(ComponentValue::PackedF32),
        ComponentValueKind::I64 => text
            .parse()
            .map(ComponentValue::I64)
            .map_err(|_| "Expected a signed integer".to_owned()),
        ComponentValueKind::U64 => text
            .parse()
            .map(ComponentValue::U64)
            .map_err(|_| "Expected an unsigned integer".to_owned()),
        ComponentValueKind::F64 => {
            ComponentValue::f64(text.parse().map_err(|_| "Expected a finite number")?)
                .map_err(|error| error.to_string())
        }
        ComponentValueKind::String => Ok(ComponentValue::String(text.to_owned())),
        _ => Err("Unsupported scalar draft".to_owned()),
    }
}
