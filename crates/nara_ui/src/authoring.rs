//! Project-scoped Fret Cook and development importers.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    sync::{Arc, LazyLock},
};

use fret_compiler::{CompileOptions, PackageFs, Severity, compile_package_with_contracts};
use fret_data::asset::AssetUri;
use fret_data::atlas::ResourceMap;
use fret_render::Rect;
use fret_syntax::{
    BuiltinDirective,
    ast::{self, AstNode},
    decode_string_literal,
};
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

use crate::bundle::{MANIFEST_PATH, PROJECT_ROOT, is_document, project_manifest};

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
            LazyLock::new(|| format!("nara.fret.v1.364cc9d56b.{}", crate::kit::fingerprint()));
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
        let entry = AssetSourcePath::new(source.entry_path()).map_err(ImportError::adapter)?;
        if entry.as_str().starts_with("@fret_ui/") {
            return Err(ImportError::adapter(
                "@fret_ui/ is reserved for Fret kit packages",
            ));
        }
        let package = ProjectPackage {
            source: &source,
            manifest: project_manifest(entry.as_str(), true),
            files: RefCell::new(BTreeMap::from([(entry.clone(), Arc::from(bytes))])),
            read_error: RefCell::new(None),
        };
        let compiled = compile_package_with_contracts(
            &package,
            PROJECT_ROOT,
            None,
            &CompileOptions::default(),
        );
        if let Some(error) = compiled
            .diagnostics
            .iter()
            .find(|d| d.severity == Severity::Error)
        {
            let diagnostic = format!("{}: {}: {}", error.path, error.code, error.message);
            return Err(match package.read_error.into_inner() {
                Some(source) => ImportError::adapter(DocumentReadError { diagnostic, source }),
                None => ImportError::adapter(diagnostic),
            });
        }
        let files = package.files.into_inner();
        let mut resources = BTreeMap::new();
        let project_assets = compiled.asset_paths.get(PROJECT_ROOT).into_iter().flatten();
        for path in project_assets.map(String::as_str) {
            insert_resource(
                &source,
                &mut resources,
                atlas_uri(path).map_or(path, |(atlas, _)| atlas),
            )?;
        }
        for (path, bytes) in &files {
            if path.as_str().starts_with("@fret_ui/") || !is_document(path.as_str()) {
                continue;
            }
            for material in shader_paths(bytes)? {
                insert_resource(&source, &mut resources, &material)?;
            }
        }
        let asset =
            FretDocumentAsset::new(entry, files, resources).map_err(ImportError::adapter)?;
        let bytes = asset.encode_cooked().map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::FretBundle,
            bytes,
            asset.dependencies().map(|(id, _)| id).collect(),
        ))
    }
}

struct ProjectPackage<'a> {
    source: &'a ImportDependencyIo,
    manifest: String,
    files: RefCell<BTreeMap<AssetSourcePath, Arc<[u8]>>>,
    read_error: RefCell<Option<io::Error>>,
}

impl PackageFs for ProjectPackage<'_> {
    fn list_dir(&self, dir: &str) -> Option<Vec<String>> {
        let prefix = format!("{dir}/");
        let mut entries: Vec<_> = crate::kit::FILES
            .iter()
            .map(|(path, _)| *path)
            .chain([MANIFEST_PATH])
            .filter_map(|path| path.strip_prefix(&prefix)?.split('/').next())
            .map(str::to_owned)
            .collect();
        entries.sort_unstable();
        entries.dedup();
        (!entries.is_empty()).then_some(entries)
    }

    fn read_bytes(&self, path: &str) -> Option<Vec<u8>> {
        if path == MANIFEST_PATH {
            return Some(self.manifest.as_bytes().to_vec());
        }
        // Only source modules are placed in the package's `src/` tree. Asset references
        // and dependency tracking use the project's original asset-root paths.
        let project_path = if is_document(path) {
            path.strip_prefix("project/src/")
        } else {
            path.strip_prefix("project/")
        };
        let key = AssetSourcePath::new(project_path.unwrap_or(path)).ok()?;
        let mut files = self.files.borrow_mut();
        if let Some(bytes) = files.get(&key) {
            return Some(bytes.to_vec());
        }
        if files.len() >= MAX_FRET_DOCUMENT_FILES {
            return None;
        }
        let bytes = if let Some(path) = project_path {
            if path.starts_with("@fret_ui/") || path.ends_with("fret.lock") {
                return None;
            }
            match self.read_project(path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.read_error.borrow_mut().replace(error);
                    return None;
                }
            }
        } else {
            let index = crate::kit::FILES
                .binary_search_by_key(&path, |(name, _)| *name)
                .ok()?;
            crate::kit::FILES[index].1.to_vec()
        };
        if bytes.len() + files.values().map(|file| file.len()).sum::<usize>()
            > MAX_FRET_PRODUCT_BYTES
        {
            return None;
        }
        files.insert(key, Arc::from(bytes.as_slice()));
        Some(bytes)
    }
}

