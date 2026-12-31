use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    ops::Range,
};

use crate::lowering;
use wesl::{
    Features, Resolver,
    error::{Diagnostic, ResolveError, ValidateError},
    mangler::EscapeMangler,
    pass::{self, CompilerDriver, Module, UsedItems, Visit},
    resolver::VirtualResolver,
    sourcemap::{BasicSourceMap, SourceMap, SourceMapper},
    syntax::{
        Attribute, Expression, ExpressionNode, GlobalDeclaration, ImportContent, ModulePath,
        PathOrigin, Statement, TranslationUnit, Visibility,
    },
};

use super::{MAX_SHADER_SOURCE_BYTES, wgsl};

const MAX_PROJECT_MODULES: usize = 32;

/// Hashes the named shader modules in the supplied order, normalizing CRLF.
pub fn library_fingerprint(modules: &[(&str, &str)]) -> blake3::Hash {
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
    modules: &'a [(&'a str, &'a str)],
}

impl<'a> WeslSource<'a> {
    /// `path` is the entry's portable asset-root-relative path, including `.wesl`.
    #[must_use]
    pub const fn new(path: &'a str, text: &'a str) -> Self {
        Self {
            path,
            text,
            features: &[],
            modules: &[],
        }
    }

    /// Unspecified features are disabled. Explicit settings override that default.
    #[must_use]
    pub const fn with_features(mut self, features: &'a [(&'a str, bool)]) -> Self {
        self.features = features;
        self
    }

    /// Returns the display path of the entry source.
    pub const fn path(&self) -> &str {
        self.path
    }

    /// Mounts the public modules owned by the renderer along with the shared shader library.
    #[must_use]
    pub const fn with_modules(mut self, modules: &'a [(&'a str, &'a str)]) -> Self {
        self.modules = modules;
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
    operation_offsets: Vec<usize>,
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

    /// Validates a complete assembled shader and maps diagnostics back to WESL source locations.
    pub fn validate_assembled(
        &self,
        module: &naga::Module,
        source: &str,
        hook_offset: usize,
    ) -> Result<naga::valid::ModuleInfo, String> {
        wgsl::validate_authored(module, source, |offset| self.location(offset, hook_offset))
    }

    /// Maps an assembled WGSL byte offset to its authoring source.
    pub fn location(&self, offset: usize, hook_offset: usize) -> Option<String> {
        let offset = offset.checked_sub(hook_offset)?;
        let original = self
            .mappings
            .iter()
            .find(|mapping| mapping.wgsl.contains(&offset))?;
        let source = self.source_map.source(&original.module)?;
        let path = self.source_map.display_name(&original.module)?;
        let original_offset = self
            .operation_offset(original, offset)
            .unwrap_or(original.offset);
        if !source.is_char_boundary(original_offset) {
            return None;
        }
        let start = u32::try_from(original_offset).ok()?;
        let location = naga::Span::new(start, start).location(source);
        Some(format!(
            "{path}:{}:{}",
            location.line_number, location.line_position
        ))
    }

    /// WESL's printer reformats declarations. Reparse the affected declaration on
    /// demand and match its operations in source order to the same post-condcomp AST.
    fn operation_offset(&self, original: &DeclarationLocation, offset: usize) -> Option<usize> {
        if original.operation_offsets.is_empty() {
            return None;
        }
        let declaration = self.wgsl[original.wgsl.clone()].parse().ok()?;
        let calls = operation_spans(&declaration);
        if calls.len() != original.operation_offsets.len() {
            return None;
        }
        let offset = offset - original.wgsl.start;
        calls
            .iter()
            .zip(&original.operation_offsets)
            .filter(|(span, _)| span.contains(&offset))
            .min_by_key(|(span, _)| span.len())
            .map(|(_, &offset)| offset)
    }
}

