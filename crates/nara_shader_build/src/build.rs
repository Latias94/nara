//! Build script support for compiling the stock shader catalog of a renderer.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    env,
    error::Error,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use naga::valid::{Capabilities, ModuleInfo};
use wesl::{
    CompileOptions, Feature, Features, ManglerKind, Resolver,
    error::ResolveError,
    pass::Visit,
    resolver::{FileResolver, VirtualResolver},
    syntax::{GlobalDeclaration, ModulePath, Statement, TranslationUnit, TypeExpression},
};

use crate::{
    compute, dedup, lowering,
    wgsl::{self, minify_wgsl},
};

/// Resolves package modules from mounted shader roots in search order.
#[derive(Default)]
pub struct MultiRootResolver {
    roots: Vec<ShaderRoot>,
    build_script_emitted: Cell<bool>,
    // A renderer can build multiple catalogs. Remember which inputs Cargo already knows.
    dependencies: RefCell<BTreeMap<PathBuf, bool>>,
}

struct ShaderRoot {
    declared: PathBuf,
    namespaces: Option<&'static [&'static str]>,
    mount: io::Result<(PathBuf, FileResolver)>,
}

// Keep native paths for filesystem access. Cargo and compiler diagnostics use
// the same human-readable spelling, including on Windows verbatim paths.
fn display_path(path: &Path) -> String {
    #[cfg(windows)]
    let path = nara_core::vfs::strip_verbatim_prefix(path);
    path.display().to_string()
}

impl ShaderRoot {
    fn new(declared: PathBuf, namespaces: Option<&'static [&'static str]>) -> Self {
        let mount = declared.canonicalize().map(|root| {
            let resolver = FileResolver::new(&root);
            (root, resolver)
        });
        Self {
            declared,
            namespaces,
            mount,
        }
    }

    fn participates(&self, path: &ModulePath) -> bool {
        self.namespaces.is_none_or(|names| {
            path.components
                .first()
                .is_some_and(|first| names.contains(&first.as_str()))
        })
    }

    fn resolve(&self, path: &ModulePath) -> Result<PathBuf, ResolveError> {
        let (root, resolver) = self.mount.as_ref().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ResolveError::FileNotFound(self.declared.clone(), "mounted shader root".into())
            } else {
                ResolveError::ModuleNotFound(
                    path.clone(),
                    format!(
                        "cannot resolve mounted shader root {}: {error}",
                        display_path(&self.declared)
                    ),
                )
            }
        })?;
        let candidate = resolver.fs_path(path);
        // Do not let a dangling link silently become a higher-priority input later.
        #[cfg(any(unix, windows))]
        if let Err(ResolveError::FileNotFound(file, _)) = &candidate {
            Self::check_links(root, file, path)?;
            Self::check_links(root, &file.with_extension("wgsl"), path)?;
        }
        let candidate = candidate?;
        let canonical = candidate.canonicalize().map_err(ResolveError::Io)?;
        if !nara_core::vfs::contains_path(root, &canonical) {
            return Err(ResolveError::ModuleNotFound(
                path.clone(),
                format!(
                    "resolved shader path escapes mounted root: {}",
                    display_path(&candidate)
                ),
            ));
        }
        #[cfg(any(unix, windows))]
        {
            Self::check_links(root, &candidate, path)?;
            if candidate.extension().is_some_and(|ext| ext == "wgsl") {
                Self::check_links(root, &candidate.with_extension("wesl"), path)?;
            }
        }
        Ok(canonical)
    }

    #[cfg(any(unix, windows))]
    fn check_links(root: &Path, candidate: &Path, path: &ModulePath) -> Result<(), ResolveError> {
        if let Err(error) = nara_core::vfs::reject_link_components_under(root, candidate) {
            if error.kind() != io::ErrorKind::InvalidInput {
                return Err(ResolveError::Io(error));
            }
            return Err(ResolveError::ModuleNotFound(
                path.clone(),
                format!(
                    "symlinked shader inputs are not supported inside mounted root: {}",
                    display_path(candidate)
                ),
            ));
        }
        Ok(())
    }
}

