use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentValue,
};

use super::{
    AliasError, ComponentFieldSchema, ComponentMemberPath, ComponentMemberPathError,
    ComponentMemberPathSegment, ComponentSchemaVersion, ComponentValueShape,
    validation::MAX_SHAPE_DEPTH,
};

const MAX_ALIAS_BYTES: usize = 128;

macro_rules! stable_schema_id {
    ($name:ident, $error_name:ident, $label:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub const MAX_BYTES: usize = 128;

            /// Creates a registry candidate ID. Freeze validates the candidate.
            #[must_use]
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            pub fn try_new(id: impl Into<String>) -> Result<Self, $error_name> {
                let id = id.into();
                validate_schema_id(&id, Self::MAX_BYTES).map_err($error_name)?;
                Ok(Self(id))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub(crate) fn validate(&self) -> Result<(), $error_name> {
                validate_schema_id(self.as_str(), Self::MAX_BYTES).map_err($error_name)
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $error_name(SchemaIdErrorKind);

        impl Display for $error_name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!($label, " {}"), self.0)
            }
        }

        impl Error for $error_name {}

        #[cfg(any(feature = "serde", feature = "postcard"))]
        impl serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        #[cfg(any(feature = "serde", feature = "postcard"))]
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let id = <String as serde::Deserialize>::deserialize(deserializer)?;
                Self::try_new(id).map_err(serde::de::Error::custom)
            }
        }
    };
}

pub(super) use stable_schema_id;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SchemaIdErrorKind {
    Empty,
    TooLong { length: usize, maximum: usize },
    InvalidStart(char),
    InvalidCharacter { index: usize, character: char },
}

impl Display for SchemaIdErrorKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("is empty"),
            Self::TooLong { length, maximum } => {
                write!(formatter, "has {length} bytes, maximum is {maximum}")
            }
            Self::InvalidStart(character) => write!(
                formatter,
                "must start with an ASCII letter or digit, found '{character}'"
            ),
            Self::InvalidCharacter { index, character } => write!(
                formatter,
                "contains invalid character '{character}' at byte {index}"
            ),
        }
    }
}

pub(super) fn validate_schema_id(value: &str, maximum: usize) -> Result<(), SchemaIdErrorKind> {
    let Some(first) = value.chars().next() else {
        return Err(SchemaIdErrorKind::Empty);
    };
    if value.len() > maximum {
        return Err(SchemaIdErrorKind::TooLong {
            length: value.len(),
            maximum,
        });
    }
    if !first.is_ascii_alphanumeric() {
        return Err(SchemaIdErrorKind::InvalidStart(first));
    }
    if let Some((index, character)) = value.char_indices().find(|(_, character)| {
        !character.is_ascii_alphanumeric() && !matches!(character, '_' | '-' | '.')
    }) {
        return Err(SchemaIdErrorKind::InvalidCharacter { index, character });
    }
    Ok(())
}

/// Validates the shared name of a project bitmask registry.
pub fn validate_bitmask_registry_name(name: &str) -> Result<(), AliasError> {
    validate_alias(name)
}

pub(crate) fn validate_alias(alias: &str) -> Result<(), AliasError> {
    if alias.is_empty() {
        return Err(AliasError::Empty);
    }
    if alias.len() > MAX_ALIAS_BYTES {
        return Err(AliasError::TooLong {
            length: alias.len(),
            maximum: MAX_ALIAS_BYTES,
        });
    }
    if let Some((index, character)) = alias
        .char_indices()
        .find(|(_, character)| character.is_control())
    {
        return Err(AliasError::ControlCharacter { index, character });
    }
    Ok(())
}

impl Display for AliasError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("alias is empty"),
            Self::TooLong { length, maximum } => {
                write!(formatter, "alias has {length} bytes, maximum is {maximum}")
            }
            Self::ControlCharacter { index, character } => write!(
                formatter,
                "alias contains control character '{character}' at byte {index}"
            ),
        }
    }
}

impl Error for AliasError {}

impl ComponentSchemaVersion {
    pub const ONE: Self = Self(1);