fn operation_spans(declaration: &GlobalDeclaration) -> Vec<Range<usize>> {
    fn expression_calls(expression: &ExpressionNode, spans: &mut Vec<Range<usize>>) {
        match expression.node() {
            Expression::FunctionCall(call) => {
                spans.push(expression.span().range());
                for argument in &call.arguments {
                    expression_calls(argument, spans);
                }
            }
            Expression::Parenthesized(node) => expression_calls(&node.expression, spans),
            Expression::NamedComponent(node) => expression_calls(&node.base, spans),
            Expression::Indexing(node) => {
                expression_calls(&node.base, spans);
                expression_calls(&node.index, spans);
            }
            Expression::Unary(node) => expression_calls(&node.operand, spans),
            Expression::Binary(node) => {
                expression_calls(&node.left, spans);
                expression_calls(&node.right, spans);
            }
            Expression::TypeOrIdentifier(_) | Expression::Literal(_) => {}
        }
    }

    let mut spans = Vec::new();
    for expression in Visit::<ExpressionNode>::visit(declaration) {
        expression_calls(expression, &mut spans);
    }
    lowering::visit_statements(declaration, |statement| {
        if matches!(
            statement.node(),
            Statement::FunctionCall(_) | Statement::Discard(_)
        ) {
            spans.push(statement.span().range());
        }
    });
    spans.sort_unstable_by_key(|span| span.start);
    spans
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
    #[error("invalid post-process shader ABI in '{path}'\n{message}")]
    PostProcessAbi { path: String, message: String },
}

/// Resolves a project module stem to a `.wesl` file when only one suffix is supported.
pub fn wesl_file_reader(
    mut read: impl FnMut(&str, usize) -> Result<String, String>,
) -> impl FnMut(&str, usize) -> Result<(String, String), String> {
    move |stem, limit| {
        let file = format!("{stem}.wesl");
        let text = read(&file, limit).map_err(|message| format!("{file}: {message}"))?;
        Ok((file, text))
    }
}

/// Validates a complete lowered module and preserves diagnostics from its WESL sources.
pub fn validate_lowered_wesl(lowered: &LoweredWesl) -> Result<(), WeslError> {
    let wgsl = lowered.wgsl();
    let module = lowered.parse_assembled(wgsl, 0).map_err(WeslError::Wgsl)?;
    require_entry_point(&module)?;
    lowered
        .validate_assembled(&module, wgsl, 0)
        .map_err(WeslError::Wgsl)?;
    Ok(())
}

/// Validates a complete portable WGSL artifact. Use the specialized validator for renderer ABIs.
pub fn validate_shader_wgsl(source: &str) -> Result<(), WeslError> {
    if source.len() > MAX_SHADER_SOURCE_BYTES {
        return Err(WeslError::SourceLimit);
    }
    let module = wgsl::parse(source, |_| None).map_err(WeslError::Wgsl)?;
    require_entry_point(&module)?;
    wgsl::validate_authored(&module, source, |_| None).map_err(WeslError::Wgsl)?;
    Ok(())
}

fn require_entry_point(module: &naga::Module) -> Result<(), WeslError> {
    if module.entry_points.is_empty() {
        Err(WeslError::MissingEntryPoint)
    } else {
        Ok(())
    }
}

type ReadImport<'a> = dyn FnMut(&str, usize) -> Result<(String, String), String> + 'a;

