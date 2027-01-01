use std::{collections::BTreeMap, fmt};

use nara_reflect::{
    ComponentNumericDomain, ComponentValue, ComponentValueDecodeBudget, ComponentValueKind,
    ComponentValueShape,
};
use ron::{Deserializer, Options, extensions::Extensions};
use serde::{
    Deserialize,
    de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use super::{
    Assets, CompactValueError, RawRon, decode_asset, decode_asset_locator,
    layout::{Layout, Node, math_members},
};

pub(super) fn decode(
    raw: &RawRon,
    node: Node<'_>,
    depth: Option<usize>,
    assets: &Assets,
) -> Result<ComponentValue, CompactValueError> {
    let options = Options::default().with_default_extension(Extensions::IMPLICIT_SOME);
    let mut deserializer = Deserializer::from_str_with_options(raw.as_ron(), &options)?;
    let value = Decode {
        budget: &mut ComponentValueDecodeBudget::default(),
        node,
        assets,
        depth,
    }
    .deserialize(&mut deserializer)
    .map_err(|error| deserializer.span_error(error))?;
    deserializer
        .end()
        .map_err(|error| deserializer.span_error(error))?;
    Ok(value)
}

struct Decode<'a, 'b> {
    budget: &'b mut ComponentValueDecodeBudget,
    node: Node<'a>,
    assets: &'a Assets,
    depth: Option<usize>,
}

impl<'a> Decode<'a, '_> {
    fn at(self, node: Node<'a>) -> Self {
        Self { node, ..self }
    }

    fn child(&mut self, node: Node<'a>) -> Decode<'a, '_> {
        Decode {
            assets: self.assets,
            budget: self.budget,
            node,
            depth: Some(self.depth.map_or(0, |depth| depth + 1)),
        }
    }
}

impl<'de> DeserializeSeed<'de> for Decode<'_, '_> {
    type Value = ComponentValue;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        use ComponentValueShape as Shape;
        let depth = self.depth.unwrap_or_default();
        self.budget.check_depth(depth)?;
        // Layout aliases, optional wrappers, string/ref leaves, and dynamic visitors
        // account for their own nodes and payload bytes.
        if !matches!(
            self.node,
            Node::Layout(Layout::Leaf(_))
                | Node::Shape(
                    Shape::DynamicMap { .. }
                        | Shape::Scalar { .. }
                        | Shape::Optional { .. }
                        | Shape::EntityRef
                        | Shape::StableAssetRef { .. }
                        | Shape::AssetRef { .. }
                        | Shape::AssetProductRef { .. }
                )
                | Node::Dynamic
        ) {
            self.budget.begin_node(depth, 8)?;
        }
        match self.node {
            Node::Layout(Layout::Leaf(field)) => self
                .at(Node::Shape(field.shape()))
                .deserialize(deserializer),
            Node::Shape(Shape::Record { members }) if let Some(names) = math_members(members) => {
                deserializer.deserialize_tuple(names.len(), self)
            }
            Node::Layout(Layout::Fields(_)) | Node::Shape(Shape::Record { .. }) => {
                if self.node.named_fields() {
                    deserializer.deserialize_struct("", &[], self)
                } else {
                    deserializer.deserialize_map(self)
                }
            }
            Node::Layout(Layout::Indices(_))
            | Node::Shape(Shape::List { .. } | Shape::KeyedList { .. } | Shape::Set { .. }) => {
                deserializer.deserialize_seq(self)
            }
            Node::Shape(Shape::Map { .. } | Shape::Enum { .. }) => {
                deserializer.deserialize_map(self)
            }
            Node::Shape(Shape::Bitmask { .. }) => {
                u64::deserialize(deserializer).map(ComponentValue::U64)
            }
            Node::Shape(Shape::DynamicMap { .. }) | Node::Dynamic => {
                let dynamic = DynamicValue {
                    budget: self.budget,
                    depth: self.depth.unwrap_or_default(),
                };
                match self.node {
                    Node::Dynamic => dynamic.deserialize(deserializer),
                    _ => {
                        dynamic.budget.check_depth(dynamic.depth)?;
                        deserializer.deserialize_map(dynamic)
                    }
                }
            }
            Node::Shape(Shape::Optional { .. }) => deserializer.deserialize_option(self),
            Node::Shape(Shape::EntityRef) => LeafTextSeed {
                budget: self.budget,
                depth,
            }
            .deserialize(deserializer)?
            .parse()
            .map(ComponentValue::EntityReference)
            .map_err(D::Error::custom),
            Node::Shape(Shape::StableAssetRef { .. }) => {
                let reference = LeafTextSeed {
                    budget: self.budget,
                    depth,
                }
                .deserialize(deserializer)?;
                decode_asset(&reference, self.assets)
                    .map(ComponentValue::AssetReference)
                    .map_err(D::Error::custom)
            }
            Node::Shape(Shape::AssetRef { .. } | Shape::AssetProductRef { .. }) => {
                let reference = LeafTextSeed {
                    budget: self.budget,
                    depth,
                }
                .deserialize(deserializer)?;
                decode_asset_locator(&reference, self.assets).map_err(D::Error::custom)
            }
            Node::Shape(Shape::Scalar {
                numeric_domain: Some(ComponentNumericDomain::F32),
                ..
            }) => {
                self.budget.begin_node(depth, 8)?;
                ComponentValue::f64(f32::deserialize(deserializer)?.into())
                    .map_err(D::Error::custom)
            }
            Node::Shape(Shape::Scalar { kind, .. }) => {
                decode_scalar(*kind, deserializer, self.budget, depth)
            }
            Node::Shape(Shape::Opaque { kind }) => {
                Err(D::Error::custom(CompactValueError::OpaqueShape(*kind)))
            }
        }
    }
}

