//! Build script support for compiling the stock shader catalog of a renderer.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    env,
    error::Error,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use naga::valid::{Capabilities, ValidationFlags, Validator};
use wesl::{
    CompileOptions, Feature, Features, ManglerKind, Resolver,
    error::ResolveError,
    pass::Visit,
    resolver::{FileResolver, VirtualResolver},
    syntax::{GlobalDeclaration, ModulePath, Statement, TranslationUnit, TypeExpression},
};

use crate::{lowering, uniformity};

/// Resolves package modules from mounted shader roots in search order.
pub struct MultiRootResolver {
    roots: Vec<(PathBuf, Option<PathBuf>, FileResolver)>,
}

impl MultiRootResolver {
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            roots: roots
                .into_iter()
                .map(|path| {
                    let canonical = fs::canonicalize(&path).ok();
                    let resolver = FileResolver::new(&path);
                    (path, canonical, resolver)
                })
                .collect(),
        }
    }
}

impl Resolver for MultiRootResolver {
    fn resolve_source<'a>(&'a self, path: &ModulePath) -> Result<Cow<'a, str>, ResolveError> {
        fs::read_to_string(self.fs_path(path)?)
            .map(Cow::Owned)
            .map_err(ResolveError::Io)
    }

    fn display_name(&self, path: &ModulePath) -> Option<String> {
        self.fs_path(path)
            .ok()
            .map(|file| file.display().to_string())
    }

    fn fs_path(&self, path: &ModulePath) -> Result<PathBuf, ResolveError> {
        for segment in &path.components {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.contains('/')
                || segment.contains('\\')
            {
                return Err(ResolveError::ModuleNotFound(
                    path.clone(),
                    format!("invalid shader module segment {segment:?}"),
                ));
            }
        }
        for (_, canonical_root, resolver) in &self.roots {
            match resolver.fs_path(path) {
                Ok(candidate) => {
                    let canonical_root = canonical_root.as_ref().ok_or_else(|| {
                        ResolveError::ModuleNotFound(
                            path.clone(),
                            "mounted shader root could not be canonicalized".into(),
                        )
                    })?;
                    let canonical_candidate =
                        fs::canonicalize(&candidate).map_err(ResolveError::Io)?;
                    if !canonical_candidate.starts_with(canonical_root) {
                        return Err(ResolveError::ModuleNotFound(
                            path.clone(),
                            format!(
                                "resolved shader path escapes mounted root: {}",
                                candidate.display()
                            ),
                        ));
                    }
                    return Ok(canonical_candidate);
                }
                Err(ResolveError::FileNotFound(..)) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(ResolveError::ModuleNotFound(
            path.clone(),
            "no matching file in the mounted shader directories".into(),
        ))
    }
}

/// Reads the shader directory published by a direct Cargo dependency through `links` metadata.
pub fn dependency_shaders_dir(metadata: &str) -> Result<PathBuf, Box<dyn Error>> {
    env::var_os(metadata)
        .map(PathBuf::from)
        .ok_or_else(|| format!("Cargo did not set {metadata}").into())
}

#[derive(Clone, Copy)]
pub enum BuiltinCapabilities {
    Default,
    Empty,
    Immediates,
}

impl BuiltinCapabilities {
    fn into_naga(self) -> Capabilities {
        match self {
            Self::Default => Capabilities::default(),
            Self::Empty => Capabilities::empty(),
            Self::Immediates => Capabilities::IMMEDIATES,
        }
    }
}

/// Additional metadata required by material bases after their default hooks are removed.
#[derive(Clone, Copy)]
pub enum HookMetadata {
    None,
    ReservedNames,
    ReservedNamesAndDefaults,
}

pub struct BuiltinShader {
    pub name: &'static str,
    pub entry: &'static str,
    pub hooks: &'static [&'static str],
    pub hook_metadata: HookMetadata,
    pub features: &'static [(&'static str, bool)],
    pub capabilities: BuiltinCapabilities,
}

impl BuiltinShader {
    pub const fn stock(name: &'static str, entry: &'static str) -> Self {
        Self {
            name,
            entry,
            hooks: &[],
            hook_metadata: HookMetadata::None,
            features: &[],
            capabilities: BuiltinCapabilities::Default,
        }
    }
}

