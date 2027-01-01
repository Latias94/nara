//! Schema-aware component field paths and path mutation errors.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::{Chars, FromStr},
};

use crate::{ComponentPropertyKey, ComponentTypeId};

/// Maximum number of path segments accepted when decoding a serialized [`ComponentFieldPath`].
pub const MAX_COMPONENT_FIELD_PATH_SEGMENTS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(any(feature = "serde", feature = "postcard"), derive(serde::Serialize))]
#[cfg_attr(any(feature = "serde", feature = "postcard"), serde(transparent))]
pub struct ComponentFieldPath {
    segments: Vec<ComponentFieldPathSegment>,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentFieldPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{self, DeserializeSeed, SeqAccess, Visitor};

        struct RejectExtraSegment;

        impl<'de> DeserializeSeed<'de> for RejectExtraSegment {
            type Value = ();

            fn deserialize<D: serde::Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
                Err(de::Error::custom(format_args!(
                    "component field path exceeds maximum of {MAX_COMPONENT_FIELD_PATH_SEGMENTS} segments"
                )))
            }
        }

        struct FieldPathVisitor;

        impl<'de> Visitor<'de> for FieldPathVisitor {
            type Value = ComponentFieldPath;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                write!(
                    formatter,
                    "a component field path with at most {MAX_COMPONENT_FIELD_PATH_SEGMENTS} segments"
                )
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                if let Some(hint) = seq.size_hint()
                    && hint > MAX_COMPONENT_FIELD_PATH_SEGMENTS
                {
                    return Err(de::Error::invalid_length(hint, &self));
                }
                let mut segments = Vec::with_capacity(
                    seq.size_hint()
                        .unwrap_or(0)
                        .min(MAX_COMPONENT_FIELD_PATH_SEGMENTS),
                );
                while segments.len() < MAX_COMPONENT_FIELD_PATH_SEGMENTS {
                    let Some(segment) = seq.next_element::<ComponentFieldPathSegment>()? else {
                        return Ok(ComponentFieldPath { segments });
                    };
                    segments.push(segment);
                }
                seq.next_element_seed(RejectExtraSegment)?;
                Ok(ComponentFieldPath { segments })
            }
        }

        deserializer.deserialize_seq(FieldPathVisitor)
    }
}

