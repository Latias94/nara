use nara_asset::{ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind};
use nara_scene::{loc, table};
use serde::Deserialize;

use super::utf8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TableSettings {
    table_id: String,
    primary_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocaleSettings {
    locale: String,
}

pub(super) fn register(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    // Tabular formats need an explicit sidecar to select the document role and settings.
    importers.register_limited_path_independent_adapter(
        "nara.csv-table",
        "nara.csv-table.ntbl.v1",
        table::MAX_DATA_TABLE_SOURCE_BYTES,
        |bytes, context| {
            let settings: TableSettings = context.settings()?;
            let schema = table::CsvTableSchema::Infer {
                table_id: &settings.table_id,
                primary_key: &settings.primary_key,
            };
            let table = table::parse_csv_table(utf8(bytes)?, schema)
                .map_err(ImportError::adapter)?
                .into_table();
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::DataTable,
                table.encode_cooked().map_err(ImportError::adapter)?,
                table.asset_dependencies().to_vec(),
            ))
        },
    )?;
    type Parse =
        fn(&str, &str) -> Result<loc::LocalizationCatalogSource, loc::LocalizationSourceError>;
    for (id, version, parse) in [
        (
            "nara.csv-loc",
            "nara.csv-loc.nloc.v1",
            loc::parse_csv_localization as Parse,
        ),
        (
            "nara.po-loc",
            "nara.po-loc.nloc.v1",
            loc::parse_po_localization as Parse,
        ),
    ] {
        importers.register_limited_path_independent_adapter(
            id,
            version,
            loc::MAX_LOCALIZATION_SOURCE_BYTES,
            move |bytes, context| {
                let settings: LocaleSettings = context.settings()?;
                let catalog = parse(utf8(bytes)?, &settings.locale)
                    .map_err(ImportError::adapter)?
                    .into_catalog();
                Ok(ImportedBundle::primary_only(
                    context.source_id(),
                    NpakEntryKind::LocalizationCatalog,
                    catalog.encode_cooked().map_err(ImportError::adapter)?,
                    Vec::new(),
                ))
            },
        )?;
    }
    Ok(())
}