/// Writes validated WGSL, reflected compute workgroup sizes, and a test-only catalog into `OUT_DIR`.
pub fn write_builtins<'a>(
    resolver: &MultiRootResolver,
    shaders: impl IntoIterator<Item = &'a BuiltinShader>,
) -> Result<PathBuf, Box<dyn Error>> {
    for (root, _, _) in &resolver.roots {
        println!("cargo:rerun-if-changed={}", root.display());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    let mut symbols = GeneratedSymbols::default();
    let mut sources = Vec::new();
    let mut catalog = String::from("#[cfg(test)]\npub const ALL_BUILTINS: &[(&str, &str)] = &[\n");
    let mut has_compute = false;
    for shader in shaders {
        let name = shader.name;
        let hooks = shader.hooks;
        let mut options = compiler_options();
        options.mangler = ManglerKind::None;
        // Material bases keep their documented helpers and constants for authored hooks.
        options.strip = hooks.is_empty();
        for &(feature, enabled) in shader.features {
            options.features.set(feature, enabled);
        }
        let root = format!("package::{}", shader.entry).parse()?;
        let file = resolver
            .display_name(&root)
            .unwrap_or_else(|| shader.entry.to_owned());
        let origin = format!("{name} ({file})");
        symbols.insert(
            name.into(),
            origin.clone(),
            format!("pub const {name}: &str = include_str!(\"{name}.wgsl\");"),
        )?;
        let mut compiled =
            wesl::compile(&root, &options, resolver).map_err(|error| format!("{name}: {error}"))?;
        let wgsl = lowering::emit(&compiled.syntax, |_, _, _| {});
        let module = validate_wgsl(name, &wgsl, shader.capabilities.into_naga())?;
        has_compute |= collect_workgroup_sizes(&mut symbols, name, &origin, &module)?;

        let wgsl = if hooks.is_empty() {
            wgsl
        } else {
            if !matches!(shader.hook_metadata, HookMetadata::None) {
                let reserved = material_reserved_names(&compiled.syntax, hooks);
                symbols.insert(
                    format!("{name}_RESERVED_NAMES"),
                    format!("reserved names for {origin}"),
                    format!(
                        "pub(crate) const {name}_RESERVED_NAMES: &[&str] = &{reserved:?};",
                        reserved = reserved.into_iter().collect::<Vec<_>>()
                    ),
                )?;
            }
            let defaults = strip_hooks(name, &mut compiled.syntax, hooks)?;
            if matches!(shader.hook_metadata, HookMetadata::ReservedNamesAndDefaults) {
                symbols.insert(
                    format!("{name}_DEFAULT_HOOKS"),
                    format!("default hooks for {origin}"),
                    format!(
                        "pub(crate) const {name}_DEFAULT_HOOKS: &[(&str, &str)] = &{defaults:?};"
                    ),
                )?;
            }
            lowering::emit(&compiled.syntax, |_, _, _| {})
        };
        sources.push((name, wgsl));
        writeln!(catalog, "    ({name:?}, {name}),")?;
    }
    if has_compute {
        // Renderers consuming the generated catalog only need a build dependency.
        symbols.insert(
            "dispatch".into(),
            "generated dispatch helpers".into(),
            format!(
                "#[allow(dead_code)]\npub mod dispatch {{\n{}}}",
                include_str!("dispatch.rs")
            ),
        )?;
    }
    catalog.push_str("];\n");
    symbols.insert(
        "ALL_BUILTINS".into(),
        "generated shader catalog".into(),
        catalog,
    )?;
    for (name, wgsl) in sources {
        fs::write(out.join(format!("{name}.wgsl")), wgsl)?;
    }
    fs::write(out.join("builtins.rs"), symbols.emit())?;
    Ok(out)
}

#[derive(Default)]
struct GeneratedSymbols(BTreeMap<String, (String, String)>);

impl GeneratedSymbols {
    fn insert(&mut self, name: String, origin: String, declaration: String) -> Result<(), String> {
        match self.0.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert((origin, declaration));
                Ok(())
            }
            Entry::Occupied(entry) => Err(format!(
                "generated shader symbol {} collides between {} and {origin}",
                entry.key(),
                entry.get().0,
            )),
        }
    }

    fn emit(self) -> String {
        self.0
            .into_values()
            .map(|(_, declaration)| declaration)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn collect_workgroup_sizes(
    symbols: &mut GeneratedSymbols,
    shader: &str,
    origin: &str,
    module: &naga::Module,
) -> Result<bool, Box<dyn Error>> {
    let compute = module
        .entry_points
        .iter()
        .filter(|entry| entry.stage == naga::ShaderStage::Compute);
    let has_compute = compute.clone().next().is_some();
    for entry in compute {
        if entry.workgroup_size_overrides.is_some() {
            return Err(format!(
                "{origin}: compute entry {} needs a fixed @workgroup_size for reflection",
                entry.name
            )
            .into());
        }
        let name = format!("{shader}_{}_WORKGROUP_SIZE", entry.name.to_uppercase());
        let declaration = format!(
            "#[allow(dead_code)]\npub const {name}: [u32; 3] = {:?};",
            entry.workgroup_size
        );
        symbols.insert(
            name,
            format!("compute entry {} in {origin}", entry.name),
            declaration,
        )?;
    }
    Ok(has_compute)
}

fn material_reserved_names(unit: &TranslationUnit, hooks: &[&str]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut locals = Vec::new();
    for declaration in &unit.global_declarations {
        if let Some(ident) = lowering::declaration_ident(declaration) {
            names.insert(ident.name().clone());
        }
        if let GlobalDeclaration::Function(function) = declaration.node() {
            locals.extend(
                function
                    .parameters
                    .iter()
                    .map(|parameter| parameter.ident.clone()),
            );
        }
        lowering::visit_statements(declaration, |statement| {
            if let Statement::Declaration(declaration) = statement.node() {
                locals.push(declaration.ident.clone());
            }
        });
    }
    // The linked WESL AST shares identifiers with their declarations. Collect the stock
    // references to predeclared names without reserving function parameters and locals.
    Visit::<TypeExpression>::visit_rec(unit, &mut |expression| {
        if !locals.contains(&expression.ident) {
            names.insert(expression.ident.name().clone());
        }
    });
    for &hook in hooks {
        names.remove(hook);
    }
    names
}

fn strip_hooks<'a>(
    shader: &str,
    syntax: &mut wesl::syntax::TranslationUnit,
    hooks: &[&'a str],
) -> Result<Vec<(&'a str, String)>, String> {
    let mut defaults = Vec::with_capacity(hooks.len());
    syntax.global_declarations.retain(|node| {
        if let wesl::syntax::GlobalDeclaration::Function(function) = node.node()
            && let Some(&name) = hooks.iter().find(|&&hook| *function.ident.name() == hook)
        {
            defaults.push((name, node.to_string()));
            return false;
        }
        true
    });
    defaults.sort_unstable_by_key(|(name, _)| *name);
    if defaults.len() != hooks.len() {
        return Err(format!("{shader}: expected default hooks {hooks:?}"));
    }
    Ok(defaults)
}

fn validate_wgsl(
    name: &str,
    wgsl: &str,
    capabilities: Capabilities,
) -> Result<naga::Module, Box<dyn Error>> {
    let module = naga::front::wgsl::parse_str(wgsl)
        .map_err(|error| format!("{name}: {}", error.emit_to_string(wgsl)))?;
    let info = Validator::new(ValidationFlags::all(), capabilities)
        .validate(&module)
        .map_err(|error| format!("{name}: {}", error.emit_to_string(wgsl)))?;
    uniformity::validate(&module, &info).map_err(|error| {
        let location = error.span().location(wgsl);
        format!(
            "{name}:{}:{}: {error}",
            location.line_number, location.line_position
        )
    })?;
    Ok(module)
}

fn compiler_options() -> CompileOptions {
    CompileOptions {
        strip: false,
        validate: false,
        features: Features {
            default: Feature::Error,
            ..Features::default()
        },
        ..CompileOptions::default()
    }
}

pub fn write_public_helpers(
    shaders: &Path,
    out: &Path,
    helpers: &[&str],
) -> Result<(), Box<dyn Error>> {
    // Resolve the public catalog in isolation to catch dependencies on internal stock modules.
    let mut resolver = VirtualResolver::new();
    let mut roots = Vec::with_capacity(helpers.len());
    let mut catalog = String::from("const NARA_MODULES: &[(&str, &str)] = &[\n");
    for helper in helpers {
        let name = format!("nara::{helper}");
        let file = format!("{}.wesl", helper.replace("::", "/"));
        let path: ModulePath = name.parse()?;
        resolver.add_module(
            path.clone(),
            fs::read_to_string(shaders.join(&file))?.into(),
        );
        writeln!(
            catalog,
            "    ({name:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/shaders/{file}\"))),"
        )?;
        roots.push((name, path));
    }

    let options = compiler_options();
    for (name, root) in roots {
        let compiled = wesl::compile(&root, &options, &resolver)
            .map_err(|error| format!("{name}: {error}"))?;
        let wgsl = lowering::emit(&compiled.syntax, |_, _, _| {});
        let module = validate_wgsl(&name, &wgsl, Capabilities::empty())?;
        if !module.entry_points.is_empty() {
            return Err(
                format!("{name} is a public shader helper and must have no entry points").into(),
            );
        }
        if !module.global_variables.is_empty()
            || !module.overrides.is_empty()
            || !compiled.syntax.global_directives.is_empty()
        {
            return Err(format!(
                "{name} is a public shader helper and must have no variables, overrides, or directives"
            )
            .into());
        }
    }

    catalog.push_str("];\n");
    fs::write(out.join("nara_modules.rs"), catalog)?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/workgroup_reflection.rs"]
mod tests;
