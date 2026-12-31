use std::{collections::btree_map::Entry, fmt, io, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};

use super::{
    BTreeMap, ComponentTypeId, ComponentValue, ComponentValueDecodeBudget, LiveEntityAddress,
    MAX_BULK_TRANSFORMS, MAX_REQUIRED_COMPONENTS, RuntimeBridgeCodecError, RuntimeOp,
};

pub(super) const MAX_WIRE_OPERATIONS: usize = 4_096;
const MAX_ACTION_ARGS: usize = 256;

pub(super) fn deserialize_component_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ComponentValue, D::Error> {
    ComponentValueDecodeBudget::default().deserialize_tagged(deserializer, 0)
}

pub(super) struct BoundedComponentValue<'a>(pub(super) &'a mut ComponentValueDecodeBudget);

impl<'de> DeserializeSeed<'de> for BoundedComponentValue<'_> {
    type Value = ComponentValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.0.deserialize_tagged(deserializer, 0)
    }
}

#[cfg(feature = "serde")]
#[derive(Clone, Copy)]
pub(super) struct BoundedOptionComponentValue;

#[cfg(feature = "serde")]
impl<'de> DeserializeSeed<'de> for BoundedOptionComponentValue {
    type Value = Option<ComponentValue>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_option(OptionComponentValueVisitor)
    }
}

#[cfg(feature = "serde")]
struct OptionComponentValueVisitor;

#[cfg(feature = "serde")]
impl<'de> Visitor<'de> for OptionComponentValueVisitor {
    type Value = Option<ComponentValue>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an optional component value")
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserialize_component_value(deserializer).map(Some)
    }
}

#[cfg(feature = "serde")]
pub(super) fn deserialize_option_component_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ComponentValue>, D::Error> {
    BoundedOptionComponentValue.deserialize(deserializer)
}

pub(super) fn deserialize_operations<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<RuntimeOp>, D::Error> {
    deserializer.deserialize_seq(BoundedSequence {
        maximum: MAX_WIRE_OPERATIONS,
        name: "batch operations",
        item: PhantomData,
    })
}

pub(super) fn deserialize_required_components<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ComponentTypeId>, D::Error> {
    deserializer.deserialize_seq(BoundedSequence {
        maximum: MAX_REQUIRED_COMPONENTS as usize,
        name: "required component IDs",
        item: PhantomData,
    })
}

pub(super) fn deserialize_transform_targets<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<LiveEntityAddress>, D::Error> {
    deserializer.deserialize_seq(BoundedSequence {
        maximum: MAX_BULK_TRANSFORMS as usize,
        name: "packed transform targets",
        item: PhantomData,
    })
}

pub(super) fn deserialize_transform_values<'de, const STRIDE: usize, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<f32>, D::Error> {
    deserializer.deserialize_seq(BoundedSequence {
        maximum: MAX_BULK_TRANSFORMS as usize * STRIDE,
        name: "packed transform values",
        item: PhantomData,
    })
}

pub(super) struct BoundedSequence<T> {
    maximum: usize,
    name: &'static str,
    item: PhantomData<T>,
}

impl<T> BoundedSequence<T> {
    pub(super) const fn new(maximum: usize, name: &'static str) -> Self {
        Self {
            maximum,
            name,
            item: PhantomData,
        }
    }

    pub(super) fn deserialize_using<'de, D, S>(self, input: D, item: S) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        S: DeserializeSeed<'de, Value = T> + Copy,
    {
        input.deserialize_seq(SeededSequence { bounds: self, item })
    }

    fn read<'de, A: SeqAccess<'de>>(
        &self,
        mut sequence: A,
        mut next: impl FnMut(&mut A) -> Result<Option<T>, A::Error>,
    ) -> Result<Vec<T>, A::Error> {
        let hint = sequence.size_hint().unwrap_or_default();
        let expected = SequenceLimit(self.maximum, self.name);
        if hint > self.maximum {
            return Err(de::Error::invalid_length(hint, &expected));
        }
        let mut items = Vec::with_capacity(hint);
        while items.len() < self.maximum {
            let Some(item) = next(&mut sequence)? else {
                return Ok(items);
            };
            if items.len() == items.capacity() {
                items.reserve_exact((items.len().max(4)).min(self.maximum - items.len()));
            }
            items.push(item);
        }
        sequence.next_element_seed(RejectExtra {
            length: self.maximum + 1,
            expected: &expected,
        })?;
        Ok(items)
    }
}

struct SequenceLimit(usize, &'static str);

impl de::Expected for SequenceLimit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "at most {} {}", self.0, self.1)
    }
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for BoundedSequence<T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        input.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedSequence<T> {
    type Value = Vec<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "at most {} {}", self.maximum, self.name)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, sequence: A) -> Result<Vec<T>, A::Error> {
        self.read(sequence, |sequence| sequence.next_element())
    }
}

