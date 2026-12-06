use std::collections::BTreeMap;

/// Game-owned identity of the state and assets used to produce a replay.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ReplayMetadata {
    pub seed: Option<u64>,
    pub scene_fingerprint: Option<String>,
    pub cook_fingerprint: Option<String>,
    pub physics_engine: Option<String>,
    pub physics_version: Option<String>,
    pub physics_features: Vec<String>,
    pub physics_math: Option<String>,
    pub physics_solver_lanes: Option<u8>,
    pub target_triple: Option<String>,
    pub build_profile: Option<String>,
    pub asset_fingerprints: BTreeMap<String, String>,
}

impl ReplayMetadata {
    pub const MAX_PHYSICS_FEATURES: usize = 32;
    pub const MAX_ASSET_FINGERPRINTS: usize = 1024;
    pub const MAX_STRING_BYTES: usize = 512;
    /// Combined UTF-8 size of field values, including keys of the asset fingerprint map.
    pub const MAX_TEXT_BYTES: usize = 64 * 1024;

    pub fn validate(&self) -> Result<(), ReplayMetadataError> {
        if self.physics_features.len() > Self::MAX_PHYSICS_FEATURES {
            return Err(ReplayMetadataError::FeatureLimit);
        }
        if self.asset_fingerprints.len() > Self::MAX_ASSET_FINGERPRINTS {
            return Err(ReplayMetadataError::AssetLimit);
        }
        let mut budget = TextBudget::default();
        for value in [
            &self.scene_fingerprint,
            &self.cook_fingerprint,
            &self.physics_engine,
            &self.physics_version,
            &self.physics_math,
            &self.target_triple,
            &self.build_profile,
        ]
        .into_iter()
        .filter_map(Option::as_ref)
        .chain(&self.physics_features)
        .chain(
            self.asset_fingerprints
                .iter()
                .flat_map(|(key, value)| [key, value]),
        ) {
            budget.claim(value)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplayMetadataError {
    #[error("too many replay physics features")]
    FeatureLimit,
    #[error("too many replay asset fingerprints")]
    AssetLimit,
    #[error("replay metadata string exceeds the byte limit")]
    StringLimit,
    #[error("replay metadata exceeds the total text byte budget")]
    TextBudget,
}

#[derive(Default)]
struct TextBudget(usize);

impl TextBudget {
    fn claim(&mut self, text: &str) -> Result<(), ReplayMetadataError> {
        if text.len() > ReplayMetadata::MAX_STRING_BYTES {
            return Err(ReplayMetadataError::StringLimit);
        }
        let total = self.0 + text.len();
        if total > ReplayMetadata::MAX_TEXT_BYTES {
            return Err(ReplayMetadataError::TextBudget);
        }
        self.0 = total;
        Ok(())
    }
}

#[cfg(feature = "serde")]
mod wire {
    use std::{fmt, marker::PhantomData};

    use serde::{
        Deserialize, Deserializer,
        de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    };

    use super::{BTreeMap, ReplayMetadata, TextBudget};
    use crate::replay::bounded::RejectExtra;

    #[derive(Clone, Copy, Deserialize)]
    #[serde(field_identifier, rename_all = "snake_case")]
    enum Field {
        Seed,
        SceneFingerprint,
        CookFingerprint,
        PhysicsEngine,
        PhysicsVersion,
        PhysicsFeatures,
        PhysicsMath,
        PhysicsSolverLanes,
        TargetTriple,
        BuildProfile,
        AssetFingerprints,
        #[serde(other)]
        Unknown,
    }

    impl<'de> Deserialize<'de> for ReplayMetadata {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            const FIELDS: &[&str] = &[
                "seed",
                "scene_fingerprint",
                "cook_fingerprint",
                "physics_engine",
                "physics_version",
                "physics_features",
                "physics_math",
                "physics_solver_lanes",
                "target_triple",
                "build_profile",
                "asset_fingerprints",
            ];

            struct MetadataVisitor;
            impl<'de> Visitor<'de> for MetadataVisitor {
                type Value = ReplayMetadata;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a replay metadata object")
                }

                fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
                    let mut budget = TextBudget::default();
                    Ok(ReplayMetadata {
                        seed: next(&mut seq, PhantomData, "seed")?,
                        scene_fingerprint: next(
                            &mut seq,
                            OptionalText(&mut budget),
                            "scene_fingerprint",
                        )?,
                        cook_fingerprint: next(
                            &mut seq,
                            OptionalText(&mut budget),
                            "cook_fingerprint",
                        )?,
                        physics_engine: next(
                            &mut seq,
                            OptionalText(&mut budget),
                            "physics_engine",
                        )?,
                        physics_version: next(
                            &mut seq,
                            OptionalText(&mut budget),
                            "physics_version",
                        )?,
                        physics_features: next(
                            &mut seq,
                            Features(&mut budget),
                            "physics_features",
                        )?,
                        physics_math: next(&mut seq, OptionalText(&mut budget), "physics_math")?,
                        physics_solver_lanes: next(&mut seq, PhantomData, "physics_solver_lanes")?,
                        target_triple: next(&mut seq, OptionalText(&mut budget), "target_triple")?,
                        build_profile: next(&mut seq, OptionalText(&mut budget), "build_profile")?,
                        asset_fingerprints: next(
                            &mut seq,
                            Assets(&mut budget),
                            "asset_fingerprints",
                        )?,
                    })
                }

                fn visit_map<M: MapAccess<'de>>(
                    self,
                    mut map: M,
                ) -> Result<ReplayMetadata, M::Error> {
                    let mut metadata = ReplayMetadata::default();
                    let mut budget = TextBudget::default();
                    let mut seen = 0_u16;
                    while let Some(field) = map.next_key::<Field>()? {
                        let bit = 1 << (field as u16);
                        if seen & bit != 0 {
                            return Err(de::Error::custom("duplicate replay metadata field"));
                        }
                        seen |= bit;
                        let text = OptionalText(&mut budget);
                        match field {
                            Field::Seed => metadata.seed = map.next_value()?,
                            Field::SceneFingerprint => {
                                metadata.scene_fingerprint = map.next_value_seed(text)?
                            }
                            Field::CookFingerprint => {
                                metadata.cook_fingerprint = map.next_value_seed(text)?
                            }
                            Field::PhysicsEngine => {
                                metadata.physics_engine = map.next_value_seed(text)?
                            }
                            Field::PhysicsVersion => {
                                metadata.physics_version = map.next_value_seed(text)?
                            }
                            Field::PhysicsFeatures => {
                                metadata.physics_features =
                                    map.next_value_seed(Features(&mut budget))?
                            }
                            Field::PhysicsMath => {
                                metadata.physics_math = map.next_value_seed(text)?
                            }
                            Field::PhysicsSolverLanes => {
                                metadata.physics_solver_lanes = map.next_value()?
                            }
                            Field::TargetTriple => {
                                metadata.target_triple = map.next_value_seed(text)?
                            }
                            Field::BuildProfile => {
                                metadata.build_profile = map.next_value_seed(text)?
                            }
                            Field::AssetFingerprints => {
                                metadata.asset_fingerprints =
                                    map.next_value_seed(Assets(&mut budget))?
                            }
                            Field::Unknown => {
                                return Err(de::Error::custom("unknown replay metadata field"));
                            }
                        }
                    }
                    Ok(metadata)
                }
            }

            deserializer.deserialize_struct("ReplayMetadata", FIELDS, MetadataVisitor)
        }
    }

    fn next<'de, S: SeqAccess<'de>, T>(
        seq: &mut S,
        seed: impl DeserializeSeed<'de, Value = T>,
        field: &'static str,
    ) -> Result<T, S::Error> {
        seq.next_element_seed(seed)?
            .ok_or_else(|| de::Error::missing_field(field))
    }

    struct Text<'a>(&'a mut TextBudget);

    impl<'de> DeserializeSeed<'de> for Text<'_> {
        type Value = String;

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
            deserializer.deserialize_str(self)
        }
    }

    impl Visitor<'_> for Text<'_> {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded replay metadata string")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
            self.0.claim(value).map_err(E::custom)?;
            Ok(value.to_owned())
        }

        fn visit_string<E: de::Error>(self, value: String) -> Result<String, E> {
            self.0.claim(&value).map_err(E::custom)?;
            Ok(value)
        }
    }

    struct OptionalText<'a>(&'a mut TextBudget);

    impl<'de> DeserializeSeed<'de> for OptionalText<'_> {
        type Value = Option<String>;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_option(self)
        }
    }

    impl<'de> Visitor<'de> for OptionalText<'_> {
        type Value = Option<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional replay metadata string")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            Text(self.0).deserialize(deserializer).map(Some)
        }
    }

    struct Features<'a>(&'a mut TextBudget);

    impl<'de> DeserializeSeed<'de> for Features<'_> {
        type Value = Vec<String>;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_seq(self)
        }
    }

    impl<'de> Visitor<'de> for Features<'_> {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded list of physics features")
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
            let mut features = Vec::new();
            while features.len() < ReplayMetadata::MAX_PHYSICS_FEATURES {
                let Some(feature) = seq.next_element_seed(Text(self.0))? else {
                    return Ok(features);
                };
                features.push(feature);
            }
            seq.next_element_seed(RejectExtra("too many replay physics features"))?;
            Ok(features)
        }
    }

    struct Assets<'a>(&'a mut TextBudget);

    impl<'de> DeserializeSeed<'de> for Assets<'_> {
        type Value = BTreeMap<String, String>;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_map(self)
        }
    }

    impl<'de> Visitor<'de> for Assets<'_> {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded map of asset fingerprints")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut assets = BTreeMap::new();
            while assets.len() < ReplayMetadata::MAX_ASSET_FINGERPRINTS {
                let Some(key) = map.next_key_seed(Text(self.0))? else {
                    return Ok(assets);
                };
                if assets.contains_key(&key) {
                    return Err(de::Error::custom("duplicate replay asset fingerprint"));
                }
                let value = map.next_value_seed(Text(self.0))?;
                assets.insert(key, value);
            }
            map.next_key_seed(RejectExtra("too many replay asset fingerprints"))?;
            Ok(assets)
        }
    }
}
