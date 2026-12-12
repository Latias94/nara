use nara_asset::{ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind};
use nara_content::loc;

use crate::workflow::tabular::{LocaleParser, TabularFormat, parse_locale, parse_table};

pub(super) fn register(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    // Tabular formats need an explicit sidecar to select the document role and settings.
    importers.register_limited_path_independent_adapter(
        TabularFormat::TableCsv.importer(),
        "nara.csv-table.ntbl.v2",
        TabularFormat::TableCsv.source_limit(),
        |bytes, context| {
            let table = parse_table(bytes, context.meta())?.into_table();
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::DataTable,
                table.encode_cooked().map_err(ImportError::adapter)?,
                table.asset_dependencies().to_vec(),
            ))
        },
    )?;
    for (format, version, parse) in [
        (
            TabularFormat::LocaleCsv,
            "nara.csv-loc.nloc.v2",
            loc::parse_csv_localization as LocaleParser,
        ),
        (
            TabularFormat::LocalePo,
            "nara.po-loc.nloc.v2",
            loc::parse_po_localization as LocaleParser,
        ),
    ] {
        importers.register_limited_path_independent_adapter(
            format.importer(),
            version,
            format.source_limit(),
            move |bytes, context| {
                let catalog = parse_locale(bytes, context.meta(), parse)?.into_catalog();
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