impl ComponentFieldPath {
    #[must_use]
    pub fn new(segments: impl IntoIterator<Item = ComponentFieldPathSegment>) -> Self {
        Self {
            segments: segments.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn from_fields(fields: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::new(fields.into_iter().map(ComponentFieldPathSegment::field))
    }

    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    #[must_use]
    pub fn segments(&self) -> &[ComponentFieldPathSegment] {
        &self.segments
    }

    /// Returns the field name when this path selects exactly one top-level field.
    #[must_use]
    pub fn top_level_field(&self) -> Option<&str> {
        match self.segments.as_slice() {
            [ComponentFieldPathSegment::Field(field)] => Some(field),
            _ => None,
        }
    }

    #[must_use]
    pub fn into_segments(self) -> Vec<ComponentFieldPathSegment> {
        self.segments
    }

    /// Parses a qualified path after matching the already known component ID.
    pub fn parse_for(
        component: &ComponentTypeId,
        qualified: &str,
    ) -> Result<Self, ComponentFieldPathParseError> {
        let relative = qualified
            .strip_prefix(component.as_str())
            .and_then(|suffix| {
                suffix
                    .strip_prefix('.')
                    .or_else(|| suffix.starts_with(['#', '[']).then_some(suffix))
            })
            .ok_or_else(|| ComponentFieldPathParseError::ComponentPrefix(component.clone()))?;
        relative.parse().map_err(|error| match error {
            ComponentFieldPathParseError::Syntax { offset } => {
                ComponentFieldPathParseError::Syntax {
                    offset: qualified.len() - relative.len() + offset,
                }
            }
            error => error,
        })
    }
}

impl FromIterator<ComponentFieldPathSegment> for ComponentFieldPath {
    fn from_iter<T: IntoIterator<Item = ComponentFieldPathSegment>>(iter: T) -> Self {
        Self::new(iter)
    }
}

impl Display for ComponentFieldPath {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        if self.segments.is_empty() {
            return formatter.write_str("<root>");
        }

        for (index, segment) in self.segments.iter().enumerate() {
            match segment {
                ComponentFieldPathSegment::Field(field) if bare_field(field) => {
                    if index > 0 {
                        formatter.write_str(".")?;
                    }
                    formatter.write_str(field)?;
                }
                ComponentFieldPathSegment::Field(field) => write!(formatter, "[{field:?}]")?,
                ComponentFieldPathSegment::Variant(name) => write!(formatter, "#{name}")?,
                ComponentFieldPathSegment::Index(list_index) => {
                    write!(formatter, "[{list_index}]")?;
                }
                ComponentFieldPathSegment::Key(key) => {
                    write!(formatter, "[key={key}]")?;
                }
            }
        }

        Ok(())
    }
}

impl FromStr for ComponentFieldPath {
    type Err = ComponentFieldPathParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parser = FieldPathParser {
            text,
            chars: text.chars(),
        };
        if text == "<root>" {
            return Ok(Self::empty());
        }
        let first = match parser.peek() {
            Some('[') => parser.bracket()?,
            Some('#') => parser.variant()?,
            _ => ComponentFieldPathSegment::Field(parser.field()?),
        };
        let mut path = Self {
            segments: vec![first],
        };
        while let Some(next) = parser.peek() {
            if path.segments.len() == MAX_COMPONENT_FIELD_PATH_SEGMENTS {
                return Err(parser.error());
            }
            let segment = match next {
                '.' => {
                    parser.chars.next();
                    ComponentFieldPathSegment::Field(parser.field()?)
                }
                '[' => parser.bracket()?,
                '#' => parser.variant()?,
                _ => return Err(parser.error()),
            };
            path.segments.push(segment);
        }
        Ok(path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ComponentFieldPathParseError {
    #[error("invalid component field path syntax at byte {offset}")]
    Syntax { offset: usize },
    #[error("expected component field path prefixed by '{0}.'")]
    ComponentPrefix(ComponentTypeId),
}

struct FieldPathParser<'a> {
    text: &'a str,
    chars: Chars<'a>,
}

impl FieldPathParser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.clone().next()
    }

    fn offset(&self) -> usize {
        self.text.len() - self.chars.as_str().len()
    }

    fn error(&self) -> ComponentFieldPathParseError {
        ComponentFieldPathParseError::Syntax {
            offset: self.offset(),
        }
    }

    fn consume(&mut self, expected: char) -> Result<(), ComponentFieldPathParseError> {
        if self.peek() == Some(expected) {
            self.chars.next();
            Ok(())
        } else {
            Err(self.error())
        }
    }

    fn token(
        &mut self,
        accepts: impl Fn(char) -> bool,
    ) -> Result<&str, ComponentFieldPathParseError> {
        let start = self.offset();
        while self.peek().is_some_and(&accepts) {
            self.chars.next();
        }
        let end = self.offset();
        if start == end {
            return Err(self.error());
        }
        Ok(&self.text[start..end])
    }

    fn field(&mut self) -> Result<String, ComponentFieldPathParseError> {
        self.token(bare_field_char).map(str::to_owned)
    }

    fn variant(&mut self) -> Result<ComponentFieldPathSegment, ComponentFieldPathParseError> {
        self.consume('#')?;
        let offset = self.offset();
        let name = self.token(variant_char)?;
        if !valid_variant_name(name) {
            return Err(ComponentFieldPathParseError::Syntax { offset });
        }
        Ok(ComponentFieldPathSegment::variant(name))
    }

