use std::{collections::BTreeMap, fmt, marker::PhantomData};

use nara_asset::{
    AUDIO_MIX_EXTENSIONS, AUDIO_MIX_IMPORTER, ImportError, ImportedBundle, ImporterRegistry,
    NpakEntryKind,
};
use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};

use super::{
    AudioMixAsset, AudioMixError, AudioMixSource, MAX_AUDIO_MIX_SOURCE_BYTES, check_bytes,
};

impl AudioMixAsset {
    /// Parses a v1 source document and validates all mixer references and limits.
    pub fn from_ron(source: &str) -> Result<Self, AudioMixError> {
        check_bytes(source.len(), MAX_AUDIO_MIX_SOURCE_BYTES)?;
        Self::from_document(ron::from_str::<AudioMixSource>(source)?)
    }
}

pub(super) fn from_source_bytes(bytes: &[u8]) -> Result<AudioMixAsset, AudioMixError> {
    check_bytes(bytes.len(), MAX_AUDIO_MIX_SOURCE_BYTES)?;
    AudioMixAsset::from_ron(std::str::from_utf8(bytes)?)
}

/// Registers the built-in path-independent `.audiomix.ron` importer for NAMX v1 products.
pub fn register_audio_mix_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        AUDIO_MIX_IMPORTER,
        "nara.audio-mix.graph.namx.v1",
        MAX_AUDIO_MIX_SOURCE_BYTES,
        AUDIO_MIX_EXTENSIONS,
        |bytes, context| {
            let mix = from_source_bytes(bytes).map_err(ImportError::adapter)?;
            let cooked = mix.encode_cooked().map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::AudioMix,
                cooked,
                mix.audio_dependencies(),
            ))
        },
    )
}

pub(super) fn unique_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct UniqueMap<K, V>(PhantomData<(K, V)>);

    impl<'de, K, V> Visitor<'de> for UniqueMap<K, V>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map with unique keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if values.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate audio mix map key"));
                }
            }
            Ok(values)
        }
    }

    deserializer.deserialize_map(UniqueMap(PhantomData))
}
