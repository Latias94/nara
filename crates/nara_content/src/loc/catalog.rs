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
    entries: BTreeMap<String, ValidatedEntry>,
}

// Keep templates and their derived signatures together through overlays and shared clones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ValidatedEntry {
    pub value: LocEntry,
    pub forms: Box<[(Option<PluralCategory>, template::CompiledTemplate)]>,
}

impl ValidatedEntry {
    pub fn select(&self, requested: PluralCategory) -> Option<template::TemplateRef<'_>> {
        let (category, text) = match &self.value {
            LocEntry::Text(text) => (None, text),
            LocEntry::Plural(forms) => {
                let (&category, text) = forms
                    .get_key_value(&requested)
                    .or_else(|| forms.get_key_value(&PluralCategory::Other))?;
                (Some(category), text)
            }
        };
        let (_, compiled) = self.forms.iter().find(|(kind, _)| *kind == category)?;
        Some(template::TemplateRef {
            category,
            text,
            compiled,
        })
    }

    pub fn accepts(&self, name: &str) -> bool {
        self.forms.iter().any(|(_, form)| form.names.contains(name))
    }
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
        let mut validated = BTreeMap::new();
        for (key, entry) in entries {
            if key.is_empty() {
                return Err(LocalizationCatalogError::EmptyKey);
            }
            let compile = |category, text: &str| {
                template::CompiledTemplate::new(text)
                    .map(|form| (category, form))
                    .map_err(|source| LocalizationCatalogError::Template {
                        key: key.clone(),
                        category,
                        source,
                    })
            };
            let forms = match &entry {
                LocEntry::Text(text) => vec![compile(None, text)?],
                LocEntry::Plural(forms) => {
                    if !forms.contains_key(&PluralCategory::Other) {
                        return Err(LocalizationCatalogError::MissingOther { key });
                    }
                    forms
                        .iter()
                        .map(|(&category, text)| compile(Some(category), text))
                        .collect::<Result<Vec<_>, _>>()?
                }
            };
            validated.insert(
                key,
                ValidatedEntry {
                    value: entry,
                    forms: forms.into_boxed_slice(),
                },
            );
        }
        Ok(Self(Arc::new(Catalog {
            locale,
            fallbacks,
            entries: validated,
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
        Some(&self.validated(key)?.value)
    }

    pub(super) fn validated(&self, key: &str) -> Option<&ValidatedEntry> {
        self.0.entries.get(key)
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.entries.keys().map(String::as_str)
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = (&String, &LocEntry)> {
        self.validated_entries()
            .map(|(key, entry)| (key, &entry.value))
    }

    pub(super) fn validated_entries(&self) -> impl Iterator<Item = (&String, &ValidatedEntry)> {
        self.0.entries.iter()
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