    fn bracket(&mut self) -> Result<ComponentFieldPathSegment, ComponentFieldPathParseError> {
        self.consume('[')?;
        let segment = if self.peek() == Some('"') {
            self.chars.next();
            ComponentFieldPathSegment::Field(self.quoted_field()?)
        } else if self.chars.as_str().starts_with("key=") {
            for _ in 0..4 {
                self.chars.next();
            }
            ComponentFieldPathSegment::Key(self.property_key()?)
        } else {
            let start = self.offset();
            let index = self
                .token(|character| character.is_ascii_digit())?
                .parse::<u32>()
                .map_err(|_| ComponentFieldPathParseError::Syntax { offset: start })?;
            ComponentFieldPathSegment::Index(index)
        };
        self.consume(']')?;
        Ok(segment)
    }

    fn property_key(&mut self) -> Result<ComponentPropertyKey, ComponentFieldPathParseError> {
        if self.peek() == Some('"') {
            self.chars.next();
            return Ok(ComponentPropertyKey::String(self.quoted_field()?));
        }
        let start = self.offset();
        let negative = if self.peek() == Some('-') {
            self.chars.next();
            true
        } else {
            false
        };
        let _ = self.token(|character| character.is_ascii_digit())?;
        let end = self.offset();
        let raw_num = &self.text[start..end];
        match self.peek() {
            Some('i') => {
                self.chars.next();
                let value = raw_num
                    .parse::<i64>()
                    .map_err(|_| ComponentFieldPathParseError::Syntax { offset: start })?;
                Ok(ComponentPropertyKey::I64(value))
            }
            Some('u') if !negative => {
                self.chars.next();
                let value = raw_num
                    .parse::<u64>()
                    .map_err(|_| ComponentFieldPathParseError::Syntax { offset: start })?;
                Ok(ComponentPropertyKey::U64(value))
            }
            _ => Err(ComponentFieldPathParseError::Syntax { offset: start }),
        }
    }

    fn quoted_field(&mut self) -> Result<String, ComponentFieldPathParseError> {
        let mut name = String::new();
        while let Some(character) = self.chars.next() {
            match character {
                '"' => return Ok(name),
                '\\' => {
                    let escaped = match self.chars.next() {
                        Some('\\') => '\\',
                        Some('"') => '"',
                        Some('\'') => '\'',
                        Some('n') => '\n',
                        Some('r') => '\r',
                        Some('t') => '\t',
                        Some('0') => '\0',
                        Some('u') => self.unicode_escape()?,
                        _ => return Err(self.error()),
                    };
                    name.push(escaped);
                }
                character if !character.is_control() => name.push(character),
                _ => return Err(self.error()),
            }
        }
        Err(self.error())
    }

    fn unicode_escape(&mut self) -> Result<char, ComponentFieldPathParseError> {
        self.consume('{')?;
        let start = self.offset();
        let digits = self.token(|character| character.is_ascii_hexdigit())?;
        let character = (digits.len() <= 6)
            .then(|| u32::from_str_radix(digits, 16).ok())
            .flatten()
            .and_then(char::from_u32)
            .ok_or(ComponentFieldPathParseError::Syntax { offset: start })?;
        self.consume('}')?;
        Ok(character)
    }
}

fn bare_field(field: &str) -> bool {
    !field.is_empty() && field.chars().all(bare_field_char)
}

fn bare_field_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
}

fn variant_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

