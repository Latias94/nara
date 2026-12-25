use std::fmt;

use serde::{Deserialize, Serialize, Serializer, de};

use super::{MAX_ENTRIES, MaterialLayoutTier, PsoManifest, PsoManifestEntry, PsoPassMask, VERSION};

const SCHEMA: &str = "nara.pso-manifest.v1";
pub const MAX_PSO_MANIFEST_BYTES: usize = 8 * 1024 * 1024;

impl Serialize for PsoManifest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ManifestDocument {
            schema: SCHEMA,
            version: VERSION,
            entries: self.entries(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PsoManifest {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Object(ManifestDocument {
            schema,
            version,
            entries,
        }) = Object::<ManifestDocument<String, Entries>>::deserialize(deserializer)?;
        if schema != SCHEMA {
            return Err(de::Error::custom("unsupported PSO manifest JSON schema"));
        }
        if version != VERSION {
            return Err(de::Error::custom(format!(
                "unsupported PSO manifest version {version}"
            )));
        }
        Self::from_ordered(entries.0).map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for PsoPassMask {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bits = u8::deserialize(deserializer)?;
        Self::from_bits(bits).ok_or_else(|| de::Error::custom("invalid PSO pass mask"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestDocument<S, E> {
    schema: S,
    version: u32,
    entries: E,
}

// Serde's derived struct readers also accept positional arrays. Require JSON objects.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

struct Entries(Vec<PsoManifestEntry>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> de::Visitor<'de> for EntriesVisitor {
            type Value = Entries;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "an array of up to {MAX_ENTRIES} PSO entries")
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(Object(entry)) = seq.next_element()? {
                    if entries.len() == MAX_ENTRIES {
                        return Err(de::Error::invalid_length(MAX_ENTRIES + 1, &self));
                    }
                    entries.push(entry);
                }
                Ok(Entries(entries))
            }
        }

        deserializer.deserialize_seq(EntriesVisitor)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "MaterialLayoutTier", rename_all = "snake_case")]
pub(super) enum TierWire {
    FullPbr,
    LeanPbr,
    UnlitCustom,
    MToon,
}

pub(super) mod topology_wire {
    use nara_asset_formats::model::MeshTopology;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(in super::super) fn serialize<S: Serializer>(
        topology: &MeshTopology,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match topology {
            MeshTopology::TriangleList => "triangle_list",
            MeshTopology::LineList => "line_list",
            MeshTopology::PointList => "point_list",
        })
    }

    pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<MeshTopology, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "triangle_list" => Ok(MeshTopology::TriangleList),
            "line_list" => Ok(MeshTopology::LineList),
            "point_list" => Ok(MeshTopology::PointList),
            other => Err(de::Error::unknown_variant(
                other,
                &["triangle_list", "line_list", "point_list"],
            )),
        }
    }
}

pub(super) mod digest_wire {
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(in super::super) fn serialize<S: Serializer>(
        digest: &Option<[u8; 32]>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match digest {
            Some(digest) => {
                serializer.serialize_some(blake3::Hash::from_bytes(*digest).to_hex().as_str())
            }
            None => serializer.serialize_none(),
        }
    }

    pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<[u8; 32]>, D::Error> {
        let Some(text) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        let digest = blake3::Hash::from_hex(&text).map_err(de::Error::custom)?;
        if digest.to_hex().as_str() != text {
            return Err(de::Error::custom("expected a lowercase BLAKE3 digest"));
        }
        Ok(Some(*digest.as_bytes()))
    }
}
