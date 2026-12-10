use std::{fmt, sync::OnceLock};

use baozi::{
    AssetIo, AssetPath, ImportLimits, ImportMode, ImportReport, Importer, IoError, SharedBytes,
    formats::{
        gltf::{GltfOptions, GltfTangentsWithoutNormals},
        obj::ObjMaterialOptions,
        ply::PlyOptions,
    },
    io::AssetHandle,
};
use nara_asset::{AssetSourcePath, ImportContext, ImportDependencyIo, ImportError};

use super::{BaoziImportSettings, gltf_displacement};

pub(super) fn read_with_settings(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
) -> Result<ImportReport, ImportError> {
    let source_limit = ImportDependencyIo::MAX_FILE_BYTES;
    if bytes.len() > source_limit {
        return Err(ImportError::SourceTooLarge {
            actual: bytes.len(),
            limit: source_limit,
        });
    }
    let dependencies = ctx.dependency_io();
    let path = dependencies.as_ref().map_or_else(
        || ctx.source_path().map_or("model", AssetSourcePath::as_str),
        ImportDependencyIo::entry_path,
    );
    let entry = AssetPath::new(path).map_err(ImportError::adapter)?;
    let mut projection = gltf_displacement::project(bytes, settings)
        .map_err(|error| read_error(error.with_asset_path(entry.clone())))?;
    let json = projection.json.take();
    let input_limit = json
        .as_ref()
        .map_or(source_limit, |json| source_limit.max(json.len()));
    let importer = Importer::default()
        .with_mode(ImportMode::Strict)
        .with_limits(
            ImportLimits::default()
                .with_max_file_bytes(input_limit as u64)
                .with_max_depth(1_024),
        )
        .with_option(gltf_displacement::register(
            GltfOptions::default()
                .with_tangents_without_normals(GltfTangentsWithoutNormals::Ignore),
        ))
        .with_option(
            ObjMaterialOptions::default()
                .with_diffuse_only_textures(true)
                .with_last_definition_wins(true)
                .with_tokenize_mtllib(true)
                .with_allow_missing_companions(dependencies.is_some())
                .with_allow_undefined_materials(true),
        )
        .with_option(
            PlyOptions::default()
                .with_allow_unknown_elements(true)
                .with_allow_unknown_list_properties(true),
        );
    let mut report = if dependencies.is_some() || projection.bin.is_some() {
        let bin = projection
            .bin
            .take()
            .map(|(uri, source)| {
                let path = AssetPath::new(uri).map_err(ImportError::adapter)?;
                Ok::<_, ImportError>(EmbeddedBin {
                    path,
                    source,
                    snapshot: OnceLock::new(),
                })
            })
            .transpose()?;
        let authority = ProjectIo {
            entry: entry.clone(),
            primary: json.map_or_else(|| bytes.into(), SharedBytes::from),
            bin,
            dependencies,
        };
        let report = importer
            .read_asset(&authority, &entry)
            .map_err(read_error)?;
        if report
            .missing_assets()
            .chain(report.failed_assets())
            .next()
            .is_some()
            && let Some(dependencies) = &authority.dependencies
        {
            dependencies.invalidate_observations();
        }
        report
    } else if let Some(json) = json {
        importer
            .read_shared_bytes(entry.as_str(), json.into())
            .map_err(read_error)?
    } else {
        importer
            .read_bytes(entry.as_str(), bytes)
            .map_err(read_error)?
    };
    if report.format.id == "gltf" {
        projection
            .restore(&mut report.scene)
            .map_err(|error| read_error(error.with_asset_path(entry)))?;
    }
    Ok(report)
}

fn read_error(error: baozi::ImportError) -> ImportError {
    ImportError::adapter(BaoziReadError { source: error })
}

#[derive(Debug, thiserror::Error)]
struct BaoziReadError {
    source: baozi::ImportError,
}

