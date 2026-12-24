//! Project-scoped Fret Cook and development importers.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    sync::{Arc, LazyLock},
};

use fret_compiler::{
    CompileOptions, CompileOutput, PackageFs, Severity, compile_package_with_contracts,
};
use fret_data::asset::AssetUri;
use fret_data::atlas::ResourceMap;
use fret_data::{UiBlueprint, runtime::FretBundle};
use fret_render::Rect;
use fret_syntax::{
    BuiltinDirective,
    ast::{self, AstNode},
    decode_string_literal,
};
use nara_asset::{
    AssetImporter, AssetProductRef, AssetSourcePath, FRET_ATLAS_EXTENSIONS, FRET_ATLAS_IMPORTER,
    FRET_DOCUMENT_EXTENSIONS, FRET_DOCUMENT_IMPORTER, FRET_SHADER_IMPORTER, ImportContext,
    ImportDependencyIo, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
    SuffixClassification, classify_authoring_filename, classify_authoring_suffix,
    fret::{
        FretAssetLink, FretAtlasAsset, FretAtlasPage, FretAtlasSprite, FretDocumentAsset,
        FretHostBindings, MAX_FRET_DOCUMENT_BYTES, MAX_FRET_DOCUMENT_FILES, MAX_FRET_PRODUCT_BYTES,
    },
    image::ImageExtent,
};

const PROJECT_ROOT: &str = "project";
const MANIFEST_PATH: &str = "project/fret.toml";

/// Severity of an authored Fret compiler diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FretDiagnosticSeverity {
    Error,
    Warning,
}

/// One structured diagnostic emitted while checking or compiling a `.fret` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FretDiagnosticEntry {
    pub path: String,
    pub code: String,
    pub severity: FretDiagnosticSeverity,
    pub message: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub end_line: Option<usize>,
    pub end_column: Option<usize>,
    pub suggestion: Option<String>,
}

/// Carries all Fret compiler diagnostics collected in one pass instead of truncating at error #1.
#[derive(Debug)]
pub struct FretCompileDiagnosticsError {
    pub diagnostics: Vec<FretDiagnosticEntry>,
    pub read_source: Option<io::Error>,
}

impl std::fmt::Display for FretCompileDiagnosticsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(first) = self
            .diagnostics
            .iter()
            .find(|entry| entry.severity == FretDiagnosticSeverity::Error)
            .or_else(|| self.diagnostics.first())
        {
            write!(f, "{}: {}: {}", first.path, first.code, first.message)?;
            let extra_errors = self
                .diagnostics
                .iter()
                .filter(|entry| entry.severity == FretDiagnosticSeverity::Error)
                .count()
                .saturating_sub(1);
            if extra_errors > 0 {
                write!(f, " (+{extra_errors} more Fret error(s))")?;
            }
            Ok(())
        } else {
            f.write_str("Fret compilation failed")
        }
    }
}

impl std::error::Error for FretCompileDiagnosticsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.read_source
            .as_ref()
            .map(|error| error as &(dyn std::error::Error + 'static))
    }
}

fn byte_offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn convert_fret_diagnostics(
    compiled: &CompileOutput,
    source_lookup: impl Fn(&str) -> Option<String>,
) -> Vec<FretDiagnosticEntry> {
    compiled
        .diagnostics
        .iter()
        .map(|diag| {
            let severity = match diag.severity {
                Severity::Error => FretDiagnosticSeverity::Error,
                _ => FretDiagnosticSeverity::Warning,
            };
            let normalized_path = diag
                .path
                .strip_prefix("project/src/")
                .or_else(|| diag.path.strip_prefix("project/"))
                .or_else(|| diag.path.strip_prefix("src/"))
                .unwrap_or(diag.path.as_str())
                .to_owned();
            let (line, column, end_line, end_column) = match (
                diag.span,
                source_lookup(&diag.path).or_else(|| source_lookup(&normalized_path)),
            ) {
                (Some((start, end)), Some(text)) => {
                    let (sl, sc) = byte_offset_to_line_col(&text, start as usize);
                    let (el, ec) = byte_offset_to_line_col(&text, end as usize);
                    (Some(sl), Some(sc), Some(el), Some(ec))
                }
                _ => (None, None, None, None),
            };
            FretDiagnosticEntry {
                path: normalized_path,
                code: diag.code.clone(),
                severity,
                message: diag.message.clone(),
                line,
                column,
                end_line,
                end_column,
                suggestion: diag.suggestion.clone(),
            }
        })
        .collect()
}

