use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::Range,
    sync::LazyLock,
};

use nara_core::vfs::AssetPath;
use wesl::{
    BasicSourceMap, CompileOptions, Diagnostic, ManglerKind, ModulePath, ResolveError, Resolver,
    SourceMap, VirtualResolver, Wesl,
    syntax::{PathOrigin, TranslationUnit},
};

use super::{MAX_SHADER_SOURCE_BYTES, lowering, wgsl};

include!(concat!(env!("OUT_DIR"), "/nara_modules.rs"));

const MAX_PROJECT_MODULES: usize = 32;

/// Returns the content fingerprint of the embedded `nara::` modules for Cook cache keys.
#[must_use]
pub fn wesl_library_fingerprint() -> blake3::Hash {
    static FINGERPRINT: LazyLock<blake3::Hash> =
        LazyLock::new(|| library_fingerprint(NARA_MODULES));
    *FINGERPRINT
}

fn library_fingerprint(modules: &[(&str, &str)]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    for &(path, text) in modules {
        let text = if text.contains("\r\n") {
            Cow::Owned(text.replace("\r\n", "\n"))
        } else {
            Cow::Borrowed(text)
        };
        hash.update(path.as_bytes());
        hash.update(b"\0");
        hash.update(blake3::hash(text.as_bytes()).as_bytes());
    }
    hash.finalize()
}

/// A shader entry and its conditional translation settings.
#[derive(Clone, Copy, Debug)]
pub struct WeslSource<'a> {
    path: &'a str,
    text: &'a str,
    features: &'a [(&'a str, bool)],
}

impl<'a> WeslSource<'a> {
    /// `path` is the entry's portable asset-root-relative path, including `.wesl`.
    #[must_use]
    pub const fn new(path: &'a str, text: &'a str) -> Self {
        Self {
            path,
            text,
            features: &[],
        }
    }

    /// Unspecified features are disabled. Explicit settings override that default.
    #[must_use]
    pub const fn with_features(mut self, features: &'a [(&'a str, bool)]) -> Self {
        self.features = features;
        self
    }
}

/// WGSL emitted from an authoring source, with locations for the original declarations.
pub struct LoweredWesl {
    wgsl: String,
    mappings: Vec<DeclarationLocation>,
    source_map: BasicSourceMap,
    has_module_directives: bool,
}

struct DeclarationLocation {
    wgsl: Range<usize>,
    module: ModulePath,
    offset: usize,
}

impl LoweredWesl {
    #[must_use]
    pub fn wgsl(&self) -> &str {
        &self.wgsl
    }

    #[must_use]
    pub fn into_wgsl(self) -> String {
        self.wgsl
    }

    /// Reports directives that apply to the complete shader module.
    #[must_use]
    pub const fn has_module_directives(&self) -> bool {
        self.has_module_directives
    }

    /// Parses a complete assembled shader. `hook_offset` locates this WGSL within `source`.
    pub fn parse_assembled(
        &self,
        source: &str,
        hook_offset: usize,
    ) -> Result<naga::Module, String> {
        wgsl::parse(source, |offset| self.location(offset, hook_offset))
    }

    /// Validates a complete assembled shader and maps diagnostics back to WESL declarations.
    pub fn validate_assembled(
        &self,
        module: &naga::Module,
        source: &str,
        hook_offset: usize,
    ) -> Result<naga::valid::ModuleInfo, String> {
        wgsl::validate(module, source, |offset| self.location(offset, hook_offset))
    }

    fn location(&self, offset: usize, hook_offset: usize) -> Option<String> {
        let offset = offset.checked_sub(hook_offset)?;
        let original = self
            .mappings
            .iter()
            .find(|mapping| mapping.wgsl.contains(&offset))?;
        let source = self.source_map.get_source(&original.module)?;
        let path = self.source_map.get_display_name(&original.module)?;
        if !source.is_char_boundary(original.offset) {
            return None;
        }
        let start = u32::try_from(original.offset).ok()?;
        let location = naga::Span::new(start, start).location(source);
        Some(format!(
            "{path}:{}:{}",
            location.line_number, location.line_position
        ))
    }
}

/// A shader failed source admission, WESL translation, or Naga validation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WeslError {
    #[error("invalid WESL entry path '{0}'")]
    EntryPath(String),
    #[error("WESL shader source exceeds the 1 MiB limit")]
    SourceLimit,
    #[error("could not lower WESL entry '{path}'\n{message}")]
    Lowering { path: String, message: String },
    #[error("shader WGSL validation failed\n{0}")]
    Wgsl(String),
    #[error("a complete shader must declare at least one entry point")]
    MissingEntryPoint,
    #[cfg(feature = "material")]
    #[error("invalid post-process shader ABI in '{path}'\n{message}")]
    PostProcessAbi { path: String, message: String },
}

