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

pub(super) struct ReadOutcome {
    pub(super) report: ImportReport,
    pub(super) vrm_lenient_fallback: Option<String>,
}

pub(super) fn read_with_settings(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    settings: &BaoziImportSettings,
) -> Result<ReadOutcome, ImportError> {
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
    let mut json = projection.json.take();
    let input_limit = json
        .as_ref()
        .map_or(source_limit, |json| source_limit.max(json.len()));
    let has_dependencies = dependencies.is_some();
    let authority = if has_dependencies || projection.bin.is_some() {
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
        Some(ProjectIo {
            entry: entry.clone(),
            primary: json.take().map_or_else(|| bytes.into(), SharedBytes::from),
            bin,
            dependencies,
        })
    } else {
        None
    };
    let shared_json = json.map(SharedBytes::from);

    let attempt = |mode: ImportMode| -> Result<ImportReport, baozi::ImportError> {
        let importer = build_importer(mode, input_limit, has_dependencies);
        if let Some(authority) = &authority {
            importer.read_asset(authority, &entry)
        } else if let Some(shared) = &shared_json {
            importer.read_shared_bytes(entry.as_str(), shared.clone())
        } else {
            importer.read_bytes(entry.as_str(), bytes)
        }
    };

    let (mut report, vrm_lenient_fallback) = match attempt(ImportMode::Strict) {
        Ok(report) => (report, None),
        Err(strict_error)
            if is_vrm_path(entry.as_str())
                && matches!(
                    strict_error.kind(),
                    baozi::ImportErrorKind::InvalidData { .. }
                ) =>
        {
            let strict_message = BaoziReadError {
                source: strict_error,
            }
            .to_string();
            let report = attempt(ImportMode::Lenient).map_err(read_error)?;
            (report, Some(strict_message))
        }
        Err(error) => return Err(read_error(error)),
    };

    if let Some(authority) = &authority
        && report
            .missing_assets()
            .chain(report.failed_assets())
            .next()
            .is_some()
        && let Some(dependencies) = &authority.dependencies
    {
        dependencies.invalidate_observations();
    }

    if report.format.id == "gltf" {
        projection
            .restore(&mut report.scene)
            .map_err(|error| read_error(error.with_asset_path(entry.clone())))?;
        // External KTX2 follows the same scoped dependency reader as Baozi companions.
        if let Some(io) = ctx.dependency_io() {
            for image in &mut report.scene.images {
                use baozi::scene::ImageData;
                if let ImageData::External { uri, media_type } = &image.data
                    && media_type.as_deref() == Some("image/ktx2")
                    && !uri.starts_with("basisu:")
                {
                    let path = entry.resolve_from_file(uri).map_err(ImportError::adapter)?;
                    let bytes = io
                        .read_path(path.as_str(), source_limit)
                        .map_err(ImportError::adapter)?;
                    image.data = ImageData::Encoded {
                        bytes: bytes.into(),
                        media_type: media_type.clone(),
                        uri: Some(uri.clone()),
                    };
                }
            }
        }
    }
    Ok(ReadOutcome {
        report,
        vrm_lenient_fallback,
    })
}

fn build_importer(mode: ImportMode, input_limit: usize, has_dependencies: bool) -> Importer {
    Importer::default()
        .with_mode(mode)
        .with_limits(
            ImportLimits::default()
                .with_max_file_bytes(input_limit as u64)
                .with_max_depth(1_024),
        )
        .with_option(gltf_displacement::register(
            GltfOptions::khronos_validator()
                .with_tangents_without_normals(GltfTangentsWithoutNormals::Ignore),
        ))
        .with_option(
            ObjMaterialOptions::default()
                .with_diffuse_only_textures(true)
                .with_last_definition_wins(true)
                .with_tokenize_mtllib(true)
                .with_allow_missing_companions(has_dependencies)
                .with_allow_undefined_materials(true),
        )
        .with_option(
            PlyOptions::default()
                .with_allow_unknown_elements(true)
                .with_allow_unknown_list_properties(true),
        )
}