impl ProjectPackage<'_> {
    fn read_project(&self, path: &str) -> io::Result<Vec<u8>> {
        if let Some((atlas, name)) = atlas_uri(path) {
            let json = self.source.read_path(atlas, MAX_FRET_DOCUMENT_BYTES)?;
            let invalid = |error: &dyn std::fmt::Display| {
                io::Error::new(io::ErrorKind::InvalidData, error.to_string())
            };
            let uri = AssetUri::new(atlas).map_err(|error| invalid(&error))?;
            let atlas =
                ResourceMap::from_tex_packer(&uri, &json).map_err(|error| invalid(&error))?;
            let [width, height] = atlas
                .sprite(name)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("missing atlas sprite '{path}'"),
                    )
                })?
                .source_size;
            // Fret verifies dimensions and identity at link time. The runtime samples the
            // cooked atlas page and region directly, so the compiler needs only a PNG header.
            let mut descriptor = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
            descriptor.extend_from_slice(&width.to_be_bytes());
            descriptor.extend_from_slice(&height.to_be_bytes());
            descriptor.extend_from_slice(blake3::hash(&json).as_bytes());
            descriptor.extend_from_slice(path.as_bytes());
            return Ok(descriptor);
        }
        let limit = if is_document(path) {
            MAX_FRET_DOCUMENT_BYTES
        } else {
            MAX_FRET_PRODUCT_BYTES
        };
        self.source.read_path(path, limit)
    }
}

fn atlas_uri(path: &str) -> Option<(&str, &str)> {
    let end = path.to_ascii_lowercase().find(".atlas.json/")? + ".atlas.json".len();
    Some((&path[..end], &path[end + 1..]))
}

fn shader_paths(bytes: &[u8]) -> Result<Vec<String>, ImportError> {
    let source = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
    let parsed = fret_syntax::parse(source);
    parsed
        .root()
        .descendants()
        .filter_map(ast::DirectiveAttachment::cast)
        .filter(|directive| directive.builtin() == Some(BuiltinDirective::Material))
        .map(|directive| {
            directive
                .payload()
                .and_then(|payload| payload.arguments().next())
                .and_then(|arg| arg.value())
                .and_then(|expression| ast::LiteralExpr::cast(expression.syntax().clone()))
                .and_then(|literal| literal.value())
                .and_then(|literal| decode_string_literal(literal.text()))
                .ok_or_else(|| {
                    ImportError::adapter("a cooked @material requires a literal shader path")
                })
        })
        .collect()
}

fn insert_resource(
    source: &ImportDependencyIo,
    resources: &mut BTreeMap<AssetSourcePath, FretAssetLink>,
    uri: &str,
) -> Result<(), ImportError> {
    if let Some(kind) = referenced_kind(uri)? {
        let path = AssetSourcePath::new(uri).map_err(ImportError::adapter)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = resources.entry(path) {
            let product = project_product(source, uri)?;
            entry.insert(FretAssetLink { product, kind });
        }
    }
    Ok(())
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
    diagnostic: String,
    #[source]
    source: io::Error,
}

#[cfg(test)]
#[path = "../tests/unit/authoring.rs"]
mod tests;
