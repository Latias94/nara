use std::collections::BTreeMap;

use nara_reflect::{
    ComponentFieldPathSegment, ComponentFieldSchema, ComponentNumericDomain, ComponentSchema,
    ComponentShapeMember, ComponentValue, ComponentValueShape,
};

use super::{CompactValueError, explicit_product};

static UNIT: ComponentValueShape =
    ComponentValueShape::scalar(nara_reflect::ComponentValueKind::Null);

pub(super) enum Layout<'a> {
    Leaf(&'a ComponentFieldSchema),
    Fields(Vec<(&'a str, Self)>),
    Indices(BTreeMap<u32, Self>),
}

impl<'a> Layout<'a> {
    pub(super) fn new(schema: &'a ComponentSchema) -> Result<Self, CompactValueError> {
        for field in schema.fields() {
            if let Some(default) = field.default_value() {
                field.shape().validate()?;
                validate_asset_defaults(field.shape(), default)?;
            }
        }
        if let [field] = schema.fields()
            && field.path().is_empty()
        {
            return Ok(Self::Leaf(field));
        }
        let mut root = match schema
            .fields()
            .first()
            .and_then(|field| field.path().segments().first())
        {
            Some(ComponentFieldPathSegment::Index(_)) => Self::Indices(BTreeMap::new()),
            _ => Self::Fields(Vec::new()),
        };
        for field in schema.fields() {
            if !root.insert(field.path().segments(), field) {
                return Err(CompactValueError::Layout(field.path().to_string()));
            }
        }
        Ok(root)
    }

    fn insert(
        &mut self,
        path: &'a [ComponentFieldPathSegment],
        field: &'a ComponentFieldSchema,
    ) -> bool {
        let Some((segment, remaining)) = path.split_first() else {
            return false;
        };
        if matches!(
            remaining.first(),
            Some(ComponentFieldPathSegment::Variant(_))
        ) {
            return false;
        }
        let child = || match remaining.first() {
            Some(ComponentFieldPathSegment::Field(_)) => Self::Fields(Vec::new()),
            Some(ComponentFieldPathSegment::Index(_)) => Self::Indices(BTreeMap::new()),
            _ => Self::Leaf(field),
        };
        let child = match (self, segment) {
            (Self::Fields(fields), ComponentFieldPathSegment::Field(name)) => {
                if let Some(index) = fields.iter().position(|(key, _)| *key == name) {
                    &mut fields[index].1
                } else {
                    fields.push((name, child()));
                    let (_, entry) = fields.last_mut().expect("field was just added");
                    if remaining.is_empty() {
                        return true;
                    }
                    entry
                }
            }
            (Self::Indices(indices), ComponentFieldPathSegment::Index(index)) => {
                use std::collections::btree_map::Entry;
                match indices.entry(*index) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let entry = entry.insert(child());
                        if remaining.is_empty() {
                            return true;
                        }
                        entry
                    }
                }
            }
            _ => return false,
        };
        child.insert(remaining, field)
    }
}

