use std::fmt;

use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor, value},
};

use super::{
    LiveEntityAddress, MAX_BULK_TRANSFORMS, RuntimeBatchRequest, RuntimeBridgeSession, RuntimeOp,
    World, wire::BoundedSequence,
};

pub(super) struct RequestSeed(usize);

impl RequestSeed {
    pub(super) fn new(world: &World) -> Self {
        Self(
            RuntimeBridgeSession::current(world).map_or(MAX_BULK_TRANSFORMS, |session| {
                session.limits().bulk_transform_cap()
            }) as usize,
        )
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RequestField {
    ProtocolVersion,
    Session,
    ExpectedRevision,
    Operations,
}

impl<'de> DeserializeSeed<'de> for RequestSeed {
    type Value = RuntimeBatchRequest;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        input.deserialize_struct(
            "RuntimeBatchRequest",
            &[
                "protocol_version",
                "session",
                "expected_revision",
                "operations",
            ],
            self,
        )
    }
}

impl<'de> Visitor<'de> for RequestSeed {
    type Value = RuntimeBatchRequest;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a runtime batch request")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        Ok(RuntimeBatchRequest {
            protocol_version: required(input.next_element()?, "protocol_version")?,
            session: required(input.next_element()?, "session")?,
            expected_revision: required(input.next_element()?, "expected_revision")?,
            operations: required(input.next_element_seed(Operations(self.0))?, "operations")?,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let (mut protocol_version, mut session, mut expected_revision, mut operations) =
            (None, None, None, None);
        while let Some(field) = input.next_key()? {
            match field {
                RequestField::ProtocolVersion => {
                    once(&mut protocol_version, "protocol_version", || {
                        input.next_value()
                    })?;
                }
                RequestField::Session => once(&mut session, "session", || input.next_value())?,
                RequestField::ExpectedRevision => {
                    once(&mut expected_revision, "expected_revision", || {
                        input.next_value()
                    })?;
                }
                RequestField::Operations => once(&mut operations, "operations", || {
                    input.next_value_seed(Operations(self.0))
                })?,
            }
        }
        Ok(RuntimeBatchRequest {
            protocol_version: required(protocol_version, "protocol_version")?,
            session: required(session, "session")?,
            expected_revision: expected_revision.flatten(),
            operations: required(operations, "operations")?,
        })
    }
}

struct Operations(usize);

impl<'de> DeserializeSeed<'de> for Operations {
    type Value = Vec<RuntimeOp>;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        BoundedSequence::new(super::wire::MAX_WIRE_OPERATIONS, "batch operations")
            .deserialize_using(input, OperationSeed(self.0))
    }
}

#[derive(Clone, Copy)]
pub(super) struct OperationSeed(pub(super) usize);

#[derive(Clone, Copy, Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum OperationTag {
    DescribeCapabilities,
    ListEntities,
    ReadComponent,
    ReadField,
    WriteField,
    InsertComponent,
    RemoveComponent,
    InvokeAction,
    ReadTransformsXy,
    WriteTransformsXy,
    ReadTransforms,
    WriteTransforms,
}

impl<'de> DeserializeSeed<'de> for OperationSeed {
    type Value = RuntimeOp;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        input.deserialize_enum("RuntimeOp", &[], self)
    }
}

impl<'de> Visitor<'de> for OperationSeed {
    type Value = RuntimeOp;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a runtime operation")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, input: A) -> Result<Self::Value, A::Error> {
        let (tag, variant) = input.variant::<OperationTag>()?;
        let stride = match tag {
            OperationTag::ReadTransformsXy | OperationTag::ReadTransforms => None,
            OperationTag::WriteTransformsXy => {
                Some(super::transforms::PackedTransform::Xy.stride())
            }
            OperationTag::WriteTransforms => Some(super::transforms::PackedTransform::Trs.stride()),
            _ => {
                return RuntimeOp::deserialize(value::EnumAccessDeserializer::new(TaggedVariant {
                    tag: tag as u32,
                    variant,
                }));
            }
        };
        let fields: &[&str] = if stride.is_some() {
            &["targets", "values"]
        } else {
            &["targets"]
        };
        variant.struct_variant(
            fields,
            TransformInput {
                tag,
                maximum: self.0,
                stride,
            },
        )
    }
}

pub(super) struct TaggedVariant<V> {
    pub(super) tag: u32,
    pub(super) variant: V,
}

impl<'de, V: VariantAccess<'de>> EnumAccess<'de> for TaggedVariant<V> {
    type Error = V::Error;
    type Variant = V;

    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<(S::Value, V), Self::Error> {
        let key = seed.deserialize(value::U32Deserializer::new(self.tag))?;
        Ok((key, self.variant))
    }
}

struct TransformInput {
    tag: OperationTag,
    maximum: usize,
    stride: Option<usize>,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum TransformField {
    Targets,
    Values,
}

impl TransformInput {
    fn op(self, targets: Vec<LiveEntityAddress>, values: Vec<f32>) -> RuntimeOp {
        match self.tag {
            OperationTag::ReadTransformsXy => RuntimeOp::ReadTransformsXy { targets },
            OperationTag::ReadTransforms => RuntimeOp::ReadTransforms { targets },
            OperationTag::WriteTransformsXy => RuntimeOp::WriteTransformsXy { targets, values },
            _ => RuntimeOp::WriteTransforms { targets, values },
        }
    }
}

impl<'de> Visitor<'de> for TransformInput {
    type Value = RuntimeOp;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a packed transform operation")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let targets = required(
            input.next_element_seed(BoundedSequence::new(
                self.maximum,
                "packed transform targets",
            ))?,
            "targets",
        )?;
        let values = if let Some(stride) = self.stride {
            required(
                input.next_element_seed(BoundedSequence::new(
                    self.maximum * stride,
                    "packed transform values",
                ))?,
                "values",
            )?
        } else {
            Vec::new()
        };
        Ok(self.op(targets, values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let (mut targets, mut values) = (None, None);
        while let Some(field) = input.next_key()? {
            match field {
                TransformField::Targets => once(&mut targets, "targets", || {
                    input.next_value_seed(BoundedSequence::new(
                        self.maximum,
                        "packed transform targets",
                    ))
                })?,
                TransformField::Values => {
                    let stride = self
                        .stride
                        .ok_or_else(|| de::Error::unknown_field("values", &["targets"]))?;
                    once(&mut values, "values", || {
                        input.next_value_seed(BoundedSequence::new(
                            self.maximum * stride,
                            "packed transform values",
                        ))
                    })?;
                }
            }
        }
        let values = if self.stride.is_some() {
            required(values, "values")?
        } else {
            Vec::new()
        };
        Ok(self.op(required(targets, "targets")?, values))
    }
}

fn required<T, E: de::Error>(value: Option<T>, field: &'static str) -> Result<T, E> {
    value.ok_or_else(|| E::missing_field(field))
}

fn once<T, E: de::Error>(
    value: &mut Option<T>,
    field: &'static str,
    read: impl FnOnce() -> Result<T, E>,
) -> Result<(), E> {
    if value.is_some() {
        return Err(E::duplicate_field(field));
    }
    *value = Some(read()?);
    Ok(())
}