/// Lowers a shader or hook against built-in modules and a bounded project source reader.
pub fn lower(
    source: WeslSource<'_>,
    base_modules: &[(&str, &str)],
    valid_path: fn(&str) -> bool,
    mut read_import: impl FnMut(&str, usize) -> Result<(String, String), String>,
    validate_modules: bool,
) -> Result<LoweredWesl, WeslError> {
    let stem = source
        .path
        .rsplit_once('.')
        .filter(|(stem, suffix)| !stem.is_empty() && suffix.eq_ignore_ascii_case("wesl"))
        .filter(|_| valid_path(source.path))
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
    for &(path, text) in base_modules.iter().chain(source.modules) {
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
        read_import: RefCell::new(&mut read_import),
        valid_path,
        display_names: RefCell::new(HashMap::new()),
    };
    let mut features = Features::default();
    for &(name, enabled) in source.features {
        features.set(name, enabled);
    }
    let mut compiler = ProjectCompiler {
        resolver: SourceMapper::new(root.clone(), &resolver, &EscapeMangler),
        features,
        validate_modules,
    };
    let lowered = compiler.compile();
    let source_map = compiler.resolver.finish();
    let lowered = lowered.map_err(|error| {
        let diagnostic = error.diagnostic().with_sourcemap(&source_map);
        WeslError::Lowering {
            path: source.path.to_owned(),
            message: wgsl::bounded_diagnostic(diagnostic.colored(false).to_string()),
        }
    })?;
    let mut operation_offsets: HashMap<_, _> = lowered
        .syntax
        .global_declarations
        .iter()
        .filter_map(|declaration| {
            let GlobalDeclaration::Function(function) = declaration.node() else {
                return None;
            };
            let offsets = operation_spans(declaration)
                .into_iter()
                .map(|span| span.start)
                .collect();
            Some((function.ident.name().clone(), offsets))
        })
        .collect();
    let mut mappings = Vec::new();
    let wgsl = lowering::emit(&lowered.syntax, |ident, offset, wgsl| {
        if let Some(ident) = ident {
            let name = ident.name();
            let module = source_map.item(&name).map_or(&root, |entry| &entry.path);
            mappings.push(DeclarationLocation {
                wgsl,
                module: module.clone(),
                offset,
                operation_offsets: operation_offsets.remove(name.as_str()).unwrap_or_default(),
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

struct ProjectCompiler<'a> {
    resolver: SourceMapper<'a>,
    features: Features,
    validate_modules: bool,
}

impl CompilerDriver for ProjectCompiler<'_> {
    fn main_path(&self) -> &ModulePath {
        &self.resolver.main_path
    }

    fn load_module(&mut self, path: &ModulePath) -> Result<TranslationUnit, wesl::Error> {
        let annotate = |diagnostic: Diagnostic| -> wesl::Error {
            diagnostic
                .with_module_path(path.clone(), self.resolver.display_name(path))
                .into()
        };
        let mut module = pass::load_module(path, &self.resolver)?;
        if path.origin == PathOrigin::Absolute {
            check_project_imports(&mut module).map_err(annotate)?;
        }
        pass::condcomp(&mut module, &self.features)
            .map_err(|error| annotate(error.diagnostic()))?;
        check_duplicate_declarations(&module).map_err(annotate)?;
        pass::retarget_idents(&mut module);
        if self.validate_modules {
            pass::validate_wesl(&module).map_err(annotate)?;
        }
        Ok(module)
    }

    fn module_usage_analysis(
        &self,
        module: &Module,
        already_used: &mut UsedItems,
        to_analyze: &mut UsedItems,
    ) -> Result<(), wesl::Error> {
        pass::module_usage_analysis(module, already_used, to_analyze, false)?;
        for declaration in &module.syntax.global_declarations {
            if let Some(ident) = lowering::declaration_ident(declaration) {
                self.usage_analysis(
                    module,
                    &ident.name(),
                    Visibility::Private,
                    already_used,
                    to_analyze,
                )?;
            }
        }
        Ok(())
    }

    fn link(
        &self,
        modules: &mut Vec<Module>,
        used_items: &UsedItems,
    ) -> Result<TranslationUnit, wesl::Error> {
        pass::retarget_modules(modules, used_items, &self.resolver);
        for module in modules.iter_mut() {
            if &module.path != self.main_path() {
                pass::mangle(&mut module.syntax, &module.path, &self.resolver);
            }
        }
        let unit = pass::link(modules, None);
        if self.validate_modules {
            pass::validate_wgsl(&unit)?;
        }
        Ok(unit)
    }
}

struct ProjectResolver<'source, 'reader> {
    embedded: VirtualResolver<'source>,
    root: &'source ModulePath,
    root_path: &'source str,
    remaining: Cell<(usize, usize)>,
    read_import: RefCell<&'reader mut ReadImport<'reader>>,
    valid_path: fn(&str) -> bool,
    display_names: RefCell<HashMap<ModulePath, String>>,
}

impl Resolver for ProjectResolver<'_, '_> {
    fn resolve_source<'a>(&'a self, path: &ModulePath) -> Result<Cow<'a, str>, ResolveError> {
        if path == self.root {
            return self.embedded.resolve_source(path);
        }
        if matches!(&path.origin, PathOrigin::Package(_)) {
            return self.embedded.resolve_source(path).map_err(|_| {
                ResolveError::ModuleNotFound(path.clone(), "not a public Nara shader helper".into())
            });
        }
        let error = |reason| ResolveError::ModuleNotFound(path.clone(), reason);
        let stem = project_module_stem(path, self.valid_path)
            .ok_or_else(|| error("expected a project or nara module".into()))?;
        let (modules, bytes) = self.remaining.get();
        if modules == 0 || bytes == 0 {
            return Err(error(
                "WESL project module or source byte limit reached".into(),
            ));
        }
        let (display_name, source) =
            (self.read_import.borrow_mut())(&stem, bytes).map_err(error)?;
        let bytes = bytes
            .checked_sub(source.len())
            .ok_or_else(|| error("WESL project sources exceed 1 MiB".into()))?;
        self.remaining.set((modules - 1, bytes));
        self.display_names
            .borrow_mut()
            .insert(path.clone(), display_name);
        Ok(Cow::Owned(source))
    }

    fn display_name(&self, path: &ModulePath) -> Option<String> {
        if path == self.root {
            Some(self.root_path.to_owned())
        } else if let Some(name) = self.display_names.borrow().get(path) {
            Some(name.clone())
        } else {
            project_module_stem(path, self.valid_path)
                .map(|stem| format!("{stem}.wesl"))
                .or_else(|| Some(format!("{path}.wesl")))
        }
    }
}

fn check_duplicate_declarations(module: &TranslationUnit) -> Result<(), Diagnostic> {
    fn check_import_content(
        content: &ImportContent,
        seen: &mut HashSet<String>,
    ) -> Result<(), String> {
        match content {
            ImportContent::Item(item) => {
                let name = item
                    .rename
                    .as_ref()
                    .unwrap_or(&item.ident)
                    .name()
                    .to_string();
                if !seen.insert(name.clone()) {
                    return Err(name);
                }
            }
            ImportContent::Collection(items) => {
                for item in items {
                    check_import_content(&item.content, seen)?;
                }
            }
        }
        Ok(())
    }

    let duplicate = |name: String| {
        Diagnostic::from(wesl::Error::ValidateError(ValidateError::Duplicate(
            name.clone(),
        )))
        .with_declaration(name)
    };
    let mut seen = HashSet::new();
    for import in &module.imports {
        if let Err(name) = check_import_content(&import.content, &mut seen) {
            return Err(duplicate(name));
        }
    }
    for declaration in &module.global_declarations {
        if let Some(id) = lowering::declaration_ident(declaration) {
            let name = id.name().to_string();
            if !seen.insert(name.clone()) {
                return Err(duplicate(name).with_span(declaration.span()));
            }
        }
    }
    Ok(())
}

fn check_project_imports(module: &mut TranslationUnit) -> Result<(), Diagnostic> {
    for import in &mut module.imports {
        if let Some(attribute) = import.attributes.iter().find(|attribute| {
            matches!(attribute.node(), Attribute::Custom(custom) if custom.name == "publish")
        }) {
            return Err(Diagnostic::from(wesl::Error::Custom(
                "`@publish import` is not supported in project shaders".into(),
            ))
            .with_span(attribute.span()));
        }
        if import.visibility == Visibility::Public {
            return Err(Diagnostic::from(wesl::Error::Custom(
                "`public import` is not supported in project shaders".into(),
            )));
        }
        import.visibility = Visibility::Private;
    }
    Ok(())
}

fn project_module_stem(path: &ModulePath, valid_path: fn(&str) -> bool) -> Option<String> {
    if path.origin != PathOrigin::Absolute || path.components.is_empty() {
        return None;
    }
    let stem = path.components.join("/");
    valid_path(&stem).then_some(stem)
}

#[cfg(test)]
#[path = "../tests/unit/wesl.rs"]
mod tests;
