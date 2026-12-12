use nara_asset::{AssetMeta, ImportError};
use nara_content::{
    loc::{self, LocaleSettings},
    table::{self, TableSettings},
};

#[derive(Clone, Copy)]
pub(super) enum TabularFormat {
    TableCsv,
    LocaleCsv,
    LocalePo,
}

impl TabularFormat {
    pub(super) const FORMATS: [Self; 3] = [Self::TableCsv, Self::LocaleCsv, Self::LocalePo];

    pub(super) fn for_importer(importer: &str) -> Option<Self> {
        Self::FORMATS
            .into_iter()
            .find(|format| format.importer() == importer)
    }

    pub(super) const fn importer(self) -> &'static str {
        match self {
            Self::TableCsv => "nara.csv-table",
            Self::LocaleCsv => "nara.csv-loc",
            Self::LocalePo => "nara.po-loc",
        }
    }

    pub(super) const fn source_limit(self) -> usize {
        match self {
            Self::TableCsv => table::MAX_DATA_TABLE_SOURCE_BYTES,
            Self::LocaleCsv | Self::LocalePo => loc::MAX_LOCALIZATION_SOURCE_BYTES,
        }
    }

    pub(super) const fn settings_example(self) -> &'static str {
        match self {
            Self::TableCsv => TableSettings::RON_EXAMPLE,
            Self::LocaleCsv | Self::LocalePo => LocaleSettings::RON_EXAMPLE,
        }
    }

    pub(super) fn validate(self, bytes: &[u8], meta: &AssetMeta) -> Result<(), ImportError> {
        match self {
            Self::TableCsv => parse_table(bytes, meta).map(drop),
            Self::LocaleCsv => parse_locale(bytes, meta, loc::parse_csv_localization).map(drop),
            Self::LocalePo => parse_locale(bytes, meta, loc::parse_po_localization).map(drop),
        }
    }
}

pub(super) fn parse_table(
    bytes: &[u8],
    meta: &AssetMeta,
) -> Result<table::DataTableSource, ImportError> {
    let settings: TableSettings = meta
        .settings()
        .map_err(|error| invalid_settings(TabularFormat::TableCsv, error))?;
    let schema = match settings.columns {
        Some(columns) => table::CsvTableSchema::Explicit {
            table_id: &settings.table_id,
            primary_key: &settings.primary_key,
            columns,
        },
        None => table::CsvTableSchema::Infer {
            table_id: &settings.table_id,
            primary_key: &settings.primary_key,
        },
    };
    let text = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
    table::parse_csv_table(text, schema).map_err(ImportError::adapter)
}

pub(super) type LocaleParser =
    fn(&str, &str) -> Result<loc::LocalizationCatalogSource, loc::LocalizationSourceError>;

pub(super) fn parse_locale(
    bytes: &[u8],
    meta: &AssetMeta,
    parser: LocaleParser,
) -> Result<loc::LocalizationCatalogSource, ImportError> {
    let settings: LocaleSettings = meta.settings().map_err(|error| {
        let format =
            TabularFormat::for_importer(meta.importer()).unwrap_or(TabularFormat::LocaleCsv);
        invalid_settings(format, error)
    })?;
    let text = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
    parser(text, &settings.locale).map_err(ImportError::adapter)
}

fn invalid_settings(format: TabularFormat, error: impl std::fmt::Display) -> ImportError {
    ImportError::adapter(format!(
        "invalid {} sidecar settings: {error}. Example: {}",
        format.importer(),
        format.settings_example()
    ))
}

pub(super) fn missing_sidecar_examples(suffix: &str) -> String {
    use std::fmt::Write as _;
    let formats: &[TabularFormat] = match suffix {
        "csv" => &[TabularFormat::TableCsv, TabularFormat::LocaleCsv],
        "po" => &[TabularFormat::LocalePo],
        _ => return String::new(),
    };
    let mut examples = String::from(
        ". Create the sidecar using one example below; adapt the settings to the file and use a unique UUID for each sidecar:",
    );
    for format in formats {
        let _ = write!(
            examples,
            "\nAssetMeta(id: \"0193a100-1111-7000-8000-000000000001\", importer: {:?}, settings: {})",
            format.importer(),
            format.settings_example()
        );
    }
    examples
}