// Cargo cannot watch a missing file without rebuilding on every invocation. Watch the
// closest directory where a new higher-priority candidate could appear instead.
fn shadow_directory(candidate: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(candidate)?;
    for ancestor in absolute.ancestors().skip(1) {
        match ancestor.canonicalize() {
            Ok(directory) => return Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        display_path(candidate),
    ))
}

impl MultiRootResolver {
    /// Mount roots that can each supply any module.
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            roots: roots
                .into_iter()
                .map(|root| ShaderRoot::new(root, None))
                .collect(),
            ..Self::default()
        }
    }

    /// Append a root that participates only for the listed first module components.
    #[must_use]
    pub fn mount_namespaces(
        mut self,
        root: impl Into<PathBuf>,
        names: &'static [&'static str],
    ) -> Self {
        self.roots.push(ShaderRoot::new(root.into(), Some(names)));
        self
    }

    /// Track a standalone fragment. Call `emit_dependencies` for reads after the last catalog.
    pub fn read_fragment(&self, path: &Path) -> io::Result<String> {
        if nara_core::fs::is_link_at(path)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("symlinked shader fragment: {}", display_path(path)),
            ));
        }
        #[cfg(any(unix, windows))]
        {
            let absolute = std::path::absolute(path)?;
            for root in &self.roots {
                let Ok((canonical, _)) = &root.mount else {
                    continue;
                };
                let declared = std::path::absolute(&root.declared)?;
                if nara_core::vfs::contains_path(&declared, &absolute)
                    || nara_core::vfs::contains_path(canonical, &absolute)
                {
                    nara_core::vfs::reject_link_components_under(&declared, &absolute)?;
                }
            }
        }
        let file = path.canonicalize()?;
        let source = fs::read_to_string(&file)?;
        self.dependencies.borrow_mut().entry(file).or_default();
        Ok(source)
    }

    /// Emit only new Cargo inputs. Catalog writers call this automatically.
    pub fn emit_dependencies(&self) -> io::Result<()> {
        self.write_dependencies(&mut io::stdout().lock())
    }

    fn write_dependencies(&self, out: &mut impl io::Write) -> io::Result<()> {
        if !self.build_script_emitted.get() {
            writeln!(out, "cargo:rerun-if-changed=build.rs")?;
            self.build_script_emitted.set(true);
        }
        for (file, emitted) in self.dependencies.borrow_mut().iter_mut() {
            if !*emitted {
                writeln!(out, "cargo:rerun-if-changed={}", display_path(file))?;
                *emitted = true;
            }
        }
        Ok(())
    }
}

