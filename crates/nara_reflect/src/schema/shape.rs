use crate::{
    AssetReferenceDemand, ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment,
    ComponentNumericInterval, ComponentValue, ComponentValueRef,
};

use super::{
    ComponentEnumVariant, ComponentFieldId, ComponentNumericDomain, ComponentShapeError,
    ComponentShapeErrorKind, ComponentShapeMember, ComponentValueKind, ComponentValueShape,
    validation::{MAX_SHAPE_DEPTH, shape_error},
};

#[cfg(feature = "serde")]
pub(super) const fn default_immediate_demand() -> AssetReferenceDemand {
    AssetReferenceDemand::Immediate
}

// A string preserves the demand name when Serde buffers an internally tagged shape.
#[cfg(feature = "serde")]
pub(super) fn serialize_asset_reference_demand<S: serde::Serializer>(
    demand: &AssetReferenceDemand,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match demand {
        AssetReferenceDemand::Immediate => "immediate",
        AssetReferenceDemand::Deferred => "deferred",
    })
}

impl ComponentShapeMember {
    #[must_use]
    pub fn new(name: impl Into<String>, shape: impl Into<ComponentValueShape>) -> Self {
        Self {
            name: name.into(),
            id: None,
            shape: shape.into(),
            record_geometry: None,
            default_value: None,
            choices: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_id(mut self, id: ComponentFieldId) -> Self {
        self.id = Some(id);
        self
    }
}

impl From<ComponentValueKind> for ComponentValueShape {
    fn from(kind: ComponentValueKind) -> Self {
        match kind {
            ComponentValueKind::AssetRef => Self::asset_ref(AssetReferenceDemand::Immediate),
            ComponentValueKind::EntityRef => Self::EntityRef,
            ComponentValueKind::List | ComponentValueKind::Map => Self::Opaque { kind },
            _ => Self::scalar(kind),
        }
    }
}

impl ComponentValueShape {
    /// Fills omitted record members in this validated value, including inside containers.
    pub fn materialize_defaults(&self, value: &mut ComponentValue) {
        match (self, value) {
            (Self::Optional { value: shape }, value) if !matches!(value, ComponentValue::Null) => {
                shape.materialize_defaults(value);
            }
            (Self::Record { members }, ComponentValue::Map(values)) => {
                for member in members {
                    let value = match values.get_mut(&member.name) {
                        Some(value) => value,
                        None => {
                            let Some(default) = &member.default_value else {
                                continue;
                            };
                            values
                                .entry(member.name.clone())
                                .or_insert_with(|| default.clone())
                        }
                    };
                    member.shape.materialize_defaults(value);
                }
            }
            (Self::Enum { variants }, ComponentValue::Map(values)) => {
                if let Some((name, value)) = values.iter_mut().next()
                    && let Some(shape) = variants
                        .iter()
                        .find(|variant| variant.name == *name)
                        .and_then(|variant| variant.payload.as_ref())
                {
                    shape.materialize_defaults(value);
                }
            }
            (Self::List { item } | Self::KeyedList { item, .. }, ComponentValue::List(values)) => {
                for value in values {
                    item.materialize_defaults(value);
                }
            }
            (Self::Map { value: shape }, ComponentValue::Map(values)) => {
                for value in values.values_mut() {
                    shape.materialize_defaults(value);
                }
            }
            _ => {}
        }
    }

    /// Resolves the declared kind of a path. A dynamic entry has no declared kind.
    pub fn path_kind(
        &self,
        path: &[ComponentFieldPathSegment],
    ) -> Result<Option<ComponentValueKind>, ComponentCodecError> {
        self.find_path_kind(path).ok_or_else(|| {
            ComponentCodecError::missing_field(
                ComponentFieldPath::new(path.iter().cloned()).to_string(),
            )
        })
    }

    fn find_path_kind(
        &self,
        path: &[ComponentFieldPathSegment],
    ) -> Option<Option<ComponentValueKind>> {
        use ComponentFieldPathSegment::{Field, Index, Key, Variant};
        use ComponentValueKind as Kind;
        match (self, path) {
            (_, []) => Some(Some(self.value_kind())),
            (Self::Optional { value }, _) => value.find_path_kind(path),
            (Self::Record { members }, [Field(name), rest @ ..]) => members
                .iter()
                .find(|member| member.name == *name)?
                .shape
                .find_path_kind(rest),
            (Self::List { item }, [Index(_), rest @ ..]) => item.find_path_kind(rest),
            (Self::KeyedList { item, .. }, [Index(_), rest @ ..]) => item.find_path_kind(rest),
            (Self::KeyedList { item, key }, [Key(prop_key), rest @ ..]) => {
                let member = super::keyed_list_member(item, key).ok()?;
                if member.shape.value_kind() != prop_key.value_kind() {
                    return None;
                }
                item.find_path_kind(rest)
            }
            (Self::Map { value }, [Field(_), rest @ ..]) => value.find_path_kind(rest),
            (Self::Enum { variants }, [Variant(name), rest @ ..]) => {
                match &variants
                    .iter()
                    .find(|variant| variant.name == *name)?
                    .payload
                {
                    Some(payload) => payload.find_path_kind(rest),
                    None if rest.is_empty() => Some(Some(Kind::Null)),
                    None => None,
                }
            }
            (Self::DynamicMap { .. }, [Field(_), rest @ ..])
                if rest
                    .iter()
                    .all(|segment| !matches!(segment, Variant(_) | Key(_))) =>
            {
                Some(None)
            }
            (shape, [Index(_)]) => match shape.value_kind() {
                Kind::PackedU16 | Kind::PackedU32 | Kind::Bytes => Some(Some(Kind::U64)),
                Kind::PackedI32 => Some(Some(Kind::I64)),
                Kind::PackedF32 => Some(Some(Kind::F64)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Declares a logical asset reference and its current preparation demand.
    #[must_use]
    pub const fn asset_ref(demand: AssetReferenceDemand) -> Self {
        Self::AssetRef { demand }
    }

    #[must_use]
    pub const fn stable_asset_ref(demand: AssetReferenceDemand) -> Self {
        Self::StableAssetRef { demand }
    }

    #[must_use]
    pub const fn scalar(kind: ComponentValueKind) -> Self {
        Self::Scalar {
            kind,
            numeric_domain: None,
            numeric_interval: None,
        }
    }

    #[must_use]
    pub fn list(item: Self) -> Self {
        Self::List {
            item: Box::new(item),
        }
    }

    #[must_use]
    pub fn set(item: Self) -> Self {
        Self::Set {
            item: Box::new(item),
        }
    }

    #[must_use]
    pub fn enum_variants(variants: impl IntoIterator<Item = ComponentEnumVariant>) -> Self {
        Self::Enum {
            variants: variants.into_iter().collect(),
        }
    }

    #[must_use]
    pub const fn bitmask(bits: u8) -> Self {
        Self::Bitmask {
            bits,
            registry: None,
        }
    }

    #[must_use]
    pub fn bitmask_with_registry(bits: u8, registry: impl Into<String>) -> Self {
        Self::Bitmask {
            bits,
            registry: Some(registry.into()),
        }
    }

    #[must_use]
    pub fn keyed_list(item: Self, key: ComponentFieldId) -> Self {
        Self::KeyedList {
            item: Box::new(item),
            key,
        }
    }

    #[must_use]
    pub fn map(value: Self) -> Self {
        Self::Map {
            value: Box::new(value),
        }
    }

    /// Declares a heterogeneous parameter map with immediate asset demand.
    #[must_use]
    pub const fn dynamic_map() -> Self {
        Self::DynamicMap {
            demand: AssetReferenceDemand::Immediate,
        }
    }

    #[must_use]
    pub fn optional(value: Self) -> Self {
        match value {
            Self::Optional { .. }
            | Self::Scalar {
                kind: ComponentValueKind::Null,
                ..
            } => value,
            value => Self::Optional {
                value: Box::new(value),
            },
        }
    }

    #[must_use]
    pub fn record(members: impl IntoIterator<Item = (String, Self)>) -> Self {
        Self::record_members(
            members
                .into_iter()
                .map(|(name, shape)| ComponentShapeMember::new(name, shape)),
        )
    }

    #[must_use]
    pub fn record_members(members: impl IntoIterator<Item = ComponentShapeMember>) -> Self {
        Self::Record {
            members: members.into_iter().collect(),
        }
    }

    #[must_use]
    pub const fn opaque(kind: ComponentValueKind) -> Self {
        Self::Opaque { kind }
    }

    /// Overrides every declared asset leaf, preserving containers and opaque data.
    ///
    /// Validates the complete shape with the ordinary shape limits before recursion. A shape
    /// without an actual AssetRef leaf returns MissingAssetReferenceLeaf; opaque containers do
    /// not declare reference leaves.
    pub fn with_asset_reference_demand(
        mut self,
        demand: AssetReferenceDemand,
    ) -> Result<Self, ComponentShapeError> {
        self.validate()?;
        if !self.replace_asset_reference_demand(demand) {
            return Err(shape_error(
                &[],
                ComponentShapeErrorKind::MissingAssetReferenceLeaf,
            ));
        }
        Ok(self)
    }

    fn replace_asset_reference_demand(&mut self, replacement: AssetReferenceDemand) -> bool {
        match self {
            Self::AssetRef { demand }
            | Self::AssetProductRef { demand }
            | Self::StableAssetRef { demand }
            | Self::DynamicMap { demand } => {
                *demand = replacement;
                true
            }
            Self::Record { members } => {
                let mut replaced = false;
                for member in members {
                    replaced |= member.shape.replace_asset_reference_demand(replacement);
                }
                replaced
            }
            Self::Enum { variants } => {
                let mut replaced = false;
                for payload in variants
                    .iter_mut()
                    .filter_map(|variant| variant.payload.as_mut())
                {
                    replaced |= payload.replace_asset_reference_demand(replacement);
                }
                replaced
            }
            Self::List { item } | Self::KeyedList { item, .. } | Self::Set { item } => {
                item.replace_asset_reference_demand(replacement)
            }
            Self::Map { value } | Self::Optional { value } => {
                value.replace_asset_reference_demand(replacement)
            }
            Self::Scalar { .. } | Self::EntityRef | Self::Opaque { .. } | Self::Bitmask { .. } => {
                false
            }
        }
    }

    // A bitmask's wire kind (U64) would admit numeric constraints and lose the registry.
    // Use a kind that is always invalid for a scalar when rejecting such a constraint.
    fn invalid_scalar_kind(&self) -> ComponentValueKind {
        match self {
            Self::Bitmask { .. } => ComponentValueKind::Map,
            _ => self.value_kind(),
        }
    }

    /// Sets or clears the domain of a scalar, optionally wrapped in Optional.
    /// For non-scalars, including bitmasks, Some produces an invalid schema and None preserves the shape.
    #[must_use]
    pub fn with_numeric_domain(
        mut self,
        domain: impl Into<Option<ComponentNumericDomain>>,
    ) -> Self {
        let domain = domain.into();
        let mut current = &mut self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Optional { value } => current = value,
                Self::Scalar { numeric_domain, .. } => {
                    *numeric_domain = domain;
                    return self;
                }
                shape => {
                    if domain.is_some() && shape.validate().is_ok() {
                        *shape = Self::Scalar {
                            kind: shape.invalid_scalar_kind(),
                            numeric_domain: domain,
                            numeric_interval: None,
                        };
                    }
                    return self;
                }
            }
        }
        self
    }

    /// Sets or clears the interval of a scalar, optionally wrapped in Optional.
    /// For non-scalars, including bitmasks, Some produces an invalid schema and None preserves the shape.
    #[must_use]
    pub fn with_numeric_interval(
        mut self,
        interval: impl Into<Option<ComponentNumericInterval>>,
    ) -> Self {
        let interval = interval.into();
        let mut current = &mut self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Optional { value } => current = value,
                Self::Scalar {
                    numeric_interval, ..
                } => {
                    *numeric_interval = interval;
                    return self;
                }
                shape => {
                    if interval.is_some() && shape.validate().is_ok() {
                        *shape = Self::Scalar {
                            kind: shape.invalid_scalar_kind(),
                            numeric_domain: None,
                            numeric_interval: interval,
                        };
                    }
                    return self;
                }
            }
        }
        self
    }

    #[must_use]
    pub fn value_kind(&self) -> ComponentValueKind {
        let mut current = self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Scalar { kind, .. } | Self::Opaque { kind } => return *kind,
                Self::EntityRef => return ComponentValueKind::EntityRef,
                Self::AssetRef { .. }
                | Self::AssetProductRef { .. }
                | Self::StableAssetRef { .. } => {
                    return ComponentValueKind::AssetRef;
                }
                Self::Record { .. }
                | Self::Map { .. }
                | Self::DynamicMap { .. }
                | Self::Enum { .. } => {
                    return ComponentValueKind::Map;
                }
                Self::List { .. } | Self::KeyedList { .. } | Self::Set { .. } => {
                    return ComponentValueKind::List;
                }
                Self::Bitmask { .. } => return ComponentValueKind::U64,
                Self::Optional { value } => current = value,
            }
        }
        ComponentValueKind::Null
    }