/// Runs a single-pass check of standalone `.fret` source bytes and returns ALL errors and warnings.
pub fn check_fret_source(entry_path: &str, source: &str) -> Vec<FretDiagnosticEntry> {
    let (diagnostics, _) = check_fret_project_source(entry_path, source.as_bytes(), |_| Ok(None));
    diagnostics
}

/// Runs a single-pass read-only check of a `.fret` document inside a project directory,
/// resolving sibling `.fret` imports and `.atlas.json` sprite extents identically to Cook's
/// `ProjectPackage` while returning ALL diagnostics with exact per-file paths and spans.
pub fn check_fret_project_source<F>(
    entry_path: &str,
    bytes: &[u8],
    read_project_file: F,
) -> (Vec<FretDiagnosticEntry>, Option<io::Error>)
where
    F: Fn(&str) -> io::Result<Option<Vec<u8>>>,
{
    let ((), diagnostics, read_error) =
        compile_project(entry_path, Some(bytes), read_project_file, |_, _, _, _| ());
    (diagnostics, read_error)
}

/// Loads the entry and its dependencies through the same project-relative resolver as checking.
pub fn compile_fret_project_blueprint<F>(
    entry_path: &str,
    read_file: F,
) -> Result<UiBlueprint, FretCompileDiagnosticsError>
where
    F: Fn(&str) -> io::Result<Option<Vec<u8>>>,
{
    let (blueprint, diagnostics, read_source) =
        compile_project(entry_path, None, read_file, |pkg, compiled, _, _| {
            let Some(bytes) = compiled.fretb.as_deref() else {
                return Ok(None);
            };
            let bundle =
                FretBundle::from_fretb(bytes, &Default::default()).map_err(io::Error::other)?;
            package_blueprint(pkg, entry_path, compiled, &bundle)
                .map(Some)
                .map_err(io::Error::other)
        });
    if read_source.is_none()
        && !diagnostics
            .iter()
            .any(|d| d.severity == FretDiagnosticSeverity::Error)
        && let Ok(Some(blueprint)) = blueprint
    {
        return Ok(blueprint);
    }
    Err(FretCompileDiagnosticsError {
        diagnostics,
        read_source: read_source.or_else(|| blueprint.err()),
    })
}

#[cfg(feature = "runtime")]
mod preview;
#[cfg(feature = "runtime")]
pub use preview::compile_fret_project_for_preview;

type PackageFiles = BTreeMap<AssetSourcePath, Arc<[u8]>>;