impl Resolver for MultiRootResolver {
    fn resolve_source<'a>(&'a self, path: &ModulePath) -> Result<Cow<'a, str>, ResolveError> {
        fs::read_to_string(self.fs_path(path)?)
            .map(Cow::Owned)
            .map_err(ResolveError::Io)
    }

    fn display_name(&self, path: &ModulePath) -> Option<String> {
        self.fs_path(path).ok().map(|file| display_path(&file))
    }

    fn fs_path(&self, path: &ModulePath) -> Result<PathBuf, ResolveError> {
        for segment in &path.components {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.contains(['/', '\\', ':', '\0'])
            {
                return Err(ResolveError::ModuleNotFound(
                    path.clone(),
                    format!("invalid shader module segment {segment:?}"),
                ));
            }
        }
        let mut missed = Vec::<PathBuf>::new();
        for root in self.roots.iter().filter(|root| root.participates(path)) {
            match root.resolve(path) {
                Ok(file) => {
                    let mut dependencies = self.dependencies.borrow_mut();
                    for candidate in missed {
                        dependencies
                            .entry(shadow_directory(&candidate).map_err(ResolveError::Io)?)
                            .or_default();
                    }
                    if file.extension().is_some_and(|ext| ext == "wgsl")
                        && let Some(parent) = file.parent()
                    {
                        dependencies.entry(parent.to_owned()).or_default();
                    }
                    dependencies.entry(file.clone()).or_default();
                    return Ok(file);
                }
                Err(ResolveError::FileNotFound(candidate, _)) => missed.push(candidate),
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
    BindlessArrays,
    RayQuery,
}

impl BuiltinCapabilities {
    fn into_naga(self) -> Capabilities {
        // Naga 31 gates core WebGPU `@interpolate(linear)` behind LINEAR_INTERPOLATION
        // solely for GLES/WebGL backends; Nara targets WebGPU core and above.
        let core_default = Capabilities::default() | Capabilities::LINEAR_INTERPOLATION;
        match self {
            Self::Default => core_default,
            Self::RayQuery => core_default | Capabilities::RAY_QUERY,
            Self::BindlessArrays => {
                core_default
                    | Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY
                    | Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY_NON_UNIFORM_INDEXING
            }
            Self::Empty => Capabilities::LINEAR_INTERPOLATION,
            Self::Immediates => Capabilities::LINEAR_INTERPOLATION | Capabilities::IMMEDIATES,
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
    let mut catalog = String::from("#[cfg(test)]\npub const ALL_BUILTINS: &[(&str, &str)] = &[\n");
    let mut compiled = compile_builtins(resolver, shaders, None, |symbols, _, name, origin| {
        symbols.insert(
            name.into(),
            origin.into(),
            format!("pub const {name}: &str = include_str!(\"{name}.wgsl\");"),
        )?;
        let _ = writeln!(catalog, "    ({name:?}, {name}),");
        Ok(())
    })?;
    catalog.push_str("];\n");
    compiled.symbols.insert(
        "ALL_BUILTINS".into(),
        "generated shader catalog".into(),
        catalog,
    )?;
    for (name, wgsl) in compiled.sources {
        fs::write(compiled.out.join(format!("{name}.wgsl")), wgsl)?;
    }
    fs::write(compiled.out.join("builtins.rs"), compiled.symbols.emit())?;
    Ok(compiled.out)
}

/// The exact WGSL inputs to the verified pool, including any stripped material bases.
pub struct PackedBuiltins {
    pub out: PathBuf,
    sources: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("missing packed shader {name}")]
pub struct MissingPackedShader {
    name: String,
}

impl MissingPackedShader {
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl PackedBuiltins {
    pub fn source(&self, name: &str) -> Result<&str, MissingPackedShader> {
        self.sources
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, source)| source.as_str())
            .ok_or_else(|| MissingPackedShader {
                name: name.to_owned(),
            })
    }
}

/// Writes validated WGSL packed into a deduplicated pool (`builtins.pool.wgsl`) and LEB128 span
/// stream (`builtins.ops.bin`), exposing lazily reconstructed `&'static str` accessors and
/// verifying byte-for-byte round-trip equality for every shader during the build.
pub fn write_builtins_dedup<'a>(
    resolver: &MultiRootResolver,
    shaders: impl IntoIterator<Item = &'a BuiltinShader>,
) -> Result<PackedBuiltins, Box<dyn Error>> {
    write_dedup(resolver, shaders, None, Vec::new())
}

/// Like `write_builtins_dedup`, also emitting `*_REFLECTION` constants using the
/// supplied Rust module path for the renderer's compute metadata types.
pub fn write_builtins_dedup_with_compute_reflections<'a>(
    resolver: &MultiRootResolver,
    shaders: impl IntoIterator<Item = &'a BuiltinShader>,
    type_prefix: &str,
) -> Result<PackedBuiltins, Box<dyn Error>> {
    write_dedup(resolver, shaders, Some(type_prefix), Vec::new())
}

/// Shares the catalog pool with material extensions. Fragments are validated only
/// when combined with a material, so they stay out of the standalone test catalog.
pub fn write_builtins_dedup_with_fragments<'a>(
    resolver: &MultiRootResolver,
    shaders: impl IntoIterator<Item = &'a BuiltinShader>,
    fragments: Vec<(&'static str, String)>,
) -> Result<PackedBuiltins, Box<dyn Error>> {
    write_dedup(resolver, shaders, None, fragments)
}

fn write_dedup<'a>(
    resolver: &MultiRootResolver,
    shaders: impl IntoIterator<Item = &'a BuiltinShader>,
    compute_types: Option<&str>,
    fragments: Vec<(&'static str, String)>,
) -> Result<PackedBuiltins, Box<dyn Error>> {
    let mut catalog = String::from(
        "#[cfg(test)]\n#[allow(dead_code)]\npub fn all_builtins() -> Vec<(&'static str, &'static str)> {\n    vec![\n",
    );
    let mut compiled = compile_builtins(
        resolver,
        shaders,
        compute_types,
        |symbols, index, name, origin| {
            let accessor = format!(
                "#[allow(dead_code, non_snake_case)]\npub fn {name}() -> &'static str {{\n    decode({index})\n}}"
            );
            symbols.insert(name.into(), origin.into(), accessor)?;
            let _ = writeln!(catalog, "        ({name:?}, {name}()),");
            Ok(())
        },
    )?;
    catalog.push_str("    ]\n}\n");

    for (name, source) in fragments {
        let index = compiled.sources.len();
        compiled.symbols.insert(
            name.into(),
            format!("material extension {name}"),
            format!("pub fn {name}() -> &'static str {{ decode({index}) }}"),
        )?;
        compiled.sources.push((name, minify_wgsl(&source)));
    }
    let names: Vec<&str> = compiled.sources.iter().map(|(name, _)| *name).collect();
    let texts: Vec<&str> = compiled
        .sources
        .iter()
        .map(|(_, wgsl)| wgsl.as_str())
        .collect();
    let encoded = dedup::encode(&texts)?;
    dedup::verify(&encoded, &names, &texts)?;

    let count = names.len();
    let offsets_len = encoded.offsets.len();
    compiled.symbols.insert(
        "POOL".into(),
        "generated deduplicated shader pool".into(),
        "#[allow(dead_code)]\nstatic POOL: &str = include_str!(\"builtins.pool.wgsl\");".into(),
    )?;
    compiled.symbols.insert(
        "OPS".into(),
        "generated deduplicated shader ops".into(),
        "#[allow(dead_code)]\nstatic OPS: &[u8] = include_bytes!(\"builtins.ops.bin\");".into(),
    )?;
    compiled.symbols.insert(
        "OFFSETS".into(),
        "generated deduplicated shader offsets".into(),
        format!(
            "#[allow(dead_code)]\nstatic OFFSETS: [u32; {offsets_len}] = {:?};",
            encoded.offsets
        ),
    )?;
    compiled.symbols.insert(
        "CACHE".into(),
        "generated deduplicated shader cache".into(),
        format!(
            "#[allow(dead_code)]\nstatic CACHE: [std::sync::OnceLock<String>; {count}] = [const {{ std::sync::OnceLock::new() }}; {count}];"
        ),
    )?;
    compiled.symbols.insert(
        "pool_decoder".into(),
        "generated deduplicated shader decoder".into(),
        format!(
            "#[allow(dead_code)]\nmod pool_decoder {{\n{}}}",
            dedup::DECODER_SOURCE
        ),
    )?;
    compiled.symbols.insert(
        "decode".into(),
        "generated deduplicated shader accessor".into(),
        "#[allow(dead_code)]\nfn decode(index: usize) -> &'static str {\n    CACHE[index]\n        .get_or_init(|| {\n            pool_decoder::decode_shader(\n                POOL,\n                OPS,\n                OFFSETS[index] as usize,\n                OFFSETS[index + 1] as usize,\n            )\n        })\n        .as_str()\n}"
            .into(),
    )?;
    compiled.symbols.insert(
        "all_builtins".into(),
        "generated shader catalog".into(),
        catalog,
    )?;

    for name in &names {
        let stale = compiled.out.join(format!("{name}.wgsl"));
        if stale.exists() {
            fs::remove_file(stale)?;
        }
    }
    fs::write(compiled.out.join("builtins.pool.wgsl"), &encoded.pool)?;
    fs::write(compiled.out.join("builtins.ops.bin"), &encoded.ops)?;
    fs::write(compiled.out.join("builtins.rs"), compiled.symbols.emit())?;
    Ok(PackedBuiltins {
        out: compiled.out,
        sources: compiled.sources,
    })
}

struct CompiledBuiltins {
    out: PathBuf,
    symbols: GeneratedSymbols,
    sources: Vec<(&'static str, String)>,
}

fn compile_builtins<'a>(
    resolver: &MultiRootResolver,
    shaders: impl IntoIterator<Item = &'a BuiltinShader>,
    compute_types: Option<&str>,
    mut declare_shader: impl FnMut(&mut GeneratedSymbols, usize, &str, &str) -> Result<(), String>,
) -> Result<CompiledBuiltins, Box<dyn Error>> {
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    let mut symbols = GeneratedSymbols::default();
    let mut sources = Vec::new();
    let mut has_compute = false;
    for (index, shader) in shaders.into_iter().enumerate() {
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
        declare_shader(&mut symbols, index, name, &origin)?;
        let mut compiled =
            wesl::compile(&root, &options, resolver).map_err(|error| format!("{name}: {error}"))?;
        let wgsl = minify_wgsl(&lowering::emit(&compiled.syntax, |_, _, _| {}));
        let (module, info) = validate_wgsl(name, &wgsl, shader.capabilities.into_naga())?;
        if compute_types.is_none() {
            for (index, entry) in module.entry_points.iter().enumerate() {
                if entry.stage == naga::ShaderStage::Compute {
                    crate::wgsl::core_workgroup_bytes(&module, &info, index)
                        .map_err(|e| format!("{origin}: {e}"))?;
                }
            }
        }
        let compute = collect_workgroup_sizes(&mut symbols, name, &origin, &module)?;
        has_compute |= compute;
        if compute && let Some(types) = compute_types {
            if !hooks.is_empty() {
                return Err(format!(
                    "{origin}: compute reflection requires a complete shader without stripped hooks"
                )
                .into());
            }
            collect_compute_reflections(&mut symbols, name, &origin, &module, &info, types)?;
        }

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
            minify_wgsl(&lowering::emit(&compiled.syntax, |_, _, _| {}))
        };
        sources.push((name, wgsl));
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
    resolver.emit_dependencies()?;
    Ok(CompiledBuiltins {
        out,
        symbols,
        sources,
    })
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

fn handle_abi(types: &str, abi: compute::ResourceAbi) -> Result<Option<String>, &'static str> {
    use compute::ResourceAbi;
    use naga::{ImageClass, ImageDimension as D, ScalarKind, StorageAccess};
    let k = format!("{types}::shader::ComputeShaderBindingKind");
    let value = match abi {
        ResourceAbi::Buffer => return Ok(None),
        ResourceAbi::Sampler { comparison } => format!("Sampler {{ comparison: {comparison} }}"),
        ResourceAbi::Texture {
            dim,
            arrayed,
            class,
            filterable,
        } => {
            let view = match (dim, arrayed) {
                (D::D1, false) => "D1",
                (D::D2, false) => "D2",
                (D::D2, true) => "D2_ARRAY",
                (D::D3, false) => "D3",
                (D::Cube, false) => "CUBE",
                (D::Cube, true) => "CUBE_ARRAY",
                _ => return Err("unsupported texture view"),
            };
            let sampled = |sample: &str, multi: bool| {
                format!(
                    "SampledTexture {{ view: {k}::{view}, sample: {k}::{sample}, multisampled: {multi} }}"
                )
            };
            match class {
                ImageClass::Depth { multi } => sampled("DEPTH", multi),
                ImageClass::Sampled { kind, multi } => sampled(
                    match kind {
                        ScalarKind::Float if filterable => "FILTERABLE_FLOAT",
                        ScalarKind::Float => "FLOAT",
                        ScalarKind::Uint => "UINT",
                        ScalarKind::Sint => "SINT",
                        _ => return Err("unsupported sample type"),
                    },
                    multi,
                ),
                ImageClass::Storage { format, access } => {
                    let format = format!("{format:?}").to_ascii_uppercase();
                    let access = if access == StorageAccess::LOAD {
                        "ReadOnly"
                    } else if access == StorageAccess::STORE {
                        "WriteOnly"
                    } else {
                        "ReadWrite"
                    };
                    format!(
                        "StorageTexture {{ view: {k}::{view}, format: {k}::{format}, access: {types}::shader::ComputeShaderStorageAccess::{access} }}"
                    )
                }
                _ => return Err("unsupported texture class"),
            }
        }
    };
    Ok(Some(format!("{k}::{value}")))
}

fn collect_compute_reflections(
    symbols: &mut GeneratedSymbols,
    shader: &str,
    origin: &str,
    module: &naga::Module,
    info: &ModuleInfo,
    types: &str,
) -> Result<(), Box<dyn Error>> {
    for entry in module
        .entry_points
        .iter()
        .filter(|entry| entry.stage == naga::ShaderStage::Compute)
    {
        let origin = format!("compute entry {} in {origin}", entry.name);
        // Mixed raster/compute modules can have overrides used only by raster stages.
        if !module.overrides.is_empty() {
            let mut selected = module.clone();
            selected
                .entry_points
                .retain(|candidate| candidate.stage == entry.stage && candidate.name == entry.name);
            naga::compact::compact(&mut selected, naga::compact::KeepUnused::No);
            if !selected.overrides.is_empty() {
                return Err(format!("{origin}: compute overrides are unsupported").into());
            }
        }
        let reflected =
            compute::reflect(module, info, &entry.name).map_err(|e| format!("{origin}: {e}"))?;
        let prefix = format!("{shader}_{}", entry.name.to_uppercase());
        let mut resources = String::new();
        for b in &reflected.bindings {
            if let Some(abi) = handle_abi(types, b.abi)? {
                writeln!(
                    resources,
                    "        {types}::shader::ComputeShaderBinding {{ group: {}, binding: {}, kind: {abi} }},",
                    b.group, b.binding
                )?;
            }
        }
        let name = format!("{prefix}_REFLECTION");
        let mut declaration = format!(
            "#[allow(dead_code)]
pub const {name}: {types}::gpu::compute::TypedComputeEntry = {types}::gpu::compute::TypedComputeEntry::new(
    {types}::ComputeEntryReflection {{
    entry_point: {:?},
    workgroup_size: {prefix}_WORKGROUP_SIZE,
    workgroup_storage_bytes: {},
    bindings: &[\n",
            reflected.entry_point, reflected.workgroup_storage_bytes,
        );
        for binding in reflected.bindings {
            use compute::{Resource, StorageTextureAccess};
            let kind = match binding.kind {
                Resource::UniformBuffer { min_size } => {
                    format!("UniformBuffer {{ min_size: {min_size} }}")
                }
                Resource::StorageBuffer {
                    read_only,
                    min_size,
                } => format!("StorageBuffer {{ read_only: {read_only}, min_size: {min_size} }}"),
                Resource::SampledTexture => "SampledTexture".into(),
                Resource::StorageTexture(access) => {
                    let access = match access {
                        StorageTextureAccess::ReadOnly => "ReadOnly",
                        StorageTextureAccess::WriteOnly => "WriteOnly",
                        StorageTextureAccess::ReadWrite => "ReadWrite",
                    };
                    format!("StorageTexture({types}::ComputeStorageAccess::{access})")
                }
                Resource::Sampler => "Sampler".into(),
            };
            writeln!(
                declaration,
                "        {types}::ComputeBindingReflection {{ group: {}, binding: {}, kind: {types}::ComputeBindingKind::{kind} }},",
                binding.group, binding.binding
            )?;
        }
        writeln!(
            declaration,
            "    ],\n    }}, &[\n{resources}    ], {}\n);",
            reflected.module_bind_groups
        )?;
        symbols.insert(name, origin, declaration)?;
    }
    Ok(())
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
) -> Result<(naga::Module, ModuleInfo), Box<dyn Error>> {
    let named = |error: String| wgsl::bounded_diagnostic(format!("{name}: {error}"));
    let module = wgsl::parse_wgsl(wgsl).map_err(named)?;
    let info = wgsl::validate_exact(&module, wgsl, |_| None, capabilities).map_err(named)?;
    Ok((module, info))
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
    inputs: &MultiRootResolver,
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
            inputs.read_fragment(&shaders.join(&file))?.into(),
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
        let (module, _) = validate_wgsl(&name, &wgsl, Capabilities::empty())?;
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
    inputs.emit_dependencies()?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/workgroup_reflection.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/dependencies.rs"]
mod dependency_tests;
