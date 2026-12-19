use std::{fmt, marker::PhantomData};

use serde::{
    Deserializer,
    de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor, value},
};

use super::*;
use crate::runtime::bridge::request_decode::{OperationSeed, TaggedVariant};

pub(super) struct LiveRequestSeed(pub(super) RuntimeBridgeLimits);

#[derive(Clone, Copy, Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RequestTag {
    DescribeCapabilities,
    ReadField,
    ReliableWrite,
    LookupOperationStatus,
}

impl<'de> DeserializeSeed<'de> for LiveRequestSeed {
    type Value = LiveBridgeRequest;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        input.deserialize_enum("LiveBridgeRequest", &[], self)
    }
}

impl<'de> Visitor<'de> for LiveRequestSeed {
    type Value = LiveBridgeRequest;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a live bridge request")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, input: A) -> Result<Self::Value, A::Error> {
        let (tag, variant) = input.variant::<RequestTag>()?;
        match tag {
            RequestTag::ReliableWrite => variant
                .newtype_variant_seed(BatchSeed(self.0))
                .map(LiveBridgeRequest::ReliableWrite),
            _ => {
                LiveBridgeRequest::deserialize(value::EnumAccessDeserializer::new(TaggedVariant {
                    tag: tag as u32,
                    variant,
                }))
            }
        }
    }
}

macro_rules! seeded_struct {
    ($seed:ident, $output:ident, $fields:ident, $limits:ident, {
        $($tag:ident => $field:ident: $decoder:expr $(=> $default:expr)?),+ $(,)?
    }) => {
        #[derive(Clone, Copy)]
        struct $seed(RuntimeBridgeLimits);

        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum $fields { $($tag),+ }

        impl<'de> DeserializeSeed<'de> for $seed {
            type Value = $output;

            fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
                input.deserialize_struct(stringify!($output), &[$(stringify!($field)),+], self)
            }
        }

        impl<'de> Visitor<'de> for $seed {
            type Value = $output;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(stringify!($output))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
                let $limits = self.0;
                Ok($output {
                    $($field: input.next_element_seed($decoder)?
                        .ok_or_else(|| de::Error::missing_field(stringify!($field)))?),+
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
                let $limits = self.0;
                $(let mut $field = None;)+
                while let Some(tag) = input.next_key()? {
                    match tag {
                        $($fields::$tag => {
                            if $field.is_some() {
                                return Err(de::Error::duplicate_field(stringify!($field)));
                            }
                            $field = Some(input.next_value_seed($decoder)?);
                        })+
                    }
                }
                Ok($output {
                    $($field: seeded_struct!(@field $field $(=> $default)?)),+
                })
            }
        }
    };
    (@field $field:ident => $default:expr) => { $field.unwrap_or($default) };
    (@field $field:ident) => {
        $field.ok_or_else(|| de::Error::missing_field(stringify!($field)))?
    };
}

seeded_struct!(BatchSeed, ReliableWriteBatch, BatchField, limits, {
    Key => key: PhantomData::<OperationKey>,
    Payload => payload: PayloadSeed(limits),
});

seeded_struct!(PayloadSeed, ReliableWritePayload, PayloadField, limits, {
    Fence => fence: PhantomData::<LiveFence>,
    ExpectedRevision => expected_revision: PhantomData::<Option<u64>> => None,
    Operations => operations: WritesSeed(limits),
    Atomicity => atomicity: PhantomData::<LiveWriteAtomicity> => LiveWriteAtomicity::Batch,
});

seeded_struct!(WriteSeed, FencedWrite, WriteField, limits, {
    Operation => operation: OperationSeed(limits.bulk_transform_cap() as usize),
    ExpectedValue => expected_value: wire::BoundedOptionComponentValue => None,
    ExpectedFieldVersion => expected_field_version: PhantomData::<Option<u64>> => None,
});

struct WritesSeed(RuntimeBridgeLimits);

impl<'de> DeserializeSeed<'de> for WritesSeed {
    type Value = Vec<FencedWrite>;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        wire::BoundedSequence::new(wire::MAX_WIRE_OPERATIONS, "reliable operations")
            .deserialize_using(input, WriteSeed(self.0))
    }
}