/// Resolves WESL imports and translates a shader or hook into WGSL.
///
/// Project modules are read through the supplied callback with a portable asset-root-relative
/// path and byte limit. Project sources cannot re-export imports with `@publish`.
/// The `nara::` namespace exposes the `core::math`, `core::color`, `pbr::brdf`, and
/// `post::fullscreen` helpers. Callers must validate the result against the complete renderer
/// interface before GPU use.
pub fn lower_wesl(
    source: WeslSource<'_>,
    mut read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<LoweredWesl, WeslError> {
    lower(source, &mut read_import, false)
}

/// Translates WESL and validates the complete, portable WGSL module with Naga.
pub fn compile_wesl(
    source: WeslSource<'_>,
    mut read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<String, WeslError> {
    let lowered = lower(source, &mut read_import, true)?;
    let wgsl = lowered.wgsl();
    let module = lowered.parse_assembled(wgsl, 0).map_err(WeslError::Wgsl)?;
    require_entry_point(&module)?;
    lowered
        .validate_assembled(&module, wgsl, 0)
        .map_err(WeslError::Wgsl)?;
    Ok(lowered.into_wgsl())
}

/// Translates a fullscreen WESL effect and validates its post-process interface.
#[cfg(feature = "material")]
pub fn compile_post_process_wesl(
    source: WeslSource<'_>,
    mut read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<String, WeslError> {
    let lowered = lower(source, &mut read_import, true)?;
    let wgsl = lowered.wgsl();
    let module = lowered.parse_assembled(wgsl, 0).map_err(WeslError::Wgsl)?;
    let info = lowered
        .validate_assembled(&module, wgsl, 0)
        .map_err(WeslError::Wgsl)?;
    super::post_process::validate_abi(&module, &info).map_err(|error| {
        WeslError::PostProcessAbi {
            path: source.path.to_owned(),
            message: error.diagnostic(wgsl, |offset| lowered.location(offset, 0)),
        }
    })?;
    Ok(lowered.into_wgsl())
}

/// Validates a complete portable WGSL artifact. Use the specialized validator for renderer ABIs.
pub fn validate_shader_wgsl(source: &str) -> Result<(), WeslError> {
    if source.len() > MAX_SHADER_SOURCE_BYTES {
        return Err(WeslError::SourceLimit);
    }
    let module = wgsl::parse(source, |_| None).map_err(WeslError::Wgsl)?;
    require_entry_point(&module)?;
    wgsl::validate(&module, source, |_| None).map_err(WeslError::Wgsl)?;
    Ok(())
}

fn require_entry_point(module: &naga::Module) -> Result<(), WeslError> {
    if module.entry_points.is_empty() {
        Err(WeslError::MissingEntryPoint)
    } else {
        Ok(())
    }
}

type ReadImport<'a> = dyn FnMut(&str, usize) -> Result<String, String> + 'a;

fn lower<'reader>(
    source: WeslSource<'_>,
    read_import: &'reader mut ReadImport<'reader>,
    validate_modules: bool,
) -> Result<LoweredWesl, WeslError> {
    let entry =
        AssetPath::new(source.path).map_err(|_| WeslError::EntryPath(source.path.to_owned()))?;
    let stem = entry
        .as_str()
        .rsplit_once('.')
        .filter(|(stem, suffix)| !stem.is_empty() && suffix.eq_ignore_ascii_case("wesl"))
        .map(|(stem, _)| stem)
        .ok_or_else(|| WeslError::EntryPath(source.path.to_owned()))?;
    let remaining_bytes = MAX_SHADER_SOURCE_BYTES
        .checked_sub(source.text.len())
        .ok_or(WeslError::SourceLimit)?;
    let root = ModulePath::new(
        PathOrigin::Absolute,
        stem.split('/').map(str::to_owned).collect(),
    );
    let mut embedded = VirtualResolver::new();
    embedded.add_module(root.clone(), Cow::Borrowed(source.text));
    for &(path, text) in NARA_MODULES {
        let path = path
            .parse::<ModulePath>()
            .map_err(|error| WeslError::Lowering {
                path: source.path.to_owned(),
                message: error.to_string(),
            })?;
        embedded.add_module(path, Cow::Borrowed(text));
    }
    let resolver = ProjectResolver {
        embedded,
        root: &root,
        root_path: source.path,
        remaining: Cell::new((MAX_PROJECT_MODULES - 1, remaining_bytes)),
        project_modules: RefCell::default(),
        read_import: RefCell::new(read_import),
    };
    let mut compiler = Wesl::new_barebones().set_custom_resolver(resolver);
    compiler
        .set_options(CompileOptions {
            validate: validate_modules,
            ..lowering::options()
        })
        .set_features(source.features.iter().copied())
        .set_mangler(ManglerKind::Escape)
        .use_sourcemap(true);
    let lowered = compiler
        .compile(&root)
        .map_err(|error| WeslError::Lowering {
            path: source.path.to_owned(),
            message: wgsl::bounded_diagnostic(error.to_string()),
        })?;
    let source_map = lowered.sourcemap.unwrap_or_default();
    let mut mappings = Vec::new();
    let wgsl = lowering::emit(&lowered.syntax, |ident, offset, wgsl| {
        if let Some(ident) = ident {
            let module = source_map
                .get_decl(&ident.name())
                .map_or(&root, |(module, _)| module);
            mappings.push(DeclarationLocation {
                wgsl,
                module: module.clone(),
                offset,
            });
        }
    });
    if wgsl.len() > MAX_SHADER_SOURCE_BYTES {
        return Err(WeslError::SourceLimit);
    }
    Ok(LoweredWesl {
        wgsl,
        mappings,
        source_map,
        has_module_directives: !lowered.syntax.global_directives.is_empty(),
    })
}

struct ProjectResolver<'source, 'reader> {
    embedded: VirtualResolver<'source>,
    root: &'source ModulePath,
    root_path: &'source str,
    remaining: Cell<(usize, usize)>,
    project_modules: RefCell<BTreeMap<String, String>>,
    read_import: RefCell<&'reader mut ReadImport<'reader>>,
}

impl Resolver for ProjectResolver<'_, '_> {
    fn resolve_source<'a>(&'a self, path: &ModulePath) -> Result<Cow<'a, str>, ResolveError> {
        if path == self.root {
            let source = self.embedded.resolve_source(path)?;
            check_project_imports(path, self.root_path, &source)?;
            return Ok(source);
        }
        if matches!(&path.origin, PathOrigin::Package(package) if package == "nara") {
            return self.embedded.resolve_source(path).map_err(|_| {
                ResolveError::ModuleNotFound(path.clone(), "not a public Nara shader helper".into())
            });
        }
        let error = |reason| ResolveError::ModuleNotFound(path.clone(), reason);
        let file = project_module_path(path)
            .ok_or_else(|| error("expected a project or nara module".into()))?;
        // WESL reopens a module when formatting a conditional translation error.
        if let Some(source) = self.project_modules.borrow().get(&file) {
            return Ok(Cow::Owned(source.clone()));
        }
        let (modules, bytes) = self.remaining.get();
        if modules == 0 || bytes == 0 {
            return Err(error(
                "WESL project module or source byte limit reached".into(),
            ));
        }
        let source = (self.read_import.borrow_mut())(&file, bytes)
            .map_err(|message| error(format!("{file}: {message}")))?;
        let bytes = bytes
            .checked_sub(source.len())
            .ok_or_else(|| error("WESL project sources exceed 1 MiB".into()))?;
        check_project_imports(path, &file, &source)?;
        self.remaining.set((modules - 1, bytes));
        self.project_modules
            .borrow_mut()
            .insert(file, source.clone());
        Ok(Cow::Owned(source))
    }

    fn display_name(&self, path: &ModulePath) -> Option<String> {
        if path == self.root {
            Some(self.root_path.to_owned())
        } else {
            project_module_path(path).or_else(|| Some(format!("{path}.wesl")))
        }
    }
}

fn check_project_imports(path: &ModulePath, file: &str, source: &str) -> Result<(), ResolveError> {
    // WESL's source-map wrapper forwards source resolution and parses the returned text itself.
    // Inspect only possible matches and let the compiler report any syntax errors as usual.
    if source.contains("publish")
        && let Ok(module) = source.parse::<TranslationUnit>()
        && let Some(attribute) = module
            .imports
            .iter()
            .flat_map(|import| &import.attributes)
            .find(|attribute| attribute.is_publish())
    {
        return Err(Diagnostic::from(wesl::Error::Custom(
            "`@publish import` is not supported in project shaders".into(),
        ))
        .with_module_path(path.clone(), Some(file.to_owned()))
        .with_source(source.to_owned())
        .with_span(attribute.span())
        .into());
    }
    Ok(())
}

fn project_module_path(path: &ModulePath) -> Option<String> {
    if path.origin != PathOrigin::Absolute || path.components.is_empty() {
        return None;
    }
    let path = format!("{}.wesl", path.components.join("/"));
    AssetPath::new(&path).ok().map(|_| path)
}

#[cfg(test)]
mod tests;
