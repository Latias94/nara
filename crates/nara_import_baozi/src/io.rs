use std::fmt;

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

pub(super) fn read(bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportReport, ImportError> {
    let (bytes, displacements) = super::gltf_displacement::project(bytes)?;
    let dependencies = ctx.dependency_io();
    let importer = Importer::default()
        .with_mode(ImportMode::Strict)
        .with_limits(
            ImportLimits::default()
                .with_max_file_bytes(ImportDependencyIo::MAX_FILE_BYTES as u64)
                .with_max_depth(1_024),
        )
        .with_option(
            GltfOptions::default()
                .with_tangents_without_normals(GltfTangentsWithoutNormals::Ignore)
                .with_extension(super::gltf_displacement::Extension(
                    "KHR_materials_displacement",
                ))
                .with_extension(super::gltf_displacement::Extension(
                    "EXT_materials_displacement",
                )),
        )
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
    let mut report = if let Some(dependencies) = dependencies {
        let entry = AssetPath::new(dependencies.entry_path()).map_err(ImportError::adapter)?;
        let authority = ProjectIo {
            entry: entry.clone(),
            primary: bytes.as_ref().into(),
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
        {
            authority.dependencies.invalidate_observations();
        }
        report
    } else {
        let path = ctx.source_path().map_or("model", AssetSourcePath::as_str);
        importer.read_bytes(path, &bytes).map_err(read_error)?
    };
    if report.format.id == "gltf" {
        super::gltf_displacement::restore(&mut report.scene, &displacements)?;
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

struct ProjectIo {
    entry: AssetPath,
    primary: SharedBytes,
    dependencies: ImportDependencyIo,
}

impl AssetIo for ProjectIo {
    fn open(&self, path: &AssetPath) -> Result<AssetHandle, IoError> {
        if path == &self.entry {
            return Ok(AssetHandle::Bytes(self.primary.clone()));
        }
        // Baozi can reuse these immutable bytes across reads. Nara fingerprints the same
        // complete payload before handing it off, including data the decoder never visits.
        let bytes = self
            .dependencies
            .read_path(path.as_str(), ImportDependencyIo::MAX_FILE_BYTES)?;
        Ok(AssetHandle::Bytes(bytes.into()))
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
