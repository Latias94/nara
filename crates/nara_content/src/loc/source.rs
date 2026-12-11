use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    marker::PhantomData,
};

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};

use super::{
    LocEntry, LocaleId, LocaleIdError, LocalizationCatalog, LocalizationCatalogError,
    PluralCategory,
};

pub const MAX_LOCALIZATION_SOURCE_BYTES: usize = 4 * 1024 * 1024;
pub(super) const VERSION: u16 = 1;

pub type LocEntrySource = LocEntry;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u16,
    locale: String,
    #[serde(default)]
    fallbacks: Vec<String>,
    #[serde(deserialize_with = "unique_ron_map")]
    entries: BTreeMap<String, LocEntrySource>,
}

impl Document {
    fn from_bytes(bytes: &[u8]) -> Result<Self, LocalizationSourceError> {
        if bytes.len() > MAX_LOCALIZATION_SOURCE_BYTES {
            return Err(LocalizationSourceError::SourceTooLarge);
        }
        let doc: Self = ron::Options::default()
            .with_recursion_limit(32)
            .from_str(std::str::from_utf8(bytes)?)?;
        if doc.version != VERSION {
            return Err(LocalizationSourceError::UnsupportedVersion(doc.version));
        }
        Ok(doc)
    }
}

// Authored maps must preserve validation of every written value.
pub(crate) fn unique_ron_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord + fmt::Debug,
    V: Deserialize<'de>,
{
    struct UniqueMap<K, V>(PhantomData<(K, V)>);

    impl<'de, K, V> Visitor<'de> for UniqueMap<K, V>
    where
        K: Deserialize<'de> + Ord + fmt::Debug,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map with unique keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
            let mut values = BTreeMap::new();
            while let Some(key) = input.next_key()? {
                match values.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert(input.next_value()?);
                    }
                    Entry::Occupied(entry) => {
                        return Err(de::Error::custom(format_args!(
                            "duplicate map key {:?}",
                            entry.key()
                        )));
                    }
                }
            }
            Ok(values)
        }
    }

    deserializer.deserialize_map(UniqueMap(PhantomData))
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LocalizationSourceError {
    #[error("localization source exceeds {MAX_LOCALIZATION_SOURCE_BYTES} bytes")]
    SourceTooLarge,
    #[error("unsupported localization source version {0}")]
    UnsupportedVersion(u16),
    #[error("localization source is not UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("localization RON: {0}")]
    Ron(#[from] ron::error::SpannedError),
    #[error(transparent)]
    Csv(#[from] crate::CsvError),
    #[error("gettext PO line {line}: {message}")]
    Po { line: usize, message: String },
    #[error("invalid localization locale '{tag}': {source}")]
    Locale { tag: String, source: LocaleIdError },
    #[error(transparent)]
    Catalog(#[from] LocalizationCatalogError),
}

/// A plural entry missing its required `Other` form in an authored document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingPluralOther {
    pub source_index: usize,
    pub locale: LocaleId,
    pub key: String,
}

/// Collects missing `Other` forms in source order and then key order, before catalog validation.
/// Each document must be readable as version 1 RON with a valid locale. Use
/// [`LocalizationCatalogSource::from_ron`] for complete catalog validation.
pub fn audit_source_catalogs<'a>(
    sources: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<MissingPluralOther>, LocalizationSourceError> {
    let mut missing = Vec::new();
    for (source_index, source) in sources.into_iter().enumerate() {
        let doc = Document::from_bytes(source.as_bytes())?;
        let locale = parse_locale(doc.locale)?;
        for (key, entry) in doc.entries {
            if let LocEntry::Plural(forms) = entry
                && !forms.contains_key(&PluralCategory::Other)
            {
                missing.push(MissingPluralOther {
                    source_index,
                    locale: locale.clone(),
                    key,
                });
            }
        }
    }
    Ok(missing)
}

/// A validated localization source document. Version 1 `.loc.ron` syntax is shown below.
///
/// ```ron
/// (
///     version: 1,
///     locale: "en-US",
///     fallbacks: ["en"],
///     entries: {
///         "welcome": Text("Welcome, {player}!"),
///         "score": Plural({One: "{count} point", Other: "{count} points"}),
///     },
/// )
/// ```
#[derive(Debug, Clone)]
pub struct LocalizationCatalogSource(LocalizationCatalog);

impl LocalizationCatalogSource {
    pub fn from_ron(source: &str) -> Result<Self, LocalizationSourceError> {
        Self::from_bytes(source.as_bytes())
    }

    pub(super) fn from_bytes(bytes: &[u8]) -> Result<Self, LocalizationSourceError> {
        let doc = Document::from_bytes(bytes)?;
        let locale = parse_locale(&doc.locale)?;
        if doc.fallbacks.len() > super::MAX_FALLBACKS {
            return Err(LocalizationCatalogError::TooManyFallbacks.into());
        }
        let fallbacks = doc
            .fallbacks
            .iter()
            .map(parse_locale)
            .collect::<Result<_, _>>()?;
        Self::from_entries(locale, fallbacks, doc.entries)
    }

    pub(super) fn from_entries(
        locale: LocaleId,
        fallbacks: Vec<LocaleId>,
        entries: BTreeMap<String, LocEntry>,
    ) -> Result<Self, LocalizationSourceError> {
        Ok(Self(LocalizationCatalog::new(locale, fallbacks, entries)?))
    }

    #[must_use]
    pub fn catalog(&self) -> &LocalizationCatalog {
        &self.0
    }

    #[must_use]
    pub fn into_catalog(self) -> LocalizationCatalog {
        self.0
    }
}

pub(super) fn parse_locale(tag: impl AsRef<str>) -> Result<LocaleId, LocalizationSourceError> {
    let tag = tag.as_ref();
    LocaleId::parse(tag).map_err(|source| LocalizationSourceError::Locale {
        tag: tag.to_owned(),
        source,
    })
}

/// Adds the `.loc.ron` importer to the caller's Cook or development import registry.
#[cfg(feature = "cook")]
pub fn register_localization_importer(
    importers: &mut nara_asset::ImporterRegistry,
) -> Result<(), nara_asset::ImportError> {
    use nara_asset::{
        ImportError, ImportedBundle, LOCALIZATION_EXTENSIONS, LOCALIZATION_IMPORTER, NpakEntryKind,
    };

    importers.register_limited_path_independent_adapter_with_extensions(
        LOCALIZATION_IMPORTER,
        "nara.localization.nloc.v1",
        MAX_LOCALIZATION_SOURCE_BYTES,
        LOCALIZATION_EXTENSIONS,
        |bytes, context| {
            let catalog = LocalizationCatalogSource::from_bytes(bytes)
                .map_err(ImportError::adapter)?
                .into_catalog();
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::LocalizationCatalog,
                catalog.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ))
        },
    )
}