fn compile_project<F, T>(
    entry_path: &str,
    bytes: Option<&[u8]>,
    read_project_file: F,
    finish: impl FnOnce(
        &dyn PackageFs,
        &CompileOutput,
        &RefCell<PackageFiles>,
        &BTreeMap<String, String>,
    ) -> T,
) -> (T, Vec<FretDiagnosticEntry>, Option<io::Error>)
where
    F: Fn(&str) -> io::Result<Option<Vec<u8>>>,
{
    struct CheckProjectPackage<F> {
        manifest: String,
        files: RefCell<BTreeMap<AssetSourcePath, Arc<[u8]>>>,
        read_error: RefCell<Option<io::Error>>,
        read_project_file: F,
        atlas_paths: RefCell<BTreeMap<String, String>>,
    }
    impl<F: Fn(&str) -> io::Result<Option<Vec<u8>>>> PackageFs for CheckProjectPackage<F> {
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
            let project_path = if is_document(path) {
                path.strip_prefix("project/src/")
            } else {
                path.strip_prefix("project/")
            };
            let key = AssetSourcePath::new(project_path.unwrap_or(path)).ok()?;
            let mut files = self.files.borrow_mut();
            if let Some(existing) = files.get(&key) {
                return Some(existing.to_vec());
            }
            if files.len() >= MAX_FRET_DOCUMENT_FILES {
                return None;
            }
            let loaded = if let Some(rel) = project_path {
                if rel.starts_with("@fret_ui/") || rel.ends_with("fret.lock") {
                    return None;
                }
                match (self.read_project_file)(rel) {
                    Ok(Some(mut raw)) => {
                        if is_document(rel) && raw.contains(&b'\r') {
                            raw = String::from_utf8_lossy(&raw)
                                .replace("\r\n", "\n")
                                .into_bytes();
                        }
                        raw
                    }
                    Ok(None) => return None,
                    Err(error) => {
                        if error.kind() != io::ErrorKind::NotFound {
                            self.read_error.borrow_mut().replace(error);
                        }
                        return None;
                    }
                }
            } else {
                let index = crate::kit::FILES
                    .binary_search_by_key(&path, |(name, _)| *name)
                    .ok()?;
                crate::kit::FILES[index].1.to_vec()
            };
            if loaded.len() + files.values().map(|file| file.len()).sum::<usize>()
                > MAX_FRET_PRODUCT_BYTES
            {
                return None;
            }
            files.insert(key, Arc::from(loaded.as_slice()));
            Some(loaded)
        }
        fn asset_image_extent(&self, path: &str) -> Option<(u32, u32)> {
            let uri = path.strip_prefix("project/")?;
            let mut candidates = atlas_uris(uri).peekable();
            while let Some((descriptor, sprite)) = candidates.next() {
                let json = match (self.read_project_file)(descriptor) {
                    Ok(Some(json)) => json,
                    Ok(None) if candidates.peek().is_some() => continue,
                    Ok(None) => return None,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            && candidates.peek().is_some() =>
                    {
                        continue;
                    }
                    Err(error) => {
                        if error.kind() != io::ErrorKind::NotFound {
                            self.read_error.borrow_mut().replace(error);
                        }
                        return None;
                    }
                };
                if let Ok(extent) = atlas_sprite_extent(descriptor, sprite, &json) {
                    self.atlas_paths
                        .borrow_mut()
                        .insert(uri.into(), descriptor.into());
                    return Some(extent);
                }
            }
            None
        }
    }

    let normalized_entry = AssetSourcePath::new(entry_path)
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|_| entry_path.replace('\\', "/"));
    let mut initial = BTreeMap::new();
    if let Some(bytes) = bytes
        && let Ok(key) = AssetSourcePath::new(&normalized_entry)
    {
        let bytes: Arc<[u8]> = if bytes.contains(&b'\r') {
            String::from_utf8_lossy(bytes)
                .replace("\r\n", "\n")
                .into_bytes()
                .into()
        } else {
            bytes.into()
        };
        initial.insert(key, bytes);
    }
    let pkg = CheckProjectPackage {
        manifest: project_manifest(&normalized_entry),
        files: RefCell::new(initial),
        atlas_paths: RefCell::default(),
        read_error: RefCell::new(None),
        read_project_file,
    };
    let compiled =
        compile_package_with_contracts(&pkg, PROJECT_ROOT, None, &CompileOptions::default());
    let files = pkg.files.borrow();
    let diagnostics = convert_fret_diagnostics(&compiled, |path| {
        let candidate = path
            .strip_prefix("project/src/")
            .or_else(|| path.strip_prefix("src/"))
            .unwrap_or(path);
        let key = AssetSourcePath::new(candidate).ok()?;
        let raw = files.get(&key)?;
        std::str::from_utf8(raw).ok().map(str::to_owned)
    });
    drop(files);
    (
        finish(&pkg, &compiled, &pkg.files, &pkg.atlas_paths.borrow()),
        diagnostics,
        pkg.read_error.into_inner(),
    )
}

fn is_document(path: &str) -> bool {
    matches!(
        classify_authoring_filename(path),
        Some(SuffixClassification::Importer {
            importer: FRET_DOCUMENT_IMPORTER,
            ..
        })
    )
}