impl fmt::Display for BaoziReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.source.code(), self.source)?;
        if let Some(path) = self.source.asset_path() {
            write!(formatter, " [{path}]")?;
        }
        Ok(())
    }
}

struct EmbeddedBin<'a> {
    path: AssetPath,
    source: &'a [u8],
    snapshot: OnceLock<SharedBytes>,
}

struct ProjectIo<'a> {
    entry: AssetPath,
    primary: SharedBytes,
    bin: Option<EmbeddedBin<'a>>,
    dependencies: Option<ImportDependencyIo>,
}

impl AssetIo for ProjectIo<'_> {
    fn open(&self, path: &AssetPath) -> Result<AssetHandle, IoError> {
        if path == &self.entry {
            return Ok(AssetHandle::Bytes(self.primary.clone()));
        }
        if let Some(bin) = self.bin.as_ref().filter(|bin| path == &bin.path) {
            // Baozi requires owned bytes when a buffer is opened. Snapshot it once on
            // demand, independently of the small JSON rewrite.
            let bytes = bin.snapshot.get_or_init(|| bin.source.into());
            return Ok(AssetHandle::Bytes(bytes.clone()));
        }
        // Baozi can reuse these immutable bytes across reads. Nara fingerprints the same
        // complete payload before handing it off, including data the decoder never visits.
        let bytes = self
            .dependencies
            .as_ref()
            .ok_or(IoError::NoBackend)?
            .read_path(path.as_str(), ImportDependencyIo::MAX_FILE_BYTES)?;
        Ok(AssetHandle::Bytes(bytes.into()))
    }

    fn resolve(&self, origin: &AssetPath, reference: &str) -> Result<AssetPath, IoError> {
        let resolved = origin.resolve_from_file(reference)?;
        if let Some(bin) = &self.bin
            && resolved == bin.path
            && (origin != &self.entry || reference != bin.path.as_str())
        {
            return Err(IoError::ExternalDenied);
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use nara_asset::AssetMeta;

    fn model_meta() -> AssetMeta {
        AssetMeta::from_ron(concat!(
            "AssetMeta(id: \"0193a100-1111-7000-8000-000000000001\", ",
            "importer: \"nara.baozi\", settings: ())",
        ))
        .unwrap()
    }

    fn read(bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportReport, ImportError> {
        read_with_settings(bytes, ctx, &BaoziImportSettings::default())
    }

    #[test]
    fn byte_only_import_keeps_the_logical_source_path() {
        let meta = model_meta();
        let path = AssetSourcePath::new("models/triangle.obj").unwrap();
        let context = ImportContext::new(&meta, "test").with_source_path(&path);
        let report = read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", &context).unwrap();
        assert_eq!(
            report.loaded_assets().next().unwrap().as_str(),
            path.as_str()
        );
        assert_eq!(report.scene.meshes.len(), 1);
    }

    #[test]
    fn invalid_gltf_reports_the_offending_accessor_and_preserves_the_typed_failure() {
        let meta = model_meta();
        let path = AssetSourcePath::new("models/invalid.gltf").unwrap();
        let context = ImportContext::new(&meta, "test").with_source_path(&path);
        let bytes = br#"{
            "asset": {"version": "2.0"},
            "accessors": [{"componentType": 5126, "count": 3, "type": "VEC3"}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "nodes": [{"mesh": 0}]
        }"#;
        let error = read(bytes, &context).unwrap_err();
        let message = error.to_string();
        for text in [
            "import.invalid_data",
            "models/invalid.gltf",
            "POSITION accessor 0 is missing min/max",
        ] {
            assert!(message.contains(text), "{message}");
        }
        let read_error = error
            .source()
            .and_then(Error::source)
            .and_then(|source| source.downcast_ref::<baozi::ImportError>())
            .unwrap();
        assert!(matches!(
            read_error.kind(),
            baozi::ImportErrorKind::InvalidData { .. }
        ));
    }
}
