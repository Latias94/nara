use std::{
    collections::BTreeSet, env, error::Error, fmt::Write as _, fs, path::Path, process::ExitCode,
};

use naga::valid::{Capabilities, ValidationFlags, Validator};
use wesl::{
    CompileOptions, Feature, Features, ManglerKind,
    pass::Visit,
    resolver::{FileResolver, VirtualResolver},
    syntax::{GlobalDeclaration, ModulePath, Statement, TranslationUnit, TypeExpression},
};

#[path = "src/shader/lowering.rs"]
mod lowering;
#[path = "src/shader/uniformity.rs"]
mod uniformity;

const PUBLIC_HELPERS: [&str; 4] = ["core::color", "core::math", "pbr::brdf", "post::fullscreen"];
const PBR_HOOKS: [&str; 3] = ["vertex_displace", "surface_override", "lighting_custom"];

fn main() -> ExitCode {
    match build() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn build() -> Result<(), Box<dyn Error>> {
    let shaders = Path::new("shaders");
    println!("cargo:rerun-if-changed={}", shaders.display());
    let resolver = FileResolver::new(shaders);
    let out = env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?;
    let out = Path::new(&out);
    let mut builtins = String::new();
    for (name, entry) in [
        ("CANVAS", "post::canvas"),
        ("POST_PROCESS", "post::composite"),
        ("POST_EFFECTS", "post::effects"),
        ("DEBUG_LINES", "core::debug_lines"),
        ("EDITOR_GIZMO", "core::editor_gizmo"),
        ("EDITOR_GIZMO_3D", "core::editor_gizmo_3d"),
        ("LIGHTING_2D", "render2d::lighting"),
        ("TRAIL_VERTEX_2D", "render2d::trail_vertex"),
        ("SPRITE_QUAD", "render2d::quad"),
        ("SPRITE_QUAD_MATERIAL", "render2d::quad"),
        ("TILE_VERTEX_UNIFORM", "render2d::tile_vertex"),
        ("TILE_VERTEX_IMMEDIATE", "render2d::tile_vertex"),
        ("PBR", "pbr::mesh"),
        ("PBR_MATERIAL_FULL", "pbr::mesh"),
        ("PBR_MATERIAL_LEAN", "pbr::mesh"),
        ("PBR_MATERIAL_UNLIT", "pbr::mesh"),
        ("PBR_FALLBACK_FULL", "pbr::mesh"),
        ("PBR_FALLBACK_LEAN", "pbr::mesh"),
        ("PBR_FALLBACK_UNLIT", "pbr::mesh"),
        ("IBL_BAKE", "pbr::ibl_bake"),
        ("MSAA_DEPTH", "pbr::msaa"),
        ("GTAO", "pbr::gtao"),
        ("PBR_VFX", "pbr::vfx"),
        ("PBR_VFX_MSAA", "pbr::vfx"),
        ("DECALS", "pbr::decals"),
        ("DECALS_MSAA", "pbr::decals"),
    ] {
        let hooks: &[&str] = match name {
            "SPRITE_QUAD_MATERIAL" => &["material_fragment"],
            "PBR_MATERIAL_FULL" | "PBR_MATERIAL_LEAN" | "PBR_MATERIAL_UNLIT" => &PBR_HOOKS,
            _ => &[],
        };
        let mut options = compiler_options();
        options.mangler = ManglerKind::None;
        // Strip unreachable declarations from standalone stock shaders while keeping
        // documented helpers and constants available in custom material bases.
        options.strip = hooks.is_empty();
        let capabilities = if entry == "render2d::tile_vertex" {
            let immediate = name == "TILE_VERTEX_IMMEDIATE";
            options.features.set("TILE_IMMEDIATE", immediate);
            if immediate {
                Capabilities::IMMEDIATES
            } else {
                Capabilities::empty()
            }
        } else {
            if entry == "pbr::mesh" {
                options
                    .features
                    .set("PBR_FULL", name == "PBR" || name.ends_with("_FULL"));
                options.features.set("PBR_LIT", !name.ends_with("_UNLIT"));
                options.features.set("CUSTOM_MATERIAL", name != "PBR");
            } else if entry == "pbr::decals" {
                options.features.set("DECAL_MSAA", name == "DECALS_MSAA");
            } else if entry == "pbr::vfx" {
                options.features.set("VFX_MSAA", name == "PBR_VFX_MSAA");
            }
            Capabilities::default()
        };
        let root = format!("package::{entry}").parse()?;
        let mut compiled = wesl::compile(&root, &options, &resolver)
            .map_err(|error| format!("{name}: {error}"))?;
        let wgsl = lowering::emit(&compiled.syntax, |_, _, _| {});
        validate_wgsl(name, &wgsl, capabilities)?;

        let wgsl = if hooks.is_empty() {
            wgsl
        } else {
            if hooks == PBR_HOOKS {
                let reserved = material_reserved_names(&compiled.syntax);
                writeln!(builtins, "#[cfg(feature = \"material\")]")?;
                writeln!(
                    builtins,
                    "pub(crate) const {name}_RESERVED_NAMES: &[&str] = &{reserved:?};",
                    reserved = reserved.into_iter().collect::<Vec<_>>()
                )?;
            }
            let defaults = strip_hooks(name, &mut compiled.syntax, hooks)?;
            if name == "PBR_MATERIAL_FULL" {
                writeln!(builtins, "#[cfg(feature = \"material\")]")?;
                writeln!(
                    builtins,
                    "pub(crate) const PBR_MATERIAL_DEFAULT_HOOKS: &[(&str, &str)] = &{defaults:?};"
                )?;
            }
            lowering::emit(&compiled.syntax, |_, _, _| {})
        };
        fs::write(out.join(format!("{name}.wgsl")), wgsl)?;
        writeln!(
            builtins,
            "pub const {name}: &str = include_str!(\"{name}.wgsl\");"
        )?;
    }
    fs::write(out.join("builtins.rs"), builtins)?;

    write_public_helpers(shaders, out)
}

fn material_reserved_names(unit: &TranslationUnit) -> BTreeSet<String> {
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
    for hook in PBR_HOOKS {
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

fn write_public_helpers(shaders: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    // Resolve the public catalog in isolation to catch dependencies on internal stock modules.
    let mut resolver = VirtualResolver::new();
    let mut roots = Vec::with_capacity(PUBLIC_HELPERS.len());
    let mut catalog = String::from("const NARA_MODULES: &[(&str, &str)] = &[\n");
    for helper in PUBLIC_HELPERS {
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

    if env::var_os("CARGO_FEATURE_SHADER_WESL").is_some() {
        catalog.push_str("];\n");
        fs::write(out.join("nara_modules.rs"), catalog)?;
    }
    Ok(())
}