fn project_manifest(entry: &str) -> String {
    let entry = format!("src/{entry}");
    format!(
        "[package]\nname = 'nara_ui'\nversion = '1.0.0'\nrole = 'app'\nentry = {entry:?}\n\
         [dependencies]\n\"@fret_ui/app\" = {{ path = '../@fret_ui/app' }}\n\"@fret_ui/icons\" = {{ path = '../@fret_ui/icons' }}\n"
    )
}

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
            LazyLock::new(|| format!("nara.fret.v3.7dce43bf6f.{}", crate::kit::fingerprint()));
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
            manifest: project_manifest(entry.as_str()),
            files: RefCell::new(BTreeMap::from([(entry.clone(), Arc::from(bytes))])),
            atlas_paths: RefCell::default(),
            read_error: RefCell::new(None),
        };
        let compiled = compile_package_with_contracts(
            &package,
            PROJECT_ROOT,
            None,
            &CompileOptions::default(),
        );
        if compiled
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
        {
            let files = package.files.borrow();
            let diagnostics = convert_fret_diagnostics(&compiled, |path| {
                let candidate = path.strip_prefix("src/").unwrap_or(path);
                let key = AssetSourcePath::new(candidate).ok()?;
                let bytes = files.get(&key)?;
                std::str::from_utf8(bytes).ok().map(str::to_owned)
            });
            drop(files);
            return Err(ImportError::adapter(FretCompileDiagnosticsError {
                diagnostics,
                read_source: package.read_error.into_inner(),
            }));
        }
        let fretb = compiled
            .fretb
            .as_deref()
            .ok_or_else(|| ImportError::adapter("missing compiled Fret App image"))?;
        let bindings = host_bindings(&package, entry.as_str(), &compiled, fretb)?;
        let files = package.files.into_inner();
        let atlas_paths = package.atlas_paths.into_inner();
        let mut embedded = BTreeMap::new();
        for (root, paths) in &compiled.asset_paths {
            if root.starts_with("@fret_ui/") {
                for path in paths {
                    let path = AssetSourcePath::new(format!("{root}/{path}"))
                        .map_err(ImportError::adapter)?;
                    if let Some(bytes) = files.get(&path) {
                        embedded.insert(path, Arc::clone(bytes));
                    }
                }
            }
        }
        let mut resources = BTreeMap::new();
        for path in project_resources(&compiled, &atlas_paths) {
            insert_resource(&source, &mut resources, path)?;
        }
        // Fret v1 reflects @material bindings in its host bus, outside asset_paths.
        for (path, bytes) in &files {
            if !is_document(path.as_str()) {
                continue;
            }
            insert_materials(&source, &mut resources, path, bytes)?;
        }
        let asset = FretDocumentAsset::new(Arc::from(fretb), bindings, embedded, resources)
            .and_then(|asset| asset.with_internal_row_entries(compiled.internal_row_entries))
            .map_err(ImportError::adapter)?;
        crate::bundle::validate_audio_cues(&asset).map_err(ImportError::adapter)?;
        let bytes = asset.encode_cooked().map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::FretBundle,
            bytes,
            asset.dependencies().map(|(id, _)| id).collect(),
        ))
    }
}

fn package_blueprint(
    package: &dyn PackageFs,
    entry: &str,
    compiled: &CompileOutput,
    bundle: &FretBundle,
) -> Result<UiBlueprint, fret_data::BlueprintError> {
    let files = compiled
        .source_links
        .keys()
        .filter_map(|path| package.read_bytes(path).map(|bytes| (path.clone(), bytes)));
    UiBlueprint::from_package_compilation(
        files,
        [format!("{PROJECT_ROOT}/src/{entry}").as_str()],
        bundle,
        compiled,
    )
}

