//! Project-scoped Fret Cook and development importers.

use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, LazyLock},
};

use fret_data::asset::{
    AssetBytes, AssetProvider, AssetStatus, AssetUri, LoadOutcome, PackageRoots, load_blueprint,
};
use fret_data::atlas::ResourceMap;
use fret_render::Rect;
use nara_asset::{
    AssetImporter, AssetProductRef, AssetSourcePath, FRET_ATLAS_EXTENSIONS, FRET_ATLAS_IMPORTER,
    FRET_DOCUMENT_EXTENSIONS, FRET_DOCUMENT_IMPORTER, ImportContext, ImportDependencyIo,
    ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind, SuffixClassification,
    classify_authoring_suffix,
    fret::{
        FretAssetLink, FretAtlasAsset, FretAtlasPage, FretAtlasSprite, FretDocumentAsset,
        MAX_FRET_DOCUMENT_BYTES, MAX_FRET_DOCUMENT_FILES, MAX_FRET_PRODUCT_BYTES,
    },
    image::ImageExtent,
};

mod shader;
pub use shader::validate_fret_shader;

/// Registers `.fret`, `.atlas.json`, `.ui.wgsl`, and `.ui.wesl` discovery and conversion.
pub fn register_fret_importers(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    let mut staged = importers.clone();
    staged.register(DocumentImporter)?;
    staged.register(AtlasImporter)?;
    staged.register(shader::ShaderImporter)?;
    *importers = staged;
    Ok(())
}

struct DocumentImporter;

impl AssetImporter for DocumentImporter {
    fn id(&self) -> &str {
        FRET_DOCUMENT_IMPORTER
    }

    fn version(&self) -> &str {
        static VERSION: LazyLock<String> =
            LazyLock::new(|| format!("nara.fret.v3.d2d7503ca1.{}", crate::kit::fingerprint()));
        VERSION.as_str()
    }

    fn extensions(&self) -> &[&str] {
        FRET_DOCUMENT_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        MAX_FRET_DOCUMENT_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let source = context
            .dependency_io()
            .ok_or(ImportError::NoProjectSource)?;
        let entry = crate::kit::package_roots()
            .resolve(source.entry_path())
            .map_err(ImportError::adapter)?;
        let entry_path = AssetSourcePath::new(entry.as_str()).map_err(ImportError::adapter)?;
        let mut provider = SourceDocuments {
            documents: BTreeMap::from([(entry_path.clone(), Arc::from(bytes))]),
            source: &source,
            read_error: None,
        };
        let LoadOutcome::Ready(document) =
            load_blueprint(&mut provider, &entry).map_err(|diagnostic| {
                match provider.read_error.take() {
                    Some(source) => ImportError::adapter(DocumentReadError { diagnostic, source }),
                    None => ImportError::adapter(diagnostic),
                }
            })?
        else {
            return Err(ImportError::adapter(
                "Fret document dependencies are pending",
            ));
        };
        let module = document
            .compile(fret_base::CONTROL_TAGS)
            .map_err(ImportError::adapter)?;
        let manifest = module.manifest_all().map_err(ImportError::adapter)?;
        let mut resources = BTreeMap::new();
        for asset in manifest.assets {
            let uri = asset.name.as_str();
            // A sprite URI appends a portable path to its cooked atlas source path.
            let uri = uri
                .to_ascii_lowercase()
                .find(".atlas.json/")
                .map_or(uri, |end| &uri[..end + ".atlas.json".len()]);
            if provider.documents.contains_key(uri) || resources.contains_key(uri) {
                continue;
            }
            let Some(kind) = referenced_kind(uri)? else {
                continue;
            };
            let path = AssetSourcePath::new(uri).map_err(ImportError::adapter)?;
            let product = project_product(&source, uri)?;
            resources.insert(path, FretAssetLink { product, kind });
        }
        let asset = FretDocumentAsset::new(entry_path, provider.documents, resources)
            .map_err(ImportError::adapter)?;
        let bytes = asset.encode_cooked().map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::FretBundle,
            bytes,
            asset.dependencies().map(|(id, _)| id).collect(),
        ))
    }
}

struct SourceDocuments<'a> {
    source: &'a ImportDependencyIo,
    documents: BTreeMap<AssetSourcePath, Arc<[u8]>>,
    read_error: Option<io::Error>,
}

