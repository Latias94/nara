use std::{fs, path::PathBuf};

use nara_app::App;

use super::asset_api::{
    AssetAppExt, AssetLoader, AssetPlugin, AssetProductRef, ImportedBundle, ImportedProduct,
    ImporterRegistry, NpakEntryKind, RuntimeAssetSource, watch::ProjectImportWatchPlugin,
};

pub(super) const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
pub(super) const COMPANION: &str = "0193a100-1111-7000-8000-000000000002";
pub(super) const IMPORTER: &str = "test.runtime";

pub(super) fn project(
    registry: ImporterRegistry,
    bytes: &[u8],
) -> (tempfile::TempDir, PathBuf, RuntimeAssetSource) {
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let entry = assets.join("entry.fixture");
    fs::write(&entry, bytes).unwrap();
    fs::write(
        assets.join("entry.fixture.meta"),
        format!(r#"(id: "{ENTRY}", importer: "{IMPORTER}", settings: ())"#),
    )
    .unwrap();
    fs::write(assets.join("companion.bin"), b"external").unwrap();
    fs::write(
        assets.join("companion.bin.meta"),
        format!(r#"(id: "{COMPANION}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        registry,
        "test",
    )
    .unwrap();
    (directory, entry, source)
}

#[cfg_attr(not(feature = "cook"), allow(dead_code))]
pub(super) fn compound_registry() -> ImporterRegistry {
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(IMPORTER, "1", |bytes, ctx| {
            let mut fields = bytes.splitn(2, |&byte| byte == b'|');
            let primary = fields.next().unwrap_or_default();
            let auxiliary = ctx.named_subproduct("auxiliary")?;
            let subproducts: Vec<_> = fields
                .map(|bytes| {
                    ImportedProduct::new(auxiliary, NpakEntryKind::Raw, bytes.to_vec(), vec![])
                })
                .collect();
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Raw,
                    primary.to_vec(),
                    subproducts
                        .iter()
                        .map(|product| product.reference)
                        .collect(),
                ),
                subproducts,
            )
        })
        .unwrap();
    registry
}

pub(super) fn app(source: &RuntimeAssetSource, loader: impl AssetLoader) -> App {
    let mut app = asset_app(source, loader);
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    app
}

pub(super) fn asset_app(source: &RuntimeAssetSource, loader: impl AssetLoader) -> App {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source.clone()).unwrap();
    app.register_asset_loader(loader).unwrap();
    app
}