fn host_bindings(
    package: &dyn PackageFs,
    entry: &str,
    compiled: &CompileOutput,
    fretb: &[u8],
) -> Result<FretHostBindings, ImportError> {
    let bundle =
        FretBundle::from_fretb(fretb, &Default::default()).map_err(ImportError::adapter)?;
    let blueprint =
        package_blueprint(package, entry, compiled, &bundle).map_err(ImportError::adapter)?;
    let module = blueprint
        .compile(fret_base::CONTROL_TAGS)
        .map_err(ImportError::adapter)?;
    let manifest = module.manifest_all().map_err(ImportError::adapter)?;
    let mut actions = manifest
        .actions
        .into_iter()
        .filter(|entry| bundle.action_descriptor(&entry.name).is_some())
        .map(|entry| entry.name.to_string())
        .collect::<Vec<_>>();
    actions.sort_unstable();
    actions.dedup();
    let record_fields = compiled
        .host_types
        .nominal
        .keys()
        .filter_map(|&id| {
            let view = module.bundle_host_type(id)?;
            let (fields, _) = view.fields()?;
            Some((id, fields.iter().map(|(name, _)| name.clone()).collect()))
        })
        .collect();
    Ok(FretHostBindings {
        externs: bundle
            .externs()
            .map_err(ImportError::adapter)?
            .into_iter()
            .map(|external| external.name.to_owned())
            .collect(),
        actions,
        record_fields,
    })
}

struct ProjectPackage<'a> {
    source: &'a ImportDependencyIo,
    manifest: String,
    files: RefCell<BTreeMap<AssetSourcePath, Arc<[u8]>>>,
    atlas_paths: RefCell<BTreeMap<String, String>>,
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

    fn asset_image_extent(&self, path: &str) -> Option<(u32, u32)> {
        let uri = path.strip_prefix("project/")?;
        let mut candidates = atlas_uris(uri).peekable();
        while let Some((descriptor, sprite)) = candidates.next() {
            let json = match self.source.read_path(descriptor, MAX_FRET_DOCUMENT_BYTES) {
                Ok(json) => json,
                // A directory can have the descriptor suffix. Try the next path boundary.
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound && candidates.peek().is_some() =>
                {
                    continue;
                }
                Err(error) => {
                    self.read_error.borrow_mut().replace(error);
                    return None;
                }
            };
            match atlas_sprite_extent(descriptor, sprite, &json) {
                Ok(extent) => {
                    self.atlas_paths
                        .borrow_mut()
                        .insert(uri.to_owned(), descriptor.to_owned());
                    return Some(extent);
                }
                Err(error) => {
                    self.read_error.borrow_mut().replace(error);
                    return None;
                }
            }
        }
        None
    }
}

fn atlas_sprite_extent(descriptor: &str, sprite: &str, json: &[u8]) -> io::Result<(u32, u32)> {
    let invalid = |error: &dyn std::fmt::Display| {
        io::Error::new(io::ErrorKind::InvalidData, error.to_string())
    };
    let uri = AssetUri::new(descriptor).map_err(|error| invalid(&error))?;
    let atlas = ResourceMap::from_tex_packer(&uri, json).map_err(|error| invalid(&error))?;
    let Some(region) = atlas.sprite(sprite) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing atlas sprite '{descriptor}/{sprite}'"),
        ));
    };
    let [width, height] = region.source_size;
    Ok((width, height))
}

impl ProjectPackage<'_> {
    fn read_project(&self, path: &str) -> io::Result<Vec<u8>> {
        let limit = if is_document(path) {
            MAX_FRET_DOCUMENT_BYTES
        } else {
            MAX_FRET_PRODUCT_BYTES
        };
        self.source.read_path(path, limit)
    }
}

fn atlas_uris(path: &str) -> impl Iterator<Item = (&str, &str)> {
    path.match_indices('/').filter_map(|(boundary, _)| {
        let (descriptor, sprite) = (&path[..boundary], &path[boundary + 1..]);
        (!sprite.is_empty()
            && matches!(
                classify_authoring_filename(descriptor),
                Some(SuffixClassification::Importer {
                    importer: FRET_ATLAS_IMPORTER,
                    ..
                })
            ))
        .then_some((descriptor, sprite))
    })
}

