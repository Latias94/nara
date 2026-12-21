pub use nara_asset_formats::heightfield::{
    HeightfieldSource, HeightfieldSourceData, HeightfieldSourceError, MAX_HEIGHTFIELD_SOURCE_BYTES,
};

#[cfg(all(feature = "heightfield-import", any(unix, windows)))]
pub fn register_heightfield_importer(
    importers: &mut crate::ImporterRegistry,
) -> Result<(), crate::ImportError> {
    use crate::{
        AssetImporter, HEIGHTFIELD_EXTENSIONS, HEIGHTFIELD_IMPORTER, ImportContext, ImportError,
        ImportedBundle, NpakEntryKind,
    };

    struct HeightfieldImporter;

    impl AssetImporter for HeightfieldImporter {
        fn id(&self) -> &str {
            HEIGHTFIELD_IMPORTER
        }

        fn version(&self) -> &str {
            "nara.heightfield.nter.v1"
        }

        fn extensions(&self) -> &[&str] {
            HEIGHTFIELD_EXTENSIONS
        }

        fn source_limit(&self) -> usize {
            MAX_HEIGHTFIELD_SOURCE_BYTES
        }

        fn import(
            &self,
            bytes: &[u8],
            context: &ImportContext<'_>,
        ) -> Result<ImportedBundle, ImportError> {
            let source = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
            let heightfield = HeightfieldSource::from_ron(source)
                .map_err(ImportError::adapter)?
                .cook(|path| {
                    let id = context.resolve_relative_path(path)?;
                    context.read_dependency_source(id, crate::image::MAX_PNG_BYTES)
                })?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Heightfield,
                heightfield.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ))
        }
    }

    importers.register(HeightfieldImporter)
}
