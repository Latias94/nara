use std::path::Path;

use nara_asset::{
    AssetPathScope, AssetScanError, AssetSourcePath, HEIGHTFIELD_IMPORTER, Heightfield3dAsset,
    ImportContext, ImporterRegistry, ProjectAssetDatabase,
    heightfield::{MAX_HEIGHTFIELD_SOURCE_BYTES, register_heightfield_importer},
    source::ProjectAssetSource,
};
use nara_core::vfs::DirAssetSource;

use super::{
    AssetInspection, Diagnostic, HeightfieldInspection, IndexedAsset, InspectError, Inspection,
    ProductInspection,
};

pub(super) fn inspect(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    report: &mut AssetInspection,
) -> Result<(), InspectError> {
    let bundle = import(&index.source(), &index.asset_root, asset)?;
    let primary = bundle.primary();
    let field = Heightfield3dAsset::from_cooked(&primary.bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            "nara.import.decode_heightfield",
            "import",
            error.to_string(),
        ))
    })?;
    let (min, max) = field.height_range();
    report.heightfield = Some(HeightfieldInspection {
        rows: field.rows(),
        columns: field.columns(),
        size: field.size().to_array(),
        height_scale: field.height_scale(),
        height_range: [min, max],
    });
    report.products.push(ProductInspection {
        reference: primary.reference,
        kind: primary.kind,
        byte_size: primary.bytes.len(),
        dependencies: primary.dependencies.clone(),
    });
    Ok(())
}

pub(in crate::workflow) fn check_sources(
    project: &Path,
    asset_root: &AssetSourcePath,
    database: &ProjectAssetDatabase,
) -> Result<Vec<Diagnostic>, AssetScanError> {
    let mut assets = database
        .records()
        .filter_map(IndexedAsset::new)
        .filter(|asset| asset.meta.importer() == HEIGHTFIELD_IMPORTER)
        .peekable();
    if assets.peek().is_none() {
        return Ok(Vec::new());
    }
    let directory = DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
        operation: "open project directory",
        path: project.to_owned(),
        source,
    })?;
    let source = ProjectAssetSource::new(&directory, database);
    let mut diagnostics = Vec::new();
    for asset in assets {
        if let Err(error) = import(&source, asset_root, asset) {
            diagnostics.extend(error.diagnostics);
        }
    }
    Ok(diagnostics)
}

fn import(
    source: &ProjectAssetSource<'_>,
    asset_root: &AssetSourcePath,
    asset: IndexedAsset<'_>,
) -> Result<nara_asset::ImportedBundle, InspectError> {
    let diagnostic = |message: String| {
        asset.locate(Diagnostic::error(
            "nara.import.heightfield",
            "import",
            message,
        ))
    };
    let bytes = asset
        .read(source, MAX_HEIGHTFIELD_SOURCE_BYTES as u64)
        .map_err(|error| diagnostic(error.to_string()))?;
    let platform = nara_asset::cook::host_import_target();
    let context = ImportContext::new(asset.meta, &platform)
        .with_project_source(source, AssetPathScope::under(asset_root.clone()));
    let mut importers = ImporterRegistry::new();
    register_heightfield_importer(&mut importers).map_err(|error| diagnostic(error.to_string()))?;
    importers
        .import(&bytes, &context)
        .map_err(|error| diagnostic(error.to_string()).into())
}