fn is_vrm_path(path: &str) -> bool {
    path.rsplit('.')
        .next()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("vrm"))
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
        read_with_settings(bytes, ctx, &BaoziImportSettings::default()).map(|o| o.report)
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

    fn base64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(b2 & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn khronos_validator_strict_rules_are_enforced_explicitly() {
        let meta = model_meta();
        let path = AssetSourcePath::new("models/strict.gltf").unwrap();
        let context = ImportContext::new(&meta, "test").with_source_path(&path);

        // 1. Float normal with length 0.999952434 (ClearCoatTest boundary) is accepted under
        // Khronos Validator's 0.00674 direction tolerance.
        let mut normal_buf = Vec::new();
        for position in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for value in position {
                normal_buf.extend_from_slice(&value.to_le_bytes());
            }
        }
        for _ in 0..3 {
            for value in [0.0f32, 0.0, 0.999_952_43] {
                normal_buf.extend_from_slice(&value.to_le_bytes());
            }
        }
        let normal_uri = format!(
            "data:application/octet-stream;base64,{}",
            base64_encode(&normal_buf)
        );
        let accepted_normals = format!(
            r#"{{
                "asset": {{"version": "2.0"}},
                "buffers": [{{"byteLength": {}, "uri": "{normal_uri}"}}],
                "bufferViews": [
                    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
                    {{"buffer": 0, "byteOffset": 36, "byteLength": 36}}
                ],
                "accessors": [
                    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
                    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3"}}
                ],
                "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "NORMAL": 1}}}}]}}],
                "nodes": [{{"mesh": 0}}]
            }}"#,
            normal_buf.len()
        );
        assert!(read(accepted_normals.as_bytes(), &context).is_ok());

        // 2. Raw JSON node rotation component outside [-1, 1] is rejected before f32 rounding.
        let bad_rotation = format!(
            r#"{{
                "asset": {{"version": "2.0"}},
                "buffers": [{{"byteLength": 36, "uri": "data:application/octet-stream;base64,{}"}}],
                "bufferViews": [{{"buffer": 0, "byteOffset": 0, "byteLength": 36}}],
                "accessors": [{{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}}],
                "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0}}}}]}}],
                "nodes": [{{"mesh": 0, "rotation": [0, 0, 0, -1.00000001]}}]
            }}"#,
            base64_encode(&normal_buf[..36])
        );
        assert!(read(bad_rotation.as_bytes(), &context).is_err());

        // 3. Quantized U8 WEIGHTS_0 = [64, 64, 64, 64] (encoded sum 256) is rejected.
        let mut skin_buf = normal_buf[..36].to_vec();
        for _ in 0..3 {
            skin_buf.extend_from_slice(&[0u8, 1, 2, 3]);
        }
        for _ in 0..3 {
            skin_buf.extend_from_slice(&[64u8, 64, 64, 64]);
        }
        let bad_weights = format!(
            r#"{{
                "asset": {{"version": "2.0"}},
                "buffers": [{{"byteLength": {}, "uri": "data:application/octet-stream;base64,{}"}}],
                "bufferViews": [
                    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
                    {{"buffer": 0, "byteOffset": 36, "byteLength": 12}},
                    {{"buffer": 0, "byteOffset": 48, "byteLength": 12}}
                ],
                "accessors": [
                    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
                    {{"bufferView": 1, "componentType": 5121, "count": 3, "type": "VEC4"}},
                    {{"bufferView": 2, "componentType": 5121, "count": 3, "type": "VEC4"}}
                ],
                "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "JOINTS_0": 1, "WEIGHTS_0": 2}}}}]}}],
                "skins": [{{"joints": [1, 2, 3, 4]}}],
                "nodes": [
                    {{"mesh": 0, "skin": 0}},
                    {{"name": "J0"}},
                    {{"name": "J1"}},
                    {{"name": "J2"}},
                    {{"name": "J3"}}
                ]
            }}"#,
            skin_buf.len(),
            base64_encode(&skin_buf)
        );
        assert!(read(bad_weights.as_bytes(), &context).is_err());
    }
}