    #[must_use]
    pub fn numeric_domain(&self) -> Option<ComponentNumericDomain> {
        let mut current = self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Scalar { numeric_domain, .. } => return *numeric_domain,
                Self::Optional { value } => current = value,
                _ => return None,
            }
        }
        None
    }

    #[must_use]
    pub fn numeric_interval(&self) -> Option<ComponentNumericInterval> {
        let mut current = self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Scalar {
                    numeric_interval, ..
                } => return *numeric_interval,
                Self::Optional { value } => current = value,
                _ => return None,
            }
        }
        None
    }

    #[must_use]
    pub fn contains_kind(&self, kind: ComponentValueKind) -> bool {
        self.validate().is_ok() && self.declares_kind(kind)
    }

    pub(crate) fn declares_kind(&self, kind: ComponentValueKind) -> bool {
        match self {
            Self::Record { members } => members
                .iter()
                .any(|member| member.shape.declares_kind(kind)),
            Self::List { item } | Self::KeyedList { item, .. } | Self::Set { item } => {
                item.declares_kind(kind)
            }
            Self::Enum { variants } => variants
                .iter()
                .filter_map(|variant| variant.payload.as_ref())
                .any(|payload| payload.declares_kind(kind)),
            Self::Map { value } | Self::Optional { value } => value.declares_kind(kind),
            Self::DynamicMap { .. } => true,
            Self::Opaque { .. } => false,
            _ => self.value_kind() == kind,
        }
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "ComponentValueKind", rename_all = "snake_case")]
enum BinaryComponentValueKind {
    Null,
    Bool,
    I64,
    U64,
    F64,
    String,
    List,
    Map,
    AssetRef,
    EntityRef,
    PackedU16,
    PackedU32,
    PackedI32,
    PackedF32,
    Bytes,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentValueKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() {
            return BinaryComponentValueKind::serialize(self, serializer);
        }
        serializer.serialize_str(match self {
            Self::Null => "null",
            Self::Bool => "bool",
            Self::I64 => "i64",
            Self::U64 => "u64",
            Self::F64 => "f64",
            Self::String => "string",
            Self::List => "list",
            Self::Map => "map",
            Self::AssetRef => "asset_ref",
            Self::EntityRef => "entity_ref",
            Self::PackedU16 => "packed_u16",
            Self::PackedU32 => "packed_u32",
            Self::PackedI32 => "packed_i32",
            Self::PackedF32 => "packed_f32",
            Self::Bytes => "bytes",
        })
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentValueKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !deserializer.is_human_readable() {
            return BinaryComponentValueKind::deserialize(deserializer);
        }
        match <String as serde::Deserialize>::deserialize(deserializer)?.as_str() {
            "null" => Ok(Self::Null),
            "bool" => Ok(Self::Bool),
            "i64" => Ok(Self::I64),
            "u64" => Ok(Self::U64),
            "f64" => Ok(Self::F64),
            "string" => Ok(Self::String),
            "list" => Ok(Self::List),
            "map" => Ok(Self::Map),
            "asset_ref" => Ok(Self::AssetRef),
            "entity_ref" => Ok(Self::EntityRef),
            "packed_u16" => Ok(Self::PackedU16),
            "packed_u32" => Ok(Self::PackedU32),
            "packed_i32" => Ok(Self::PackedI32),
            "packed_f32" => Ok(Self::PackedF32),
            "bytes" => Ok(Self::Bytes),
            _ => Err(serde::de::Error::custom("unknown component value kind")),
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ComponentNumericDomain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::F32 => "f32",
        })
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ComponentNumericDomain {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match <String as serde::Deserialize>::deserialize(deserializer)?.as_str() {
            "i8" => Ok(Self::I8),
            "i16" => Ok(Self::I16),
            "i32" => Ok(Self::I32),
            "u8" => Ok(Self::U8),
            "u16" => Ok(Self::U16),
            "u32" => Ok(Self::U32),
            "f32" => Ok(Self::F32),
            _ => Err(serde::de::Error::custom("unknown component numeric domain")),
        }
    }
}

