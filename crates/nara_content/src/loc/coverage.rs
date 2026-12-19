use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use super::{LocEntry, LocaleId, LocalizationCatalog, lookup::audit_catalog};

/// Unique placeholder names or positional indices in lexical order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlaceholderMismatch {
    pub key: String,
    pub expected: Vec<String>,
    pub actual: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocaleCoverageSummary {
    pub locale: LocaleId,
    pub total_reference_keys: usize,
    /// Direct, nonblank translations of reference keys. Placeholder validity
    /// is checked separately by `is_complete`.
    pub translated_keys: usize,
    pub missing_keys: Vec<String>,
    pub empty_values: Vec<String>,
    pub extra_keys: Vec<String>,
    pub placeholder_mismatches: Vec<PlaceholderMismatch>,
    pub coverage_ratio: f32,
}

impl LocaleCoverageSummary {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.missing_keys.is_empty()
            && self.empty_values.is_empty()
            && self.extra_keys.is_empty()
            && self.placeholder_mismatches.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalizationCoverageReport {
    pub reference_locale: LocaleId,
    pub locales: Vec<LocaleCoverageSummary>,
    pub missing_locales: Vec<LocaleId>,
}

impl LocalizationCoverageReport {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.missing_locales.is_empty()
            && self.locales.iter().all(LocaleCoverageSummary::is_complete)
    }
}

impl fmt::Display for LocalizationCoverageReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Reference locale {}", self.reference_locale)?;
        for locale in &self.missing_locales {
            write!(f, "\nMissing locale {locale}")?;
        }
        for summary in &self.locales {
            write!(
                f,
                "\n{} {}/{} ({:.1}%) translated, {} missing, {} empty, {} extra, {} placeholder mismatches",
                summary.locale,
                summary.translated_keys,
                summary.total_reference_keys,
                summary.coverage_ratio * 100.0,
                summary.missing_keys.len(),
                summary.empty_values.len(),
                summary.extra_keys.len(),
                summary.placeholder_mismatches.len()
            )?;
        }
        Ok(())
    }
}

/// Check every supplied catalog, including the reference, before fallback lookup.
/// As with `Localization::register_catalog`, the last catalog for a locale wins.
/// A missing reference prevents comparison and is always reported.
#[must_use]
pub fn validate_localization_coverage(
    reference_locale: &LocaleId,
    required_locales: &[LocaleId],
    catalogs: &[LocalizationCatalog],
) -> LocalizationCoverageReport {
    let catalogs: BTreeMap<_, _> = catalogs
        .iter()
        .map(|catalog| (catalog.locale(), catalog))
        .collect();
    let required: BTreeSet<_> = required_locales.iter().chain([reference_locale]).collect();
    let missing_locales = required
        .into_iter()
        .filter(|locale| !catalogs.contains_key(locale))
        .cloned()
        .collect();
    let mut locales = Vec::new();
    if let Some(reference) = catalogs.get(reference_locale) {
        for catalog in catalogs.values() {
            locales.push(summarize(reference, catalog));
        }
    }
    LocalizationCoverageReport {
        reference_locale: reference_locale.clone(),
        locales,
        missing_locales,
    }
}

fn summarize(
    reference: &LocalizationCatalog,
    catalog: &LocalizationCatalog,
) -> LocaleCoverageSummary {
    let audit = audit_catalog(catalog, Some(reference));
    let mut empty_values = Vec::new();
    let mut translated_keys = 0;
    for (key, entry) in catalog.entries() {
        let blank = match entry {
            LocEntry::Text(text) => text.trim().is_empty(),
            LocEntry::Plural(forms) => forms.values().any(|text| text.trim().is_empty()),
        };
        if blank {
            empty_values.push(key.clone());
        } else if reference.get(key).is_some() {
            translated_keys += 1;
        }
    }
    // Several reachable plural pairs can have the same placeholder difference.
    let mut placeholder_mismatches: Vec<_> = audit
        .placeholder_mismatches
        .into_iter()
        .map(|form| PlaceholderMismatch {
            key: form.key,
            expected: form.expected.into_iter().collect(),
            actual: form.actual.into_iter().collect(),
        })
        .collect();
    placeholder_mismatches.sort_unstable();
    placeholder_mismatches.dedup();
    LocaleCoverageSummary {
        locale: catalog.locale().clone(),
        total_reference_keys: reference.len(),
        translated_keys,
        missing_keys: audit.missing_keys,
        empty_values,
        extra_keys: audit.extra_keys,
        placeholder_mismatches,
        coverage_ratio: if reference.is_empty() {
            1.0
        } else {
            translated_keys as f32 / reference.len() as f32
        },
    }
}
