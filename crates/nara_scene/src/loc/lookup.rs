use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

#[cfg(feature = "runtime")]
use super::runtime::{CatalogMounts, LocaleChanged};
use super::{
    FormatError, LocArg, LocEntry, LocaleId, LocalizationCatalog, PluralCategory,
    locale::parent_tag, template,
};

/// Locale selection and lookup for headless games and ECS apps.
#[derive(Debug, Default)]
#[cfg_attr(feature = "runtime", derive(bevy_ecs::resource::Resource))]
pub struct Localization {
    catalogs: BTreeMap<LocaleId, LocalizationCatalog>,
    active_locale: LocaleId,
    default_fallback: LocaleId,
    revision: u64,
    #[cfg(feature = "runtime")]
    pub(super) mounts: CatalogMounts,
}

impl Localization {
    #[must_use]
    pub fn new(active_locale: LocaleId, default_fallback: LocaleId) -> Self {
        Self {
            active_locale,
            default_fallback,
            ..Self::default()
        }
    }

    /// Installs a catalog for its locale. A mounted catalog takes priority while resident.
    pub fn register_catalog(
        &mut self,
        catalog: LocalizationCatalog,
    ) -> Option<LocalizationCatalog> {
        self.bump_revision();
        self.catalogs.insert(catalog.locale().clone(), catalog)
    }

    #[must_use]
    pub fn catalog(&self, locale: &str) -> Option<&LocalizationCatalog> {
        #[cfg(feature = "runtime")]
        if let Some(catalog) = self.mounts.catalogs.get(locale) {
            return Some(catalog);
        }
        self.catalogs.get(locale)
    }

    #[must_use]
    pub fn active_locale(&self) -> &LocaleId {
        &self.active_locale
    }

    #[must_use]
    pub fn default_fallback(&self) -> &LocaleId {
        &self.default_fallback
    }

    /// Changes the locale immediately and queues a message for the plugin's next update.
    pub fn set_locale(&mut self, locale: LocaleId) -> bool {
        if locale == self.active_locale {
            return false;
        }
        self.bump_revision();
        #[cfg(feature = "runtime")]
        self.mounts.locale_changes.push(LocaleChanged {
            previous_locale: self.active_locale.clone(),
            locale: locale.clone(),
            revision: self.revision,
        });
        self.active_locale = locale;
        true
    }

    pub fn set_default_fallback(&mut self, locale: LocaleId) -> bool {
        if locale == self.default_fallback {
            return false;
        }
        self.default_fallback = locale;
        self.bump_revision();
        true
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn resolve(&self, key: &str) -> Option<(&LocaleId, &LocEntry)> {
        let active = self.active_locale.as_str();
        if let Some(catalog) = self.catalog(active)
            && let Some(value) = catalog.get(key)
        {
            return Some((catalog.locale(), value));
        }

        // A fallback's own chain is exhausted before trying the next fallback.
        let mut pending = vec![self.default_fallback.as_str(), active];
        let mut visited = BTreeSet::new();
        while let Some(tag) = pending.pop() {
            if !visited.insert(tag) {
                continue;
            }
            pending.extend(parent_tag(tag));
            if let Some(catalog) = self.catalog(tag) {
                if let Some(value) = catalog.get(key) {
                    return Some((catalog.locale(), value));
                }
                pending.extend(catalog.fallbacks().iter().rev().map(LocaleId::as_str));
            }
        }
        None
    }

    /// Returns `None` when the key is absent from the entire fallback chain.
    /// Plural entries use their `Other` form when no count is supplied.
    #[must_use]
    pub fn try_tr(&self, key: &str) -> Option<Cow<'_, str>> {
        let (_, value) = self.resolve(key)?;
        value
            .template(PluralCategory::Other)
            .map(template::unescape)
    }