impl<'de> Visitor<'de> for Decode<'_, '_> {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a compact value matching the scene schema")
    }

    fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
        self.budget.begin_node(self.depth.unwrap_or_default(), 8)?;
        Ok(ComponentValue::Null)
    }

    fn visit_some<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        match self.node {
            Node::Shape(ComponentValueShape::Optional { value }) => {
                self.at(Node::Shape(value)).deserialize(deserializer)
            }
            _ => Err(D::Error::custom(
                "unexpected Some value for non-optional field",
            )),
        }
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        self.budget.check_children(map.size_hint())?;
        let mut fields = BTreeMap::new();
        while let Some(name) = map.next_key_seed(self.budget.key_seed())? {
            let Some(node) = self.node.field(&name) else {
                return Err(A::Error::custom(format_args!("undeclared field {name:?}")));
            };
            match fields.entry(name) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(map.next_value_seed(self.child(node))?);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    return Err(A::Error::custom(format_args!(
                        "duplicate field {:?}",
                        entry.key()
                    )));
                }
            }
        }
        Ok(ComponentValue::Map(fields))
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.budget.check_children(seq.size_hint())?;
        if let Node::Shape(ComponentValueShape::Record { members }) = self.node
            && let Some(names) = math_members(members)
        {
            let mut fields = BTreeMap::new();
            for name in names {
                let node = self
                    .node
                    .field(name)
                    .ok_or_else(|| A::Error::custom("missing math member"))?;
                let value = seq.next_element_seed(self.child(node))?.ok_or_else(|| {
                    A::Error::custom(format_args!("missing math coordinate {name}"))
                })?;
                fields.insert((*name).to_owned(), value);
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::custom("too many math coordinates"));
            }
            return Ok(ComponentValue::Map(fields));
        }

        let mut items = Vec::new();
        while let Some(node) = self.node.item(items.len()) {
            let Some(value) = seq.next_element_seed(self.child(node))? else {
                return Ok(ComponentValue::List(items));
            };
            items.push(value);
        }
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(A::Error::custom(format_args!(
                "undeclared list index {}",
                items.len()
            )));
        }
        Ok(ComponentValue::List(items))
    }
}

struct DynamicValue<'a> {
    budget: &'a mut ComponentValueDecodeBudget,
    depth: usize,
}

impl DynamicValue<'_> {
    fn child(&mut self) -> DynamicValue<'_> {
        DynamicValue {
            budget: self.budget,
            depth: self.depth + 1,
        }
    }
}

impl<'de> DeserializeSeed<'de> for DynamicValue<'_> {
    type Value = ComponentValue;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.budget.check_depth(self.depth)?;
        self.budget.check_children(Some(1))?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for DynamicValue<'_> {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a compact map, list, or tagged component value")
    }

    fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
        self.budget.begin_node(self.depth, 8)?;
        Ok(ComponentValue::Null)
    }

    fn visit_some<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.budget.deserialize_tagged(deserializer, self.depth)
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        self.budget.begin_node(self.depth, 8)?;
        self.budget.check_children(map.size_hint())?;
        let mut fields = BTreeMap::new();
        while let Some(key) = map.next_key_seed(self.budget.key_seed())? {
            match fields.entry(key) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(map.next_value_seed(self.child())?);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    return Err(A::Error::custom(format_args!(
                        "duplicate field {:?}",
                        entry.key()
                    )));
                }
            }
        }
        Ok(ComponentValue::Map(fields))
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut sequence: A) -> Result<Self::Value, A::Error> {
        self.budget.begin_node(self.depth, 8)?;
        self.budget.check_children(sequence.size_hint())?;
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(self.child())? {
            values.push(value);
        }
        Ok(ComponentValue::List(values))
    }
}