impl ComponentNumericDomain {
    #[must_use]
    pub const fn value_kind(self) -> ComponentValueKind {
        match self {
            Self::I8 | Self::I16 | Self::I32 => ComponentValueKind::I64,
            Self::U8 | Self::U16 | Self::U32 => ComponentValueKind::U64,
            Self::F32 => ComponentValueKind::F64,
        }
    }

    #[must_use]
    pub fn accepts_value<'a>(self, value: impl Into<ComponentValueRef<'a>>) -> bool {
        let value = value.into();
        match self {
            Self::I8 => value
                .as_i64()
                .is_some_and(|value| i8::try_from(value).is_ok()),
            Self::I16 => value
                .as_i64()
                .is_some_and(|value| i16::try_from(value).is_ok()),
            Self::I32 => value
                .as_i64()
                .is_some_and(|value| i32::try_from(value).is_ok()),
            Self::U8 => value
                .as_u64()
                .is_some_and(|value| u8::try_from(value).is_ok()),
            Self::U16 => value
                .as_u64()
                .is_some_and(|value| u16::try_from(value).is_ok()),
            Self::U32 => value
                .as_u64()
                .is_some_and(|value| u32::try_from(value).is_ok()),
            Self::F32 => value
                .as_f64()
                .is_some_and(|value| value >= f64::from(f32::MIN) && value <= f64::from(f32::MAX)),
        }
    }
}