pub(crate) fn valid_variant_name(name: &str) -> bool {
    name.len() <= crate::ComponentFieldId::MAX_BYTES
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        && name.chars().all(variant_char)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComponentFieldPathSegment {
    Field(String),
    Index(u32),
    Variant(String),
    Key(ComponentPropertyKey),
}

impl ComponentFieldPathSegment {
    #[must_use]
    pub fn field(field: impl Into<String>) -> Self {
        Self::Field(field.into())
    }

    #[must_use]
    pub const fn index(index: u32) -> Self {
        Self::Index(index)
    }

    #[must_use]
    pub fn variant(name: impl Into<String>) -> Self {
        Self::Variant(name.into())
    }

    #[must_use]
    pub fn key(key: ComponentPropertyKey) -> Self {
        Self::Key(key)
    }

    /// Checks whether this segment uses a valid enum variant name.
    #[must_use]
    pub fn has_valid_variant_name(&self) -> bool {
        match self {
            Self::Variant(name) => valid_variant_name(name),
            _ => true,
        }
    }
}

#[cfg(feature = "postcard")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "ComponentFieldPathSegment")]
enum BinaryFieldPathSegment {
    Field(String),
    Index(u32),
    Variant(String),
    Key(ComponentPropertyKey),
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentFieldPathSegment {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if serializer.is_human_readable() {
            #[cfg(feature = "serde")]
            return serialize_text_segment(self, serializer);
            #[cfg(not(feature = "serde"))]
            return Err(serde::ser::Error::custom(
                "enable the serde feature for human-readable field paths",
            ));
        }
        #[cfg(feature = "postcard")]
        return BinaryFieldPathSegment::serialize(self, serializer);
        #[cfg(not(feature = "postcard"))]
        Err(serde::ser::Error::custom(
            "enable the postcard feature for binary field paths",
        ))
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentFieldPathSegment {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            #[cfg(feature = "serde")]
            return deserialize_text_segment(deserializer);
            #[cfg(not(feature = "serde"))]
            return Err(serde::de::Error::custom(
                "enable the serde feature for human-readable field paths",
            ));
        }
        #[cfg(feature = "postcard")]
        {
            let segment = BinaryFieldPathSegment::deserialize(deserializer)?;
            if !segment.has_valid_variant_name() {
                return Err(serde::de::Error::custom("invalid enum variant name"));
            }
            Ok(segment)
        }
        #[cfg(not(feature = "postcard"))]
        Err(serde::de::Error::custom(
            "enable the postcard feature for binary field paths",
        ))
    }
}

#[cfg(feature = "serde")]
fn serialize_text_segment<S: serde::Serializer>(
    segment: &ComponentFieldPathSegment,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeStruct;

    let mut state = serializer.serialize_struct("ComponentFieldPathSegment", 2)?;
    match segment {
        ComponentFieldPathSegment::Field(field) => {
            state.serialize_field("kind", "field")?;
            state.serialize_field("value", field)?;
        }
        ComponentFieldPathSegment::Variant(name) => {
            state.serialize_field("kind", "variant")?;
            state.serialize_field("value", name)?;
        }
        ComponentFieldPathSegment::Index(index) => {
            state.serialize_field("kind", "index")?;
            state.serialize_field("value", index)?;
        }
        ComponentFieldPathSegment::Key(key) => {
            state.serialize_field("kind", "key")?;
            state.serialize_field("value", key)?;
        }
    }
    state.end()
}

#[cfg(feature = "serde")]
fn deserialize_text_segment<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ComponentFieldPathSegment, D::Error> {
    use ComponentFieldPathSegment::{Field, Index, Key, Variant};

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        kind: String,
        value: SegmentValue,
    }

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum SegmentValue {
        Field(String),
        Index(u32),
        Key(ComponentPropertyKey),
    }

    let wire = <Wire as serde::Deserialize>::deserialize(deserializer)?;
    match (wire.kind.as_str(), wire.value) {
        ("field", SegmentValue::Field(field)) => Ok(Field(field)),
        ("index", SegmentValue::Index(index)) => Ok(Index(index)),
        ("key", SegmentValue::Key(key)) => Ok(Key(key)),
        ("variant", SegmentValue::Field(name)) if valid_variant_name(&name) => Ok(Variant(name)),
        ("variant", _) => Err(serde::de::Error::custom(
            "invalid component enum variant name",
        )),
        ("field", _) => Err(serde::de::Error::custom(
            "component field path segment 'field' value must be a string",
        )),
        ("index", _) => Err(serde::de::Error::custom(
            "component field path segment 'index' value must be an integer",
        )),
        ("key", _) => Err(serde::de::Error::custom(
            "component field path segment 'key' value must be a typed ComponentPropertyKey",
        )),
        (kind, _) => Err(serde::de::Error::custom(format!(
            "unknown component field path segment kind '{kind}'"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentVariantMismatch {
    pub path: ComponentFieldPath,
    pub expected: String,
    pub actual: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentFieldPathError {
    EmptyPath,
    ExpectedMap {
        path: ComponentFieldPath,
    },
    ExpectedList {
        path: ComponentFieldPath,
    },
    MissingField {
        path: ComponentFieldPath,
        field: String,
    },
    IndexOutOfBounds {
        path: ComponentFieldPath,
        index: u32,
        len: usize,
    },
    VariantMismatch(Box<ComponentVariantMismatch>),
    CannotRemoveVariant {
        path: ComponentFieldPath,
    },
    InvalidPackedElement {
        path: ComponentFieldPath,
    },
    KeyRequiresSchema {
        path: ComponentFieldPath,
    },
    KeyNotFound {
        path: ComponentFieldPath,
        key: ComponentPropertyKey,
    },
    CannotMutateKeyMember {
        path: ComponentFieldPath,
        member: String,
    },
}

impl Display for ComponentFieldPathError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => formatter.write_str("component field path is empty"),
            Self::ExpectedMap { path } => {
                write!(formatter, "expected map at component field path '{path}'")
            }
            Self::ExpectedList { path } => {
                write!(formatter, "expected list at component field path '{path}'")
            }
            Self::MissingField { path, field } => {
                write!(
                    formatter,
                    "missing component field '{field}' at path '{path}'"
                )
            }
            Self::IndexOutOfBounds { path, index, len } => {
                write!(
                    formatter,
                    "component field path '{path}' index {index} is out of bounds for list length {len}"
                )
            }
            Self::VariantMismatch(mismatch) => match &mismatch.actual {
                Some(actual) => write!(
                    formatter,
                    "expected variant '{}' at '{}', found '{actual}'",
                    mismatch.expected, mismatch.path
                ),
                None => write!(
                    formatter,
                    "expected a single active variant '{}' at '{}'",
                    mismatch.expected, mismatch.path
                ),
            },
            Self::CannotRemoveVariant { path } => write!(
                formatter,
                "cannot remove the active enum variant at '{path}'"
            ),
            Self::InvalidPackedElement { path } => {
                write!(
                    formatter,
                    "invalid packed element at component field path '{path}'"
                )
            }
            Self::KeyRequiresSchema { path } => {
                write!(
                    formatter,
                    "keyed list segment at '{path}' requires a matching KeyedList schema"
                )
            }
            Self::KeyNotFound { path, key } => {
                write!(
                    formatter,
                    "keyed list entry {key} was not found at component field path '{path}'"
                )
            }
            Self::CannotMutateKeyMember { path, member } => {
                write!(
                    formatter,
                    "cannot mutate or remove declared KeyedList key member '{member}' at path '{path}'"
                )
            }
        }
    }
}

impl Error for ComponentFieldPathError {}

impl ComponentFieldPath {
    /// Storage retained by the path and its owned segment names and string keys.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        use ComponentFieldPathSegment::*;
        let slots = self
            .segments
            .capacity()
            .saturating_mul(size_of::<ComponentFieldPathSegment>());
        self.segments
            .iter()
            .fold(
                size_of::<Self>().saturating_add(slots),
                |n, segment| match segment {
                    Field(s) | Variant(s) | Key(ComponentPropertyKey::String(s)) => {
                        n.saturating_add(s.capacity())
                    }
                    _ => n,
                },
            )
    }
}
