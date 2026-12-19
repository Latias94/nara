use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

#[cfg(feature = "runtime")]
use super::runtime::{CatalogMounts, LocaleChanged};
use super::{
    FormatError, LocArg, LocEntry, LocaleId, LocalizationCatalog, LocalizationCatalogError,
    MAX_FORMATTED_OUTPUT_BYTES, PluralCategory, locale::parent_tag, template,
};

/// Locale selection and lookup for headless games and ECS apps.
#[derive(Debug, Default)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct Localization {
    catalogs: BTreeMap<LocaleId, LocalizationCatalog>,
    active_locale: LocaleId,
    default_fallback: LocaleId,
    revision: u64,
    chain: Vec<LocaleId>,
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
        let previous = self.catalogs.insert(catalog.locale().clone(), catalog);
        self.bump_revision();
        previous
    }

    /// Adds a pack to the registered catalogs. Within its locale, incoming entries
    /// override existing keys and incoming fallbacks take priority. Mounted assets
    /// still win during lookup. A limit error leaves the original catalog intact.
    pub fn merge_locale_catalog(
        &mut self,
        other: LocalizationCatalog,
    ) -> Result<(), LocalizationCatalogError> {
        if let Some(existing) = self.catalogs.get_mut(other.locale()) {
            existing.overlay(other)?;
            self.bump_revision();
        } else {
            self.register_catalog(other);
        }
        Ok(())
    }

    /// Drops the registered pack and all resolved mounts of this locale. The
    /// active locale stays selected, so lookup immediately uses its fallbacks.
    pub fn unload_locale(&mut self, locale: &LocaleId) -> bool {
        let removed = self.catalogs.remove(locale).is_some();
        #[cfg(feature = "runtime")]
        let removed = self.mounts.unload_locale(locale) || removed;
        if removed {
            self.bump_revision();
        }
        removed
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

    /// Changes the locale immediately. When installed by the plugin, queues a change message.
    pub fn set_locale(&mut self, locale: LocaleId) -> bool {
        if locale == self.active_locale {
            return false;
        }
        let previous = std::mem::replace(&mut self.active_locale, locale);
        self.bump_revision();
        #[cfg(feature = "runtime")]
        if self.mounts.emit_locale_changes {
            self.mounts.locale_changes.push(LocaleChanged {
                previous_locale: previous,
                locale: self.active_locale.clone(),
                revision: self.revision,
            });
        }
        #[cfg(not(feature = "runtime"))]
        drop(previous);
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
        let mut chain = Vec::new();
        let active = self.active_locale.as_str();
        // A fallback's own chain is exhausted before trying the next fallback.
        let mut pending = vec![self.default_fallback.as_str(), active];
        let mut visited = BTreeSet::new();
        while let Some(tag) = pending.pop() {
            if !visited.insert(tag) {
                continue;
            }
            pending.extend(parent_tag(tag));
            if let Some(catalog) = self.catalog(tag) {
                chain.push(catalog.locale().clone());
                pending.extend(catalog.fallbacks().iter().rev().map(LocaleId::as_str));
            }
        }
        self.chain = chain;
    }

    fn resolve(&self, key: &str) -> Option<(&LocaleId, &LocEntry)> {
        self.chain.iter().find_map(|locale| {
            let catalog = self.catalog(locale.as_str())?;
            Some((catalog.locale(), catalog.get(key)?))
        })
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
    /// Output exceeding [`MAX_FORMATTED_OUTPUT_BYTES`] returns [`FormatError::OutputTooLarge`].
    pub fn tr_args(&self, key: &str, args: &[(&str, &str)]) -> Result<String, FormatError> {
        let text = self
            .resolve(key)
            .and_then(|(_, value)| value.template(PluralCategory::Other));
        text.map_or_else(
            || template::render_missing_key(key, false),
            |text| template::render(text, |name| string_arg(args, name), false),
        )
    }

    /// Formats strings and integers while keeping placeholders for missing arguments visible.
    /// Returns a prefix at a UTF-8 boundary when output exceeds [`MAX_FORMATTED_OUTPUT_BYTES`].
    #[must_use]
    pub fn tr_args_lossy(&self, key: &str, args: &[(&str, LocArg<'_>)]) -> String {
        let Some(text) = self
            .resolve(key)
            .and_then(|(_, value)| value.template(PluralCategory::Other))
        else {
            return template::render_missing_key(key, true).unwrap_or_default();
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
        .unwrap_or_else(|_| text[..text.floor_char_boundary(MAX_FORMATTED_OUTPUT_BYTES)].to_owned())
    }

    /// Selects the plural form in the locale that supplied the translation.
    /// The explicit `count` argument can override the text shown for `{count}`.
    /// Output exceeding [`MAX_FORMATTED_OUTPUT_BYTES`] returns [`FormatError::OutputTooLarge`].
    pub fn tr_plural(
        &self,
        key: &str,
        count: i64,
        args: &[(&str, &str)],
    ) -> Result<String, FormatError> {
        let Some((locale, value)) = self.resolve(key) else {
            return template::render_missing_key(key, false);
        };
        let Some(text) = value.template(PluralCategory::select(locale, count)) else {
            return template::render_missing_key(key, false);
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
    pub placeholder_mismatches: Vec<FormPlaceholderMismatch>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormPlaceholderMismatch {
    pub key: String,
    /// The target form used after falling back to `Other`, or `None` for plain text.
    pub category: Option<PluralCategory>,
    /// The reference form used for the same count, or `None` for plain text.
    pub reference_category: Option<PluralCategory>,
    /// A nonnegative integer that selects this pair of forms, if either entry is plural.
    pub representative_count: Option<i64>,
    pub expected: BTreeSet<String>,
    pub actual: BTreeSet<String>,
}

pub(super) fn audit_catalog(
    catalog: &LocalizationCatalog,
    reference: Option<&LocalizationCatalog>,
) -> LocaleAudit {
    let mut audit = LocaleAudit::default();
    let Some(reference) = reference else {
        return audit;
    };
    audit.missing_keys.extend(
        reference
            .keys()
            .filter(|key| catalog.get(key).is_none())
            .map(str::to_owned),
    );
    let pairs = reachable_plural_pairs(reference.locale(), catalog.locale());
    for (key, value) in catalog.entries() {
        let Some(expected) = reference.get(key) else {
            audit.extra_keys.push(key.clone());
            continue;
        };
        let mut compared = BTreeSet::new();
        for &(count, reference_category, target_category) in &pairs {
            let Some((reference_category, reference_text)) =
                expected.template_form(reference_category)
            else {
                continue;
            };
            let Some((category, text)) = value.template_form(target_category) else {
                continue;
            };
            if !compared.insert((reference_category, category)) {
                continue;
            }
            let expected = template::placeholders(reference_text);
            let actual = template::placeholders(text);
            if expected != actual {
                audit.placeholder_mismatches.push(FormPlaceholderMismatch {
                    key: key.clone(),
                    category,
                    reference_category,
                    representative_count: count.filter(|_| {
                        reference_category.is_some() || category.is_some()
                    }),
                    expected: expected.into_iter().map(str::to_owned).collect(),
                    actual: actual.into_iter().map(str::to_owned).collect(),
                });
            }
        }
    }
    audit
}

fn reachable_plural_pairs(
    reference: &LocaleId,
    target: &LocaleId,
) -> Vec<(Option<i64>, PluralCategory, PluralCategory)> {
    let mut seen = BTreeSet::new();
    // The integer families distinguish small counts, residues modulo 100, and nonzero
    // multiples of one million. Negative counts use the same categories as positive counts.
    (0..200)
        .chain(std::iter::once(1_000_000))
        .filter_map(|count| {
            let expected = PluralCategory::select(reference, count);
            let actual = PluralCategory::select(target, count);
            seen.insert((expected, actual))
                .then_some((Some(count), expected, actual))
        })
        // Uncounted lookups use Other even in locales where integers never select it.
        .chain(std::iter::once((
            None,
            PluralCategory::Other,
            PluralCategory::Other,
        )))
        .collect()
}