    #[must_use]
    pub fn tr(&self, key: &str) -> Cow<'_, str> {
        self.try_tr(key)
            .unwrap_or_else(|| Cow::Owned(missing_key(key)))
    }

    /// Interpolates named string arguments. Missing keys produce the same marker as [`Self::tr`].
    pub fn tr_args(&self, key: &str, args: &[(&str, &str)]) -> Result<String, FormatError> {
        let text = self
            .resolve(key)
            .and_then(|(_, value)| value.template(PluralCategory::Other));
        text.map_or_else(
            || Ok(missing_key(key)),
            |text| template::render(text, |name| string_arg(args, name), false),
        )
    }

    /// Formats strings and integers while keeping placeholders for missing arguments visible.
    #[must_use]
    pub fn tr_args_lossy(&self, key: &str, args: &[(&str, LocArg<'_>)]) -> String {
        let Some(text) = self
            .resolve(key)
            .and_then(|(_, value)| value.template(PluralCategory::Other))
        else {
            return missing_key(key);
        };
        template::render(
            text,
            |name| {
                args.iter()
                    .find(|(arg, _)| *arg == name)
                    .map(|(_, value)| *value)
            },
            true,
        )
        .unwrap_or_else(|_| text.to_owned())
    }

    /// Selects the plural form in the locale that supplied the translation.
    /// The explicit `count` argument can override the text shown for `{count}`.
    pub fn tr_plural(
        &self,
        key: &str,
        count: i64,
        args: &[(&str, &str)],
    ) -> Result<String, FormatError> {
        let Some((locale, value)) = self.resolve(key) else {
            return Ok(missing_key(key));
        };
        let Some(text) = value.template(PluralCategory::select(locale, count)) else {
            return Ok(missing_key(key));
        };
        template::render(
            text,
            |name| {
                string_arg(args, name).or_else(|| (name == "count").then_some(LocArg::Int(count)))
            },
            false,
        )
    }

    /// Compares effective catalogs directly against the reference locale, before lookup fallbacks.
    #[must_use]
    pub fn audit(&self, reference_locale: &LocaleId) -> LocalizationAuditReport {
        let reference = self.catalog(reference_locale.as_str());
        let locales = self.catalogs.keys();
        #[cfg(feature = "runtime")]
        let locales = locales.chain(self.mounts.catalogs.keys());
        let locales = locales
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|locale| {
                let catalog = self.catalog(locale.as_str())?;
                Some((locale.clone(), audit_catalog(catalog, reference)))
            })
            .collect();
        LocalizationAuditReport {
            reference_locale: reference_locale.clone(),
            reference_found: reference.is_some(),
            locales,
        }
    }
}

fn missing_key(key: &str) -> String {
    format!("[missing:{key}]")
}

fn string_arg<'a>(args: &[(&str, &'a str)], name: &str) -> Option<LocArg<'a>> {
    args.iter()
        .find(|(arg, _)| *arg == name)
        .map(|(_, value)| LocArg::Str(value))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalizationAuditReport {
    pub reference_locale: LocaleId,
    pub reference_found: bool,
    pub locales: BTreeMap<LocaleId, LocaleAudit>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocaleAudit {
    pub missing_keys: Vec<String>,
    pub extra_keys: Vec<String>,
    pub placeholder_mismatches: Vec<PlaceholderMismatch>,
    pub missing_plural_other: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderMismatch {
    pub key: String,
    pub category: Option<PluralCategory>,
    pub expected: BTreeSet<String>,
    pub actual: BTreeSet<String>,
}

fn audit_catalog(
    catalog: &LocalizationCatalog,
    reference: Option<&LocalizationCatalog>,
) -> LocaleAudit {
    let mut audit = LocaleAudit::default();
    if let Some(reference) = reference {
        audit.missing_keys.extend(
            reference
                .keys()
                .filter(|key| catalog.get(key).is_none())
                .map(str::to_owned),
        );
    }
    for (key, value) in catalog.entries() {
        if let LocEntry::Plural(forms) = value
            && !forms.contains_key(&PluralCategory::Other)
        {
            audit.missing_plural_other.push(key.clone());
        }
        let Some(reference) = reference else { continue };
        let Some(expected) = reference.get(key) else {
            audit.extra_keys.push(key.clone());
            continue;
        };
        let mut compare = |category: Option<PluralCategory>, text: &str| {
            let Some(reference_text) = expected.template(category.unwrap_or(PluralCategory::Other))
            else {
                return;
            };
            let expected = template::placeholders(reference_text);
            let actual = template::placeholders(text);
            if expected != actual {
                audit.placeholder_mismatches.push(PlaceholderMismatch {
                    key: key.clone(),
                    category,
                    expected: expected.into_iter().map(str::to_owned).collect(),
                    actual: actual.into_iter().map(str::to_owned).collect(),
                });
            }
        };
        match value {
            LocEntry::Text(text) => compare(None, text),
            LocEntry::Plural(forms) => {
                for (&category, text) in forms {
                    compare(Some(category), text);
                }
            }
        }
    }
    audit
}