fn insert_materials(
    io: &ImportDependencyIo,
    resources: &mut BTreeMap<AssetSourcePath, FretAssetLink>,
    path: &AssetSourcePath,
    bytes: &[u8],
) -> Result<(), ImportError> {
    visit_materials(path, bytes, |name, error| {
        let meta = io.resolve_path_with_meta(name).map_err(|source| {
            error(&format!(
                "'{name}' could not resolve a FretShader asset ({source})"
            ))
        })?;
        if meta.importer() != FRET_SHADER_IMPORTER {
            return Err(error(&format!(
                "'{name}' requires importer '{FRET_SHADER_IMPORTER}', found '{}'",
                meta.importer()
            )));
        }
        let uri = AssetSourcePath::new(name).map_err(ImportError::adapter)?;
        resources.insert(
            uri,
            FretAssetLink {
                product: AssetProductRef::primary(meta.id()),
                kind: NpakEntryKind::FretShader,
            },
        );
        Ok(())
    })
}

fn visit_materials(
    path: &AssetSourcePath,
    bytes: &[u8],
    mut visit: impl FnMut(&str, &dyn Fn(&str) -> ImportError) -> Result<(), ImportError>,
) -> Result<(), ImportError> {
    let source = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
    let parsed = fret_syntax::parse(source);
    let lines = parsed.line_index();
    for directive in parsed
        .root()
        .descendants()
        .filter_map(ast::DirectiveAttachment::cast)
        .filter(|directive| directive.builtin() == Some(BuiltinDirective::Material))
    {
        let error = |message: &str| {
            let position = lines
                .utf16_position(directive.syntax().range().start)
                .expect("directive starts on a character boundary");
            let (line, column) = (position.line + 1, position.column + 1);
            ImportError::adapter(format!("{path}:{line}:{column}: @material {message}"))
        };
        let payload = directive
            .payload()
            .ok_or_else(|| error("requires a literal shader path"))?;
        let mut args = payload.arguments();
        let name = args
            .next()
            .and_then(|arg| arg.value())
            .and_then(|expression| ast::LiteralExpr::cast(expression.syntax().clone()))
            .and_then(|literal| literal.value())
            .and_then(|literal| decode_string_literal(literal.text()))
            .ok_or_else(|| error("requires a literal shader path"))?;
        if args.any(|arg| !matches!(arg.value(), Some(ast::Expr::Record(record)) if record.items().next().is_none())) {
            return Err(error(&format!("'{name}' has parameters, which Cook does not support")));
        }
        if !matches!(referenced_kind(&name), Ok(Some(NpakEntryKind::FretShader))) {
            return Err(error(&format!(
                "'{name}' must name a .ui.wgsl or .ui.wesl shader"
            )));
        }
        visit(&name, &error)?;
    }
    Ok(())
}

/// Atlas sprite URIs link to the descriptor, which in turn owns the page links.
fn project_resources<'a>(
    compiled: &'a CompileOutput,
    atlases: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = &'a str> {
    compiled
        .asset_paths
        .get(PROJECT_ROOT)
        .into_iter()
        .flatten()
        .map(|uri| atlases.get(uri).unwrap_or(uri).as_str())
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
        let atlas = build_atlas(source.entry_path(), bytes, |page| {
            project_product(&source, page)
        })?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::FretAtlas,
            atlas.encode_cooked().map_err(ImportError::adapter)?,
            atlas.dependencies().map(|(id, _)| id).collect(),
        ))
    }
}

fn build_atlas(
    path: &str,
    bytes: &[u8],
    mut load_page: impl FnMut(&str) -> Result<AssetProductRef, ImportError>,
) -> Result<FretAtlasAsset, ImportError> {
    let uri = AssetUri::new(path).map_err(ImportError::adapter)?;
    let map = ResourceMap::from_tex_packer(&uri, bytes).map_err(ImportError::adapter)?;
    let pages = map
        .pages()
        .iter()
        .map(|page| {
            let [width, height] = page.size;
            Ok(FretAtlasPage {
                image: load_page(page.image.as_str())?,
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
    Ok(atlas)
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

#[cfg(test)]
#[path = "../tests/unit/authoring.rs"]
mod tests;
