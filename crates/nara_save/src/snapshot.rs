use nara_reflect::{
    __macro_support::postcard_serde, ComponentCodecError, ComponentValue, ComponentValueRef,
    ComponentValueShape, PostcardElementBudget, PostcardField, PostcardReference, Schema,
    SchemaValue,
};

use crate::{
    MemorySaveBackend, SaveError, SaveLimits, SaveLocation, SaveStore,
    wire::{SaveFile, SaveSchema},
};

/// A persistent game ID independent of process-local entity handles.
pub trait SnapshotRecord {
    type Id: Ord;

    fn snapshot_id(&self) -> Self::Id;
}

/// A canonical collection field for a game-defined save schema. Uses the same
/// reflected shape, Postcard encoding and collection budget as a plain vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRecords<T>(Vec<T>);

impl<T: SnapshotRecord> SnapshotRecords<T> {
    /// Sorts by persistent ID and rejects duplicates.
    pub fn new(mut records: Vec<T>) -> Result<Self, SaveError> {
        records.sort_unstable_by_key(T::snapshot_id);
        Self::from_sorted(records)
    }

    /// Validates already ordered records without sorting or allocating.
    pub fn from_sorted(records: Vec<T>) -> Result<Self, SaveError> {
        if let Some(index) = records
            .windows(2)
            .position(|pair| pair[0].snapshot_id() >= pair[1].snapshot_id())
        {
            return Err(SaveError::InvalidRecordOrder(index + 1));
        }
        Ok(Self(records))
    }

    pub fn into_vec(self) -> Vec<T> {
        self.0
    }
}

impl<T> std::ops::Deref for SnapshotRecords<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: SnapshotRecord + SchemaValue> SchemaValue for SnapshotRecords<T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const HAS_NESTED_OPTION: bool = T::HAS_NESTED_OPTION;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Vec::<T>::value_shape()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.0.encode()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        Self::from_sorted(Vec::<T>::decode(value, field)?).map_err(|_| {
            ComponentCodecError::invalid_field(field, "records with strictly increasing IDs")
        })
    }
}

impl<T: SnapshotRecord + PostcardField> PostcardField for SnapshotRecords<T> {
    const HAS_REFERENCES: bool = T::HAS_REFERENCES;

    fn write<S: postcard_serde::Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        self.0.write(serializer, depth, budget)
    }

    fn read<'de, D: postcard_serde::Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let records = Vec::<T>::read(deserializer, depth, budget)?;
        Self::from_sorted(records).map_err(postcard_serde::de::Error::custom)
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        self.0.visit_references(visit)
    }
}

/// Verifies an exported NSAV checkpoint against the requested schema and default limits.
pub fn decode_typed_snapshot<T: Schema>(bytes: &[u8]) -> Result<T, SaveError> {
    decode_typed_snapshot_with_limits(bytes, SaveLimits::default())
}

/// Validates both envelope and typed payload under bounded budgets.
pub fn decode_typed_snapshot_with_limits<T: Schema>(
    bytes: &[u8],
    limits: SaveLimits,
) -> Result<T, SaveError> {
    let limits = limits.bounded();
    let location = || SaveLocation::Slot("snapshot".into());
    SaveFile::parse_with_limits(bytes, limits, location)?.decode_with_limits(
        SaveSchema::of::<T>()?,
        limits,
        location,
    )
}

/// Exercises the same NSAV and Postcard codecs as a slot without backend I/O.
pub fn round_trip_typed_snapshot<T: Schema>(value: &T) -> Result<T, SaveError> {
    decode_typed_snapshot(&SaveStore::<MemorySaveBackend>::encode_snapshot(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, SchemaValue)]
    struct Actor {
        id: u32,
        score: i32,
    }

    impl SnapshotRecord for Actor {
        type Id = u32;

        fn snapshot_id(&self) -> Self::Id {
            self.id
        }
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(crate = "nara_reflect", id = "game.Roster", version = 1)]
    struct Roster {
        actors: SnapshotRecords<Actor>,
    }

    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "game.Roster", version = 1)]
    struct PlainRoster {
        actors: Vec<Actor>,
    }

    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "game.Roster", version = 2)]
    struct NewRoster {
        actors: SnapshotRecords<Actor>,
    }

    type Store = SaveStore<MemorySaveBackend>;

    fn actors() -> Vec<Actor> {
        vec![Actor { id: 1, score: 6 }, Actor { id: 9, score: -2 }]
    }

    #[test]
    fn ordered_records_are_wire_compatible_and_deterministic() {
        let mut reversed = actors();
        reversed.reverse();
        let roster = Roster {
            actors: SnapshotRecords::new(reversed).unwrap(),
        };
        let plain = PlainRoster { actors: actors() };
        let bytes = Store::encode_snapshot(&plain).unwrap();
        assert_eq!(Store::encode_snapshot(&roster).unwrap(), bytes);
        assert_eq!(decode_typed_snapshot::<Roster>(&bytes).unwrap(), roster);
        assert_eq!(round_trip_typed_snapshot(&roster).unwrap(), roster);
        assert_eq!(roster.actors.into_vec(), plain.actors);
        let empty = Roster {
            actors: SnapshotRecords::new(Vec::new()).unwrap(),
        };
        assert_eq!(round_trip_typed_snapshot(&empty).unwrap(), empty);
    }

    #[test]
    fn invalid_ids_fail_at_capture_and_decode() {
        let mut duplicates = actors();
        duplicates[1].id = 1;
        assert!(matches!(
            SnapshotRecords::new(duplicates.clone()),
            Err(SaveError::InvalidRecordOrder(1))
        ));
        let mut reversed = actors();
        reversed.reverse();
        for actors in [reversed, duplicates] {
            let value = actors.encode().unwrap();
            assert!(SnapshotRecords::<Actor>::decode((&value).into(), "actors").is_err());
            let bytes = Store::encode_snapshot(&PlainRoster { actors }).unwrap();
            assert!(matches!(
                decode_typed_snapshot::<Roster>(&bytes),
                Err(SaveError::Decode { .. })
            ));
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn memory_store_commits_and_loads_typed_collections() {
        use crate::{SaveOperationId, SaveSlotKey};

        let store = Store::with_backend(MemorySaveBackend::default());
        let key = SaveSlotKey::new("roster").unwrap();
        let roster = Roster {
            actors: SnapshotRecords::new(actors()).unwrap(),
        };
        nara_app::tasks::block_on(async {
            let receipt = store
                .commit_async(&key, None, SaveOperationId(1), &roster)
                .await
                .unwrap();
            let loaded = store.load_async::<Roster>(&key).await.unwrap();
            assert_eq!(loaded.revision, Some(receipt.revision));
            assert_eq!(loaded.value, Some(roster));
        });
    }

    #[test]
    fn exported_checkpoints_validate_version_and_digest() {
        let mut bytes = Store::encode_snapshot(&PlainRoster { actors: actors() }).unwrap();
        assert!(matches!(
            decode_typed_snapshot::<NewRoster>(&bytes),
            Err(SaveError::SchemaVersionMismatch {
                expected: 2,
                found: 1
            })
        ));
        *bytes.last_mut().unwrap() ^= 1;
        assert!(matches!(
            decode_typed_snapshot::<Roster>(&bytes),
            Err(SaveError::Corrupt { .. })
        ));
    }
}