impl AssetProvider for SourceDocuments<'_> {
    fn package_roots(&self) -> &PackageRoots {
        crate::kit::package_roots()
    }

    fn fetch(&mut self, uri: &str) -> AssetStatus {
        if let Some(bytes) = self.documents.get(uri) {
            return ready(bytes);
        }
        if self.documents.len() == MAX_FRET_DOCUMENT_FILES {
            return AssetStatus::Error("too many imported Fret documents".into());
        }
        let path = match AssetSourcePath::new(uri) {
            Ok(path) => path,
            Err(error) => return AssetStatus::Error(error.to_string().into()),
        };
        let bytes: Arc<[u8]> = match crate::kit::document(uri) {
            Some(bytes) => Arc::from(bytes),
            None => match self.source.read_path(uri, MAX_FRET_DOCUMENT_BYTES) {
                Ok(bytes) => Arc::from(bytes),
                Err(error) => {
                    let status = if error.kind() == io::ErrorKind::NotFound {
                        AssetStatus::NotFound
                    } else {
                        AssetStatus::Error(error.to_string().into())
                    };
                    self.read_error = Some(error);
                    return status;
                }
            },
        };
        if bytes.len()
            + self
                .documents
                .values()
                .map(|document| document.len())
                .sum::<usize>()
            > MAX_FRET_PRODUCT_BYTES
        {
            return AssetStatus::Error("Fret documents exceed the bundle byte limit".into());
        }
        let status = ready(&bytes);
        self.documents.insert(path, bytes);
        status
    }

    fn revision(&self, uri: &str) -> Option<u64> {
        self.documents.contains_key(uri).then_some(1)
    }
}

fn ready(bytes: &Arc<[u8]>) -> AssetStatus {
    AssetStatus::Ready {
        bytes: AssetBytes::Shared(Arc::clone(bytes)),
        rev: 1,
    }
}

fn referenced_kind(uri: &str) -> Result<Option<NpakEntryKind>, ImportError> {
    if !uri.rsplit('/').next().unwrap_or(uri).contains('.') {
        return Ok(None);
    }
    let path = AssetSourcePath::new(uri).map_err(ImportError::adapter)?;
    match classify_authoring_suffix(&path) {
        Some(SuffixClassification::Importer {
            primary_kind:
                Some(
                    kind @ (NpakEntryKind::FretAtlas
                    | NpakEntryKind::FretShader
                    | NpakEntryKind::Image
                    | NpakEntryKind::Font
                    | NpakEntryKind::Audio),
                ),
            ..
        }) => Ok(Some(kind)),
        _ => Err(ImportError::adapter(format!(
            "unsupported Fret resource '{uri}'"
        ))),
    }
}

struct AtlasImporter;

impl AssetImporter for AtlasImporter {
    fn id(&self) -> &str {
        FRET_ATLAS_IMPORTER
    }
    fn version(&self) -> &str {
        "nara.fret-atlas.v1"
    }
    fn extensions(&self) -> &[&str] {
        FRET_ATLAS_EXTENSIONS
    }
    fn source_limit(&self) -> usize {
        MAX_FRET_DOCUMENT_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let source = context
            .dependency_io()
            .ok_or(ImportError::NoProjectSource)?;
        let uri = AssetUri::new(source.entry_path()).map_err(ImportError::adapter)?;
        let map = ResourceMap::from_tex_packer(&uri, bytes).map_err(ImportError::adapter)?;
        let pages = map
            .pages()
            .iter()
            .map(|page| {
                let [width, height] = page.size;
                Ok(FretAtlasPage {
                    image: project_product(&source, page.image.as_str())?,
                    size: ImageExtent::new(width, height),
                })
            })
            .collect::<Result<Vec<_>, ImportError>>()?;
        let sprites = map
            .sprites()
            .map(|(name, sprite)| {
                if sprite.rotated || sprite.is_trimmed() {
                    return Err(ImportError::adapter(format!(
                        "Fret atlas sprite '{name}' requires an unrotated, untrimmed frame"
                    )));
                }
                let [width, height] = sprite.source_size;
                let placement = map
                    .placement(name, Rect::new(0.0, 0.0, width as f32, height as f32))
                    .ok_or_else(|| {
                        ImportError::adapter(format!("missing Fret atlas sprite '{name}'"))
                    })?;
                let uv = placement.uv;
                Ok((
                    name.to_owned(),
                    FretAtlasSprite {
                        page: placement.page,
                        uv: [uv.u0, uv.v0, uv.u1, uv.v1],
                        nine_slice: placement
                            .nine_slice
                            .map(|insets| [insets.left, insets.right, insets.top, insets.bottom]),
                    },
                ))
            })
            .collect::<Result<_, ImportError>>()?;
        let atlas = FretAtlasAsset::new(pages, sprites).map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::FretAtlas,
            atlas.encode_cooked().map_err(ImportError::adapter)?,
            atlas.dependencies().map(|(id, _)| id).collect(),
        ))
    }
}

fn project_product(source: &ImportDependencyIo, uri: &str) -> Result<AssetProductRef, ImportError> {
    let id = source
        .resolve_path(uri)
        .map_err(|source| ImportError::ResolveDependency {
            path: uri.to_owned(),
            source,
        })?;
    Ok(AssetProductRef::primary(id))
}

#[derive(Debug, thiserror::Error)]
#[error("{diagnostic}")]
struct DocumentReadError {
    diagnostic: fret_data::BlueprintError,
    #[source]
    source: io::Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ui_shader_suffixes_are_fret_resources() {
        for path in ["effects/pulse.ui.wgsl", "effects/pulse.UI.WESL"] {
            assert_eq!(
                referenced_kind(path).unwrap(),
                Some(NpakEntryKind::FretShader)
            );
        }
        for path in ["effects/pulse.wgsl", "effects/pulse.wesl"] {
            assert!(referenced_kind(path).is_err());
        }
    }
}