    #[must_use]
    pub const fn new(value: u32) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl Default for ComponentSchemaVersion {
    fn default() -> Self {
        Self::ONE
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentSchemaVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u32(self.get())
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentSchemaVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <u32 as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(value)
            .ok_or_else(|| serde::de::Error::custom("component schema version must be non-zero"))
    }
}

pub(super) fn insert_field_default(
    value: &mut ComponentValue,
    path: &ComponentFieldPath,
    default: &ComponentValue,
) -> Result<(), ComponentCodecError> {
    for (index, segment) in path.segments().iter().enumerate() {
        let prefix = ComponentFieldPath::new(path.segments()[..=index].iter().cloned());
        if matches!(
            value.get_path(&prefix),
            Err(ComponentFieldPathError::MissingField { .. })
        ) && matches!(segment, ComponentFieldPathSegment::Field(_))
        {
            let inserted = if index + 1 == path.segments().len() {
                default.clone()
            } else {
                ComponentValue::Map(Default::default())
            };
            value.set_path(&prefix, inserted)?;
        }
    }
    Ok(())
}

impl ComponentMemberPath {
    #[must_use]
    pub fn new(segments: impl IntoIterator<Item = ComponentMemberPathSegment>) -> Self {
        Self {
            segments: segments.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn segments(&self) -> &[ComponentMemberPathSegment] {
        &self.segments
    }

    pub fn validate(&self) -> Result<(), ComponentMemberPathError> {
        if self.segments.len() > MAX_SHAPE_DEPTH {
            return Err(ComponentMemberPathError::DepthLimit);
        }
        if !matches!(
            self.segments.last(),
            Some(ComponentMemberPathSegment::Member(_))
        ) {
            return Err(ComponentMemberPathError::MustEndWithMember);
        }
        for segment in &self.segments {
            match segment {
                ComponentMemberPathSegment::Member(id) => id
                    .validate()
                    .map_err(|_| ComponentMemberPathError::InvalidMemberId(id.clone()))?,
                ComponentMemberPathSegment::Variant(id)
                    if !crate::path::valid_variant_name(id.as_str()) =>
                {
                    return Err(ComponentMemberPathError::InvalidMemberId(id.clone()));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Display for ComponentMemberPathError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid component member declaration path: {self:?}"
        )
    }
}

impl Error for ComponentMemberPathError {}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ComponentMemberPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RejectExtra;
        impl<'de> serde::de::DeserializeSeed<'de> for RejectExtra {
            type Value = ();
            fn deserialize<D: serde::Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
                Err(serde::de::Error::custom(
                    ComponentMemberPathError::DepthLimit,
                ))
            }
        }

        struct Members;
        impl<'de> serde::de::Visitor<'de> for Members {
            type Value = ComponentMemberPath;
            fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded component member path")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                let too_deep = || A::Error::custom(ComponentMemberPathError::DepthLimit);
                if seq.size_hint().is_some_and(|n| n > MAX_SHAPE_DEPTH) {
                    return Err(too_deep());
                }
                let mut segments =
                    Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_SHAPE_DEPTH));
                while segments.len() < MAX_SHAPE_DEPTH {
                    let Some(segment) = seq.next_element::<ComponentMemberPathSegment>()? else {
                        break;
                    };
                    segments.push(segment);
                }
                if segments.len() == MAX_SHAPE_DEPTH {
                    seq.next_element_seed(RejectExtra)?;
                }
                let path = ComponentMemberPath::new(segments);
                path.validate().map_err(A::Error::custom)?;
                Ok(path)
            }
        }
        deserializer.deserialize_seq(Members)
    }
}

impl ComponentFieldSchema {
    pub(crate) fn active_member_paths(&self) -> Vec<ComponentMemberPath> {
        let mut paths = Vec::new();
        collect_member_paths(&self.shape, &mut Vec::new(), &mut paths);
        paths
    }
}

fn collect_member_paths(
    shape: &ComponentValueShape,
    declaration: &mut Vec<ComponentMemberPathSegment>,
    paths: &mut Vec<ComponentMemberPath>,
) {
    match shape {
        ComponentValueShape::Record { members } => {
            for member in members {
                let Some(id) = &member.id else { continue };
                declaration.push(ComponentMemberPathSegment::Member(id.clone()));
                paths.push(ComponentMemberPath::new(declaration.iter().cloned()));
                collect_member_paths(&member.shape, declaration, paths);
                declaration.pop();
            }
        }
        ComponentValueShape::Enum { variants } => {
            for variant in variants {
                if let Some(payload) = &variant.payload {
                    declaration.push(ComponentMemberPathSegment::Variant(
                        super::ComponentFieldId::new(&variant.name),
                    ));
                    collect_member_paths(payload, declaration, paths);
                    declaration.pop();
                }
            }
        }
        ComponentValueShape::List { item } | ComponentValueShape::KeyedList { item, .. } => {
            declaration.push(ComponentMemberPathSegment::ListItem);
            collect_member_paths(item, declaration, paths);
            declaration.pop();
        }
        ComponentValueShape::Map { value } => {
            declaration.push(ComponentMemberPathSegment::MapEntry);
            collect_member_paths(value, declaration, paths);
            declaration.pop();
        }
        ComponentValueShape::Optional { value } => collect_member_paths(value, declaration, paths),
        _ => {}
    }
}
