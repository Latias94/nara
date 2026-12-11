use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use crate::csv::Records;

use super::{
    LocEntry, LocaleId, LocalizationCatalogError, LocalizationCatalogSource,
    LocalizationSourceError, MAX_LOC_ENTRIES, MAX_LOCALIZATION_SOURCE_BYTES, source::parse_locale,
};

/// Parses a localization spreadsheet with a `key` column and either a column named for the
/// requested locale or a `text` column. The named locale takes precedence when both are present.
/// Uses RFC 4180 quoting and accepts CRLF or LF record endings.
/// An unquoted empty translation is absent. Use `""` for an explicit empty translation.
pub fn parse_csv_localization(
    csv: &str,
    locale: &str,
) -> Result<LocalizationCatalogSource, LocalizationSourceError> {
    if csv.len() > MAX_LOCALIZATION_SOURCE_BYTES {
        return Err(LocalizationSourceError::SourceTooLarge);
    }
    let mut input = Records::new(csv);
    let header = input
        .next_record(MAX_LOC_ENTRIES)?
        .ok_or_else(|| input.error("expected a header"))?;
    let mut names = BTreeSet::new();
    for field in &header {
        if field.text.is_empty() || !names.insert(field.text.as_ref()) {
            return Err(input.error("expected unique nonempty column names").into());
        }
    }
    let column = |name: &str| header.iter().position(|field| field.text == name);
    let key = column("key").ok_or_else(|| input.error("expected a 'key' column"))?;
    let locale_id = parse_locale(locale)?;
    let mut locales = BTreeMap::new();
    for (index, field) in header.iter().enumerate() {
        if !matches!(field.text.as_ref(), "key" | "text")
            && let Ok(id) = LocaleId::parse(&field.text)
            && locales.insert(id.clone(), index).is_some()
        {
            return Err(input
                .error(format!("duplicate locale column '{id}'"))
                .into());
        }
    }
    let text = locales
        .get(&locale_id)
        .copied()
        .or_else(|| column("text"))
        .ok_or_else(|| input.error(format!("expected a '{locale}' or 'text' column")))?;

    let mut entries = BTreeMap::new();
    while let Some(mut record) = input.next_record(header.len())? {
        if record.len() != header.len() {
            return Err(input
                .error(format!(
                    "expected {} fields, found {}",
                    header.len(),
                    record.len()
                ))
                .into());
        }
        if entries.len() == MAX_LOC_ENTRIES {
            return Err(LocalizationCatalogError::TooManyEntries.into());
        }
        let key = std::mem::take(&mut record[key].text).into_owned();
        if key.is_empty() {
            return Err(LocalizationCatalogError::EmptyKey.into());
        }
        let translation = &mut record[text];
        match entries.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(
                    (!translation.is_missing()).then(|| {
                        LocEntry::Text(std::mem::take(&mut translation.text).into_owned())
                    }),
                );
            }
            Entry::Occupied(entry) => {
                return Err(input
                    .error(format!("duplicate key '{}'", entry.key()))
                    .into());
            }
        }
    }
    let entries = entries
        .into_iter()
        .filter_map(|(key, entry)| entry.map(|entry| (key, entry)))
        .collect();
    LocalizationCatalogSource::from_entries(locale_id, Vec::new(), entries)
}
