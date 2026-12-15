use nara_asset::{ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind};
use nara_content::loc;

use crate::tabular::{LocaleParser, TabularFormat, parse_locale};

pub(super) fn register(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    // Tabular formats need an explicit sidecar to select the document role and settings.
    nara_content::table::register_csv_table_importer(importers)?;
    for (format, version, parse) in [
        (
            TabularFormat::LocaleCsv,
            "nara.csv-loc.nloc.v1",
            loc::parse_csv_localization as LocaleParser,
        ),
        (
            TabularFormat::LocalePo,
            "nara.po-loc.nloc.v1",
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