fn validate_asset_defaults(
    shape: &ComponentValueShape,
    default: &ComponentValue,
) -> Result<(), CompactValueError> {
    use ComponentValueShape as Shape;
    match (shape, default) {
        (
            Shape::AssetRef { .. } | Shape::AssetProductRef { .. } | Shape::StableAssetRef { .. },
            ComponentValue::AssetReference(_),
        ) => {}
        (Shape::AssetRef { .. } | Shape::AssetProductRef { .. }, _) => {
            explicit_product(default)?;
        }
        (Shape::StableAssetRef { .. }, _) => {
            return Err(CompactValueError::InvalidValue(default.kind()));
        }
        (Shape::DynamicMap { .. }, _) => shape.validate_value(default)?,
        (Shape::Optional { value }, default) if *default != ComponentValue::Null => {
            validate_asset_defaults(value, default)?;
        }
        (
            Shape::List { item } | Shape::KeyedList { item, .. } | Shape::Set { item },
            ComponentValue::List(defaults),
        ) => {
            for default in defaults {
                validate_asset_defaults(item, default)?;
            }
        }
        (Shape::Map { value }, ComponentValue::Map(defaults)) => {
            for default in defaults.values() {
                validate_asset_defaults(value, default)?;
            }
        }
        (Shape::Record { members }, ComponentValue::Map(defaults)) => {
            for member in members {
                if let Some(default) = defaults.get(&member.name).or(member.default_value.as_ref())
                {
                    validate_asset_defaults(&member.shape, default)?;
                }
            }
        }
        (Shape::Enum { variants }, ComponentValue::Map(defaults)) => {
            if let Some((name, value)) = defaults.first_key_value()
                && let Some(payload) = variants
                    .iter()
                    .find(|variant| variant.name == *name)
                    .and_then(|variant| variant.payload.as_ref())
            {
                validate_asset_defaults(payload, value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Node<'a> {
    Layout(&'a Layout<'a>),
    Shape(&'a ComponentValueShape),
    Dynamic,
}

impl<'a> Node<'a> {
    pub(super) fn named_fields(self) -> bool {
        match self {
            Self::Layout(Layout::Fields(fields)) => {
                fields.iter().all(|(name, _)| plain_identifier(name))
            }
            Self::Shape(ComponentValueShape::Record { members }) => {
                members.iter().all(|member| plain_identifier(&member.name))
            }
            _ => false,
        }
    }

    pub(super) fn field(self, name: &str) -> Option<Self> {
        match self {
            Self::Layout(Layout::Fields(fields)) => fields
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, layout)| Self::Layout(layout)),
            Self::Shape(ComponentValueShape::Record { members }) => members
                .iter()
                .find(|member| member.name == name)
                .map(|member| Self::Shape(&member.shape)),
            Self::Shape(ComponentValueShape::Map { value }) => Some(Self::Shape(value)),
            Self::Shape(ComponentValueShape::Enum { variants }) => variants
                .iter()
                .find(|variant| variant.name == name)
                .map(|variant| Self::Shape(variant.payload.as_ref().unwrap_or(&UNIT))),
            Self::Dynamic | Self::Shape(ComponentValueShape::DynamicMap { .. }) => {
                Some(Self::Dynamic)
            }
            _ => None,
        }
    }

    pub(super) fn item(self, index: usize) -> Option<Self> {
        match self {
            Self::Layout(Layout::Indices(indices)) => {
                indices.get(&u32::try_from(index).ok()?).map(Self::Layout)
            }
            Self::Shape(
                ComponentValueShape::List { item }
                | ComponentValueShape::KeyedList { item, .. }
                | ComponentValueShape::Set { item },
            ) => Some(Self::Shape(item)),
            Self::Dynamic => Some(Self::Dynamic),
            _ => None,
        }
    }

    pub(super) fn is_default(self, value: &ComponentValue) -> bool {
        match self {
            Self::Layout(Layout::Leaf(field)) => field
                .default_value()
                .is_some_and(|default| wire_eq(field.shape(), default, value)),
            _ => false,
        }
    }
}

fn wire_eq(shape: &ComponentValueShape, left: &ComponentValue, right: &ComponentValue) -> bool {
    use ComponentValueShape as Shape;
    if left == right {
        return true;
    }
    match (shape, left, right) {
        (Shape::Optional { value }, _, _) => wire_eq(value, left, right),
        (Shape::Enum { variants }, ComponentValue::Map(left), ComponentValue::Map(right)) => {
            left.first_key_value().is_some_and(|(name, left)| {
                right.get(name).is_some_and(|right| {
                    variants
                        .iter()
                        .find(|variant| variant.name == *name)
                        .and_then(|variant| variant.payload.as_ref())
                        .is_some_and(|shape| wire_eq(shape, left, right))
                })
            })
        }
        (
            Shape::Scalar {
                numeric_domain: Some(ComponentNumericDomain::F32),
                ..
            },
            ComponentValue::F64(left),
            ComponentValue::F64(right),
        ) => left.get() as f32 == right.get() as f32,
        (Shape::Record { members }, ComponentValue::Map(left), ComponentValue::Map(right)) => {
            members.iter().all(
                |member| match (left.get(&member.name), right.get(&member.name)) {
                    (Some(left), Some(right)) => wire_eq(&member.shape, left, right),
                    (None, None) => true,
                    _ => false,
                },
            )
        }
        (Shape::Map { value }, ComponentValue::Map(left), ComponentValue::Map(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, left)| {
                    right
                        .get(key)
                        .is_some_and(|right| wire_eq(value, left, right))
                })
        }
        (
            Shape::List { item } | Shape::KeyedList { item, .. },
            ComponentValue::List(left),
            ComponentValue::List(right),
        ) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| wire_eq(item, left, right))
        }
        _ => false,
    }
}

pub(super) fn math_members(members: &[ComponentShapeMember]) -> Option<&'static [&'static str]> {
    const COORDINATES: &[&str] = &["x", "y", "z", "w"];
    const COLOR: &[&str] = &["r", "g", "b", "a"];
    if !(2..=4).contains(&members.len())
        || members.iter().any(|member| {
            !matches!(
                member.shape,
                ComponentValueShape::Scalar {
                    numeric_domain: Some(ComponentNumericDomain::F32),
                    ..
                }
            )
        })
    {
        return None;
    }
    [&COORDINATES[..members.len()], COLOR]
        .into_iter()
        .find(|names| {
            names.len() == members.len()
                && names
                    .iter()
                    .all(|name| members.iter().any(|member| member.name == *name))
        })
}

fn plain_identifier(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}