fn decode_scalar<'de, D: serde::Deserializer<'de>>(
    kind: ComponentValueKind,
    deserializer: D,
    budget: &mut ComponentValueDecodeBudget,
    depth: usize,
) -> Result<ComponentValue, D::Error> {
    use ComponentValueKind as Kind;
    if !matches!(
        kind,
        Kind::String
            | Kind::PackedU16
            | Kind::PackedU32
            | Kind::PackedI32
            | Kind::PackedF32
            | Kind::Bytes
    ) {
        budget.begin_node(depth, 8)?;
    }
    match kind {
        Kind::Null => <()>::deserialize(deserializer).map(|()| ComponentValue::Null),
        Kind::Bool => bool::deserialize(deserializer).map(ComponentValue::Bool),
        Kind::I64 => i64::deserialize(deserializer).map(ComponentValue::I64),
        Kind::U64 => u64::deserialize(deserializer).map(ComponentValue::U64),
        Kind::F64 => ComponentValue::f64(f64::deserialize(deserializer)?).map_err(D::Error::custom),
        Kind::String => LeafTextSeed { budget, depth }
            .deserialize(deserializer)
            .map(ComponentValue::String),
        Kind::PackedU16 => packed(deserializer, budget, depth).map(ComponentValue::PackedU16),
        Kind::PackedU32 => packed(deserializer, budget, depth).map(ComponentValue::PackedU32),
        Kind::PackedI32 => packed(deserializer, budget, depth).map(ComponentValue::PackedI32),
        Kind::PackedF32 => packed(deserializer, budget, depth).map(ComponentValue::PackedF32),
        Kind::Bytes => packed(deserializer, budget, depth).map(ComponentValue::Bytes),
        _ => Err(D::Error::custom(CompactValueError::OpaqueShape(kind))),
    }
}

/// Decodes a leaf string or reference while charging exactly one node plus its UTF-8
/// byte payload (matching `validate_value_node` without requiring an extra child slot
/// or accepting raw RON byte literals).
struct LeafTextSeed<'a> {
    budget: &'a mut ComponentValueDecodeBudget,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for LeafTextSeed<'_> {
    type Value = String;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for LeafTextSeed<'_> {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string")
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<String, E> {
        self.budget
            .begin_node(self.depth, 8usize.saturating_add(value.len()))?;
        Ok(value.to_owned())
    }

    fn visit_string<E: Error>(self, value: String) -> Result<String, E> {
        self.budget
            .begin_node(self.depth, 8usize.saturating_add(value.len()))?;
        Ok(value)
    }
}

fn packed<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
    budget: &mut ComponentValueDecodeBudget,
    depth: usize,
) -> Result<Vec<T>, D::Error> {
    deserializer.deserialize_seq(Packed {
        budget,
        depth,
        marker: std::marker::PhantomData,
    })
}

// Packed elements share one node and consume the byte budget, just like tagged values.
struct Packed<'a, T> {
    budget: &'a mut ComponentValueDecodeBudget,
    depth: usize,
    marker: std::marker::PhantomData<T>,
}
impl<'de, T: Deserialize<'de>> Visitor<'de> for Packed<'_, T> {
    type Value = Vec<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a packed numeric array")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
        let mut items = Vec::new();
        // Bound allocation even for sequences with no length hint. The shared
        // budget additionally checks all preceding fields when charging the node.
        const MAX_PACKED_BYTES: usize = 4 * 1024 * 1024;
        while let Some(item) = seq.next_element()? {
            if items.len() >= MAX_PACKED_BYTES / size_of::<T>() {
                return Err(A::Error::custom("packed array exceeds byte budget"));
            }
            items.push(item);
        }
        self.budget
            .begin_node(self.depth, items.len() * size_of::<T>())?;
        Ok(items)
    }
}

#[test]
fn schema_guided_values_share_the_decode_budget() {
    use ComponentValueShape as Shape;
    let reject = |shape: Shape, text: String| {
        let raw = RawRon::from_ron(&text).unwrap();
        assert!(decode(&raw, Node::Shape(&shape), Some(0), &Assets::new()).is_err());
    };
    let number = Shape::scalar(ComponentValueKind::U64);
    reject(
        (0..41).fold(number.clone(), |shape, _| Shape::list(shape)),
        format!("{}1{}", "[".repeat(41), "]".repeat(41)),
    );
    reject(
        Shape::scalar(ComponentValueKind::String),
        format!("{:?}", "x".repeat(4 * 1024 * 1024 + 1)),
    );
    reject(Shape::list(number), format!("[{}]", "1,".repeat(16_384)));
    reject(
        Shape::scalar(ComponentValueKind::PackedU32),
        format!("[{}]", "0,".repeat(1_048_577)),
    );
    // Optional::Some must be transparent to node/depth budgets, matching validate_value_node.
    let opt_list = Shape::list(Shape::optional(Shape::scalar(ComponentValueKind::U64)));
    let valid_opt = RawRon::from_ron(&format!("[{}]", "Some(1),".repeat(9_000))).unwrap();
    assert!(decode(&valid_opt, Node::Shape(&opt_list), Some(0), &Assets::new()).is_ok());
    // Leaf strings must charge exactly 1 node without requiring an extra child slot, and reject byte literals.
    let str_list = Shape::list(Shape::scalar(ComponentValueKind::String));
    let exact_max_strings = RawRon::from_ron(&format!("[{}]", "\"a\",".repeat(16_383))).unwrap();
    assert!(
        decode(
            &exact_max_strings,
            Node::Shape(&str_list),
            Some(0),
            &Assets::new()
        )
        .is_ok()
    );
    reject(Shape::scalar(ComponentValueKind::String), "b\"abc\"".into());
}