struct SeededSequence<T, S> {
    bounds: BoundedSequence<T>,
    item: S,
}

impl<'de, T, S: DeserializeSeed<'de, Value = T> + Copy> Visitor<'de> for SeededSequence<T, S> {
    type Value = Vec<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        de::Expected::fmt(
            &SequenceLimit(self.bounds.maximum, self.bounds.name),
            formatter,
        )
    }

    fn visit_seq<A: SeqAccess<'de>>(self, sequence: A) -> Result<Self::Value, A::Error> {
        self.bounds
            .read(sequence, |sequence| sequence.next_element_seed(self.item))
    }
}

// Reject the first excess entry before decoding its contents when a length hint is missing.
struct RejectExtra<'a> {
    length: usize,
    expected: &'a dyn de::Expected,
}

impl<'de> DeserializeSeed<'de> for RejectExtra<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
        Err(de::Error::invalid_length(self.length, self.expected))
    }
}

pub(super) fn deserialize_action_args<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, ComponentValue>, D::Error> {
    deserializer.deserialize_map(ActionArgsVisitor)
}

struct ActionArgsVisitor;

impl<'de> Visitor<'de> for ActionArgsVisitor {
    type Value = BTreeMap<String, ComponentValue>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "at most {MAX_ACTION_ARGS} action arguments")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if let Some(length) = map.size_hint()
            && length > MAX_ACTION_ARGS
        {
            return Err(de::Error::invalid_length(length, &self));
        }
        let mut budget = ComponentValueDecodeBudget::default();
        let mut args = BTreeMap::new();
        while let Some(key) = map.next_key_seed(budget.key_seed())? {
            if args.len() == MAX_ACTION_ARGS {
                return Err(de::Error::invalid_length(MAX_ACTION_ARGS + 1, &self));
            }
            let Entry::Vacant(entry) = args.entry(key) else {
                return Err(de::Error::custom("duplicate action argument key"));
            };
            entry.insert(map.next_value_seed(BoundedComponentValue(&mut budget))?);
        }
        Ok(args)
    }
}

#[derive(Clone, Copy)]
pub(super) struct EncodedBudget {
    maximum: usize,
    bytes: usize,
    pub(super) exhausted: bool,
}

impl EncodedBudget {
    const ENVELOPE_OVERHEAD: usize = 512;
    const ITEM_OVERHEAD: usize = 1;

    pub(super) const fn new(maximum: usize) -> Self {
        Self {
            maximum,
            bytes: Self::ENVELOPE_OVERHEAD,
            exhausted: maximum < Self::ENVELOPE_OVERHEAD,
        }
    }

    pub(super) fn measure<E: fmt::Display>(
        &mut self,
        result: Option<&super::RuntimeOpResult>,
        error: &mut Option<String>,
        encode: impl FnOnce(&mut Self, &super::RuntimeOpResult) -> Result<(), E>,
    ) -> bool {
        // Nothing else writes between preflight and confirmation. The largest truncated
        // receipt has two u64 fields, a boolean and a null value, including JSON tags.
        const RECEIPT_BYTES: usize = 192;
        let Some(result) = result else {
            return self.maximum - self.bytes >= RECEIPT_BYTES + Self::ITEM_OVERHEAD;
        };
        let mut trial = *self;
        trial.reserve_separator();
        if trial.exhausted {
            return false;
        }
        if let Err(source) = encode(&mut trial, result) {
            *error = (!trial.exhausted).then(|| source.to_string());
            return false;
        }
        *error = None;
        *self = trial;
        true
    }

    fn reserve_separator(&mut self) {
        if self.bytes.saturating_add(Self::ITEM_OVERHEAD) > self.maximum {
            self.exhausted = true;
        } else {
            self.bytes += Self::ITEM_OVERHEAD;
        }
    }
}

impl io::Write for EncodedBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.maximum - self.bytes {
            self.exhausted = true;
            return Err(io::Error::other("frame byte limit exceeded"));
        }
        self.bytes += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct FrameWriter {
    maximum: usize,
    bytes: Vec<u8>,
    too_large: bool,
}

impl FrameWriter {
    pub(super) fn new(maximum: usize) -> Self {
        Self {
            maximum,
            bytes: Vec::new(),
            too_large: false,
        }
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(super) fn finish(
        self,
        result: Result<(), impl fmt::Display>,
    ) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
        if self.too_large {
            return Err(RuntimeBridgeCodecError::ResponseTooLarge);
        }
        result.map_err(|error| RuntimeBridgeCodecError::Encode(error.to_string()))?;
        Ok(self.bytes)
    }
}

impl io::Write for FrameWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.maximum - self.bytes.len() {
            self.too_large = true;
            return Err(io::Error::other("frame byte limit exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
