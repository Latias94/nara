use std::{collections::BTreeMap, sync::Arc};

use super::{FormatError, LocaleId, PluralCategory, template};

pub const MAX_LOC_ENTRIES: usize = 65_536;
pub const MAX_FALLBACKS: usize = 32;

/// A translation template or a set of cardinal plural forms.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum LocEntry {
    Text(String),
    Plural(
        #[cfg_attr(
            feature = "authoring",
            serde(deserialize_with = "super::unique_ron_map")
        )]
        BTreeMap<PluralCategory, String>,
    ),
}

pub type LocValue = LocEntry;

impl LocEntry {
    pub(super) fn template(&self, category: PluralCategory) -> Option<&str> {
        self.template_form(category).map(|(_, text)| text)
    }

    pub(super) fn template_form(
        &self,
        category: PluralCategory,
    ) -> Option<(Option<PluralCategory>, &str)> {
        match self {
            Self::Text(text) => Some((None, text)),
            Self::Plural(forms) => forms
                .get_key_value(&category)
                .or_else(|| forms.get_key_value(&PluralCategory::Other))
                .map(|(&category, text)| (Some(category), text.as_str())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LocalizationCatalogError {
    #[error("localization catalog exceeds the limit of {MAX_LOC_ENTRIES} entries")]
    TooManyEntries,
    #[error("localization catalog exceeds the limit of {MAX_FALLBACKS} fallbacks")]
    TooManyFallbacks,
    #[error("localization keys must be nonempty")]
    EmptyKey,
    #[error("plural entry '{key}' requires an Other form")]
    MissingOther { key: String },
    #[error("entry '{key}', form {category:?}: {source}")]
    Template {
        key: String,
        category: Option<PluralCategory>,
        source: FormatError,
    },
}

/// An immutable catalog. Clones share the validated entries.
#[derive(Clone, Debug, Eq)]
pub struct LocalizationCatalog(Arc<Catalog>);

impl PartialEq for LocalizationCatalog {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Catalog {
    locale: LocaleId,
    fallbacks: Vec<LocaleId>,
    entries: BTreeMap<String, LocEntry>,
}

impl LocalizationCatalog {
    // Both inputs are validated. Check the combined limits before changing shared state.
    pub(super) fn overlay(&mut self, incoming: Self) -> Result<(), LocalizationCatalogError> {
        let mut fallbacks = incoming.fallbacks().to_vec();
        for locale in self.fallbacks() {
            if !fallbacks.contains(locale) {
                fallbacks.push(locale.clone());
            }
        }
        if fallbacks.len() > MAX_FALLBACKS {
            return Err(LocalizationCatalogError::TooManyFallbacks);
        }
        if self.len() + incoming.len() > MAX_LOC_ENTRIES {
            let added = incoming
                .keys()
                .filter(|key| self.get(key).is_none())
                .count();
            if self.len() + added > MAX_LOC_ENTRIES {
                return Err(LocalizationCatalogError::TooManyEntries);
            }
        }
        let catalog = Arc::make_mut(&mut self.0);
        catalog.fallbacks = fallbacks;
        catalog
            .entries
            .append(&mut Arc::unwrap_or_clone(incoming.0).entries);
        Ok(())
    }

    pub fn new(
        locale: LocaleId,
        fallbacks: Vec<LocaleId>,
        entries: BTreeMap<String, LocEntry>,
    ) -> Result<Self, LocalizationCatalogError> {
        if entries.len() > MAX_LOC_ENTRIES {
            return Err(LocalizationCatalogError::TooManyEntries);
        }
        if fallbacks.len() > MAX_FALLBACKS {
            return Err(LocalizationCatalogError::TooManyFallbacks);
        }
        for (key, entry) in &entries {
            if key.is_empty() {
                return Err(LocalizationCatalogError::EmptyKey);
            }
            let check = |category, text| {
                template::validate(text).map_err(|source| LocalizationCatalogError::Template {
                    key: key.clone(),
                    category,
                    source,
                })
            };
            match entry {
                LocEntry::Text(text) => check(None, text)?,
                LocEntry::Plural(forms) => {
                    if !forms.contains_key(&PluralCategory::Other) {
                        return Err(LocalizationCatalogError::MissingOther { key: key.clone() });
                    }
                    for (category, text) in forms {
                        check(Some(*category), text)?;
                    }
                }
            }
        }
        Ok(Self(Arc::new(Catalog {
            locale,
            fallbacks,
            entries,
        })))
    }

    #[must_use]
    pub fn locale(&self) -> &LocaleId {
        &self.0.locale
    }

    #[must_use]
    pub fn fallbacks(&self) -> &[LocaleId] {
        &self.0.fallbacks
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&LocValue> {
        self.0.entries.get(key)
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.entries.keys().map(String::as_str)
    }

    pub(super) fn entries(&self) -> &BTreeMap<String, LocEntry> {
        &self.0.entries
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.entries.is_empty()
    }
}
